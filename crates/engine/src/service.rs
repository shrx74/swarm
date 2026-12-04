//! Background engine thread that owns the store and talks to the UI over channels.
//!
//! The UI never opens SQLite, git, or processes: it only [`EngineHandle::send`]s commands and
//! [`EngineHandle::try_recv`]s events. Store failures become [`Event::Error`]; the thread stays up
//! until [`Command::Shutdown`].

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use swarm_core::TaskId;
use swarm_store::{BoardAgent, BoardSnapshot, BoardTask, DB_FILE, EventRecord, Store};

/// How long [`EngineHandle::shutdown`] waits for the background thread to finish.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the engine re-reads the store so another process's writes show up.
pub const SNAPSHOT_REFRESH: Duration = Duration::from_secs(1);

/// How many recent events a board snapshot carries.
pub const SNAPSHOT_EVENT_LIMIT: usize = 200;

/// Commands the UI (or tests) may send. All are handled off the UI thread.
#[derive(Debug, Clone)]
pub enum Command {
    /// Reload the board from the store and emit a [`Event::Snapshot`] if it changed.
    Refresh,
    /// Queue a task. Emits [`Event::TaskQueued`] then a snapshot on success.
    SubmitTask(String),
    /// Stop the background thread.
    Shutdown,
}

/// Plain agent row for the UI. Built from [`swarm_store::BoardAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    /// Agent id (profile folder name).
    pub id: String,
    /// Name shown in the UI.
    pub display_name: String,
    /// Provider kind as a stable string (`claude`, `codex`, …).
    pub provider: String,
    /// Whether this agent is the orchestrator.
    pub is_orchestrator: bool,
    /// How many tasks are running on this agent right now.
    pub running: u32,
    /// Per-account concurrency cap.
    pub concurrency_cap: u8,
    /// Runs that reported at least one usage figure.
    pub usage_runs: u64,
    /// Total input tokens across recorded runs.
    pub input_tokens: u64,
    /// Total output tokens across recorded runs.
    pub output_tokens: u64,
    /// Total cache-read tokens across recorded runs.
    pub cache_read_tokens: u64,
    /// Estimated cost in millionths of a US dollar.
    pub cost_usd_micros: u64,
}

impl From<&BoardAgent> for AgentRow {
    fn from(a: &BoardAgent) -> Self {
        Self {
            id: a.id.as_str().to_owned(),
            display_name: a.display_name.clone(),
            provider: a.provider.as_str().to_owned(),
            is_orchestrator: a.is_orchestrator,
            running: u32::try_from(a.running).unwrap_or(u32::MAX),
            concurrency_cap: a.concurrency_cap,
            usage_runs: a.usage.runs,
            input_tokens: a.usage.input_tokens,
            output_tokens: a.usage.output_tokens,
            cache_read_tokens: a.usage.cache_read_tokens,
            cost_usd_micros: a.usage.cost_usd_micros,
        }
    }
}

/// Plain task row for the UI. Built from [`swarm_store::BoardTask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    /// Task id.
    pub id: TaskId,
    /// One-line prompt (whitespace collapsed by the store).
    pub prompt: String,
    /// State name (`queued`, `running`, …).
    pub state: String,
    /// Hold / failure reason, when present.
    pub reason: Option<String>,
    /// Agent currently or last assigned, if any.
    pub agent_id: Option<String>,
    /// Task branch name, if any.
    pub branch: Option<String>,
}

impl From<&BoardTask> for TaskRow {
    fn from(t: &BoardTask) -> Self {
        Self {
            id: t.id,
            prompt: t.prompt.clone(),
            state: t.state.clone(),
            reason: t.reason.clone(),
            agent_id: t.agent_id.as_ref().map(|id| id.as_str().to_owned()),
            branch: t.branch.clone(),
        }
    }
}

/// Plain event row for the UI. Built from [`swarm_store::EventRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    /// Row id (newest events have higher ids).
    pub id: i64,
    /// When it was written, as Unix milliseconds.
    pub at_ms: u64,
    /// Short kind (`dispatch`, `merge`, …).
    pub kind: String,
    /// Task it belongs to, if any.
    pub task_id: Option<TaskId>,
    /// Agent it belongs to, if any.
    pub agent_id: Option<String>,
    /// What happened.
    pub message: String,
}

impl From<&EventRecord> for EventRow {
    fn from(e: &EventRecord) -> Self {
        Self {
            id: e.id,
            at_ms: e.at.0,
            kind: e.kind.clone(),
            task_id: e.task_id,
            agent_id: e.agent_id.as_ref().map(|id| id.as_str().to_owned()),
            message: e.message.clone(),
        }
    }
}

/// One consistent board frame for the UI. No store types.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    /// Agents, store order.
    pub agents: Vec<AgentRow>,
    /// Tasks, oldest submission first.
    pub tasks: Vec<TaskRow>,
    /// Recent events, newest first (up to [`SNAPSHOT_EVENT_LIMIT`]).
    pub events: Vec<EventRow>,
}

impl From<&BoardSnapshot> for Snapshot {
    fn from(board: &BoardSnapshot) -> Self {
        Self {
            agents: board.agents.iter().map(AgentRow::from).collect(),
            tasks: board.tasks.iter().map(TaskRow::from).collect(),
            events: board.events.iter().map(EventRow::from).collect(),
        }
    }
}

/// Events pushed to the UI. Never panics; store problems are [`Event::Error`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Current agents, tasks, and recent events.
    Snapshot(Snapshot),
    /// A task was accepted into the inbox.
    TaskQueued(TaskId),
    /// Something failed (open, query, submit, …). The thread keeps running.
    Error(String),
}

/// Errors from starting the engine service (not store errors — those are events).
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The OS refused to spawn the background thread.
    #[error("could not start the engine thread: {0}")]
    Spawn(String),
}

/// Entry point that spawns the background engine.
pub struct EngineService;

impl EngineService {
    /// Spawn one background thread that owns a Tokio runtime and the store at `data_dir`.
    ///
    /// `waker` is called after every event is queued so the UI can request a repaint. Store open
    /// failures become [`Event::Error`]; this returns [`Err`] only if the thread itself cannot
    /// start.
    pub fn start(
        data_dir: PathBuf,
        waker: Box<dyn Fn() + Send>,
    ) -> Result<EngineHandle, ServiceError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("swarm-engine".into())
            .spawn(move || engine_thread(data_dir, cmd_rx, event_tx, waker))
            .map_err(|e| ServiceError::Spawn(e.to_string()))?;
        Ok(EngineHandle {
            cmd_tx,
            event_rx,
            join: Some(join),
        })
    }
}

/// Non-blocking handle the UI holds. Send commands, poll events, shut down with a bounded wait.
pub struct EngineHandle {
    cmd_tx: Sender<Command>,
    event_rx: Receiver<Event>,
    join: Option<JoinHandle<()>>,
}

impl EngineHandle {
    /// Queue a command. Does not wait for the engine. Fails only if the engine thread is gone.
    pub fn send(&self, command: Command) -> Result<(), ServiceError> {
        self.cmd_tx
            .send(command)
            .map_err(|_| ServiceError::Spawn("engine thread is not running".into()))
    }

    /// Take the next event if one is ready. Never blocks.
    pub fn try_recv(&self) -> Option<Event> {
        self.event_rx.try_recv().ok()
    }

    /// Ask the engine to stop and wait up to [`SHUTDOWN_TIMEOUT`] for the thread to join.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        let Some(handle) = self.join.take() else {
            return;
        };
        let (done_tx, done_rx) = mpsc::channel();
        // Join on a helper thread so we can bound the wait without blocking forever.
        let helper = thread::spawn(move || {
            let _ = handle.join();
            let _ = done_tx.send(());
        });
        match done_rx.recv_timeout(SHUTDOWN_TIMEOUT) {
            Ok(()) => {
                let _ = helper.join();
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                // Thread did not finish in time; leave the helper detached.
            }
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn engine_thread(
    data_dir: PathBuf,
    cmd_rx: Receiver<Command>,
    event_tx: Sender<Event>,
    waker: Box<dyn Fn() + Send>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("swarm-engine-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            emit(
                &event_tx,
                &waker,
                Event::Error(format!("tokio runtime: {e}")),
            );
            drain_until_shutdown(&cmd_rx);
            return;
        }
    };
    let _runtime = runtime;

    let mut store = match open_store(&data_dir) {
        Ok(store) => Some(store),
        Err(message) => {
            emit(&event_tx, &waker, Event::Error(message));
            None
        }
    };
    let mut last_snapshot: Option<Snapshot> = None;
    if let Some(store) = store.as_ref() {
        push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
    }

    loop {
        match cmd_rx.recv_timeout(SNAPSHOT_REFRESH) {
            Ok(Command::Shutdown) => break,
            Ok(Command::Refresh) => match store.as_ref() {
                Some(store) => {
                    push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::SubmitTask(prompt)) => match store.as_mut() {
                Some(store) => {
                    submit_task(store, &prompt, &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Err(RecvTimeoutError::Timeout) => {
                if let Some(store) = store.as_ref() {
                    push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn open_store(data_dir: &Path) -> Result<Store, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "could not create the data folder {}: {e}",
            data_dir.display()
        )
    })?;
    let db = data_dir.join(DB_FILE);
    Store::open(&db).map_err(|e| format!("could not open the database {}: {e}", db.display()))
}

fn submit_task(
    store: &Store,
    prompt: &str,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &dyn Fn(),
) {
    match store.add_task(prompt) {
        Ok(record) => {
            emit(event_tx, waker, Event::TaskQueued(record.id));
            push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
        }
        Err(e) => emit(event_tx, waker, Event::Error(e.to_string())),
    }
}

fn push_snapshot_if_changed(
    store: &Store,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &dyn Fn(),
) {
    let board = match store.board_snapshot(SNAPSHOT_EVENT_LIMIT) {
        Ok(board) => board,
        Err(e) => {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    };
    let snapshot = Snapshot::from(&board);
    if last_snapshot.as_ref() == Some(&snapshot) {
        return;
    }
    *last_snapshot = Some(snapshot.clone());
    emit(event_tx, waker, Event::Snapshot(snapshot));
}

fn emit(event_tx: &Sender<Event>, waker: &dyn Fn(), event: Event) {
    if event_tx.send(event).is_ok() {
        waker();
    }
}

fn drain_until_shutdown(cmd_rx: &Receiver<Command>) {
    while let Ok(command) = cmd_rx.recv() {
        if matches!(command, Command::Shutdown) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use swarm_core::{AgentId, ProviderKind};
    use swarm_store::{DB_FILE, NewAgent, Store};

    use super::*;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "swarm-engine-service-{tag}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn wait_for(handle: &EngineHandle, pred: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            while let Some(event) = handle.try_recv() {
                if pred(&event) {
                    return event;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for engine event"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn drain(handle: &EngineHandle) -> Vec<Event> {
        let mut out = Vec::new();
        while let Some(event) = handle.try_recv() {
            out.push(event);
        }
        out
    }

    #[test]
    fn submit_task_emits_queued_then_snapshot() {
        let dir = temp_data_dir("submit");
        let wakes = Arc::new(AtomicUsize::new(0));
        let waker = {
            let wakes = Arc::clone(&wakes);
            Box::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        };
        let handle = EngineService::start(dir.clone(), waker).unwrap();

        // Initial open snapshot.
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::SubmitTask("fix the button".into()))
            .unwrap();

        let Event::TaskQueued(id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_))) else {
            panic!("expected TaskQueued");
        };

        let Event::Snapshot(snapshot) = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)))
        else {
            panic!("expected Snapshot");
        };
        assert!(
            snapshot.tasks.iter().any(|t| {
                t.id == id
                    && t.prompt == "fix the button"
                    && t.state == "queued"
                    && t.reason.is_none()
            }),
            "snapshot missing queued task: {:?}",
            snapshot.tasks
        );
        assert!(wakes.load(Ordering::SeqCst) >= 1);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_includes_agents_added_through_the_store() {
        let dir = temp_data_dir("refresh");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = EngineService::start(dir.clone(), Box::new(|| {})).unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        // Second connection: WAL allows a writer while the engine holds its connection.
        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        store
            .add_agent(NewAgent::new(
                AgentId::new("claude-1").unwrap(),
                ProviderKind::Claude,
            ))
            .unwrap();
        drop(store);

        handle.send(Command::Refresh).unwrap();
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        ) else {
            panic!("expected Snapshot with agents");
        };
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].id, "claude-1");
        assert_eq!(snapshot.agents[0].provider, "claude");
        assert_eq!(snapshot.agents[0].running, 0);
        assert_eq!(snapshot.agents[0].concurrency_cap, 1);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_refresh_sees_task_from_second_store() {
        let dir = temp_data_dir("periodic");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = EngineService::start(dir.clone(), Box::new(|| {})).unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));
        let _ = drain(&handle);

        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        let task = store.add_task("from another process").unwrap();
        drop(store);

        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.tasks.iter().any(|t| t.id == task.id)),
        ) else {
            panic!("expected Snapshot with the foreign task");
        };
        assert!(
            snapshot
                .tasks
                .iter()
                .any(|t| t.id == task.id && t.prompt == "from another process"),
            "periodic refresh missed the task: {:?}",
            snapshot.tasks
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_snapshot_when_nothing_changed() {
        let dir = temp_data_dir("unchanged");
        let handle = EngineService::start(dir.clone(), Box::new(|| {})).unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));
        let _ = drain(&handle);

        // Wait through more than one refresh tick with no store writes.
        thread::sleep(SNAPSHOT_REFRESH + Duration::from_millis(400));
        let extras: Vec<_> = drain(&handle)
            .into_iter()
            .filter(|e| matches!(e, Event::Snapshot(_)))
            .collect();
        assert!(
            extras.is_empty(),
            "expected no Snapshot while unchanged, got {extras:?}"
        );

        // Explicit refresh must also stay quiet when nothing changed.
        handle.send(Command::Refresh).unwrap();
        thread::sleep(Duration::from_millis(200));
        let extras: Vec<_> = drain(&handle)
            .into_iter()
            .filter(|e| matches!(e, Event::Snapshot(_)))
            .collect();
        assert!(
            extras.is_empty(),
            "Refresh must not re-emit an identical Snapshot: {extras:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_data_dir_yields_error_event_not_panic() {
        let path = temp_data_dir("bad-file");
        // A file where a directory is required → create_dir_all / open fails.
        std::fs::write(&path, b"not a directory").unwrap();

        let handle = EngineService::start(path.clone(), Box::new(|| {})).unwrap();
        let event = wait_for(&handle, |e| matches!(e, Event::Error(_)));
        assert!(matches!(event, Event::Error(msg) if !msg.is_empty()));

        handle.shutdown();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn shutdown_joins_within_timeout_and_waker_ran() {
        let dir = temp_data_dir("shutdown");
        let wakes = Arc::new(AtomicUsize::new(0));
        let waker = {
            let wakes = Arc::clone(&wakes);
            Box::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        };
        let handle = EngineService::start(dir.clone(), waker).unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));
        assert!(wakes.load(Ordering::SeqCst) >= 1);

        let started = Instant::now();
        handle.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown exceeded 5s"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
