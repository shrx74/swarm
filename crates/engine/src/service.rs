//! Background engine thread that owns the store and talks to the UI over channels.
//!
//! The UI never opens SQLite, git, or processes: it only [`EngineHandle::send`]s commands and
//! [`EngineHandle::try_recv`]s events. Store failures become [`Event::Error`]; the thread stays up
//! until [`Command::Shutdown`].

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use swarm_core::{AgentId, ProviderKind, TaskId, TaskState, Timestamp};
use swarm_platform::open_url;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{LoginIsolation, LoginStatus, Provider};
use swarm_store::{BoardAgent, BoardSnapshot, BoardTask, DB_FILE, EventRecord, NewAgent, Store};
use tokio_util::sync::CancellationToken;

use crate::checks::ProjectProfile;
use crate::doctor::{DoctorReport, run_doctor};
use crate::preview::{
    DEFAULT_PROJECT_FILE, PortPool, PreviewServer, STALE_PREVIEW_REMOVED, previewable_state,
    profile_has_rojo, start_managed, stop_managed,
};
use crate::runner::{Runner, RunnerAgent, RunnerConfig};
use crate::setup::{
    WizardSettings, discover_profiles, inspect_repo, load_wizard_settings, resolve_profile_path,
    save_wizard_settings,
};
use crate::timeline::TimelineView;
use crate::update;
use crate::usage::UsageDashboard;

/// How long [`EngineHandle::shutdown`] waits for the background thread to finish.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the engine re-reads the store so another process's writes show up.
pub const SNAPSHOT_REFRESH: Duration = Duration::from_secs(1);

/// How many recent events a board snapshot carries.
pub const SNAPSHOT_EVENT_LIMIT: usize = 200;

/// How many live-output lines are kept per agent in a snapshot (newest last).
pub const AGENT_OUTPUT_LIMIT: usize = 200;

/// Event kinds that count as per-agent live output.
pub const AGENT_OUTPUT_KINDS: &[&str] = &["text", "tool", "warning", "error", "rate_limit"];

/// How long a login-status check may take.
pub const LOGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// [`Event::LoginStatus`] value while a check is in flight (M5.2b).
pub const LOGIN_STATUS_CHECKING: &str = "checking…";

/// Idle poll interval while the runner is alive and waiting for new tasks (M5.4b).
pub const RUNNER_IDLE_POLL: Duration = Duration::from_secs(1);

/// Default deadline for one worker run started from the app.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Default deadline for one orchestrator question started from the app.
pub const DEFAULT_ORCHESTRATOR_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Diff text larger than this is truncated on a char boundary before it reaches the UI.
pub const DIFF_TEXT_CAP: usize = 2 * 1024 * 1024;

/// Merge target used for [`Command::LoadDiff`] when no runner has been started yet.
pub const DEFAULT_DIFF_TARGET: &str = "main";

/// Builds a provider adapter for `(kind, model override)`.
pub type ProviderFactory =
    Arc<dyn Fn(ProviderKind, Option<String>) -> Box<dyn Provider> + Send + Sync>;

/// Commands the UI (or tests) may send. All are handled off the UI thread.
#[derive(Debug, Clone)]
pub enum Command {
    /// Reload the board from the store and emit a [`Event::Snapshot`] if it changed.
    Refresh,
    /// Queue a task. Emits [`Event::TaskQueued`] then a snapshot on success.
    SubmitTask(String),
    /// Add an agent and create its profile folder.
    AddAgent {
        /// Unique id (also the profile folder name).
        id: String,
        /// Which CLI.
        provider: ProviderKind,
        /// Name shown in the UI (blank → the id).
        display_name: String,
        /// Parallel runs on this login (1–16 in the store; the UI offers 1–8).
        concurrency_cap: u8,
        /// Model override.
        model: Option<String>,
        /// Make it the orchestrator (first Claude also becomes orchestrator when none is set).
        orchestrator: bool,
    },
    /// Remove an agent and its profile folder.
    RemoveAgent {
        /// Agent id.
        id: String,
    },
    /// Make `id` the orchestrator, or clear the role with `None`.
    SetOrchestrator {
        /// Agent id, or `None` to clear.
        id: Option<String>,
    },
    /// Ask the provider CLI whether this agent's profile is logged in.
    CheckLogin {
        /// Agent id.
        id: String,
    },
    /// Open an interactive login console for this agent (`swarm-cli agent login`), then re-check.
    OpenLogin {
        /// Agent id.
        id: String,
    },
    /// Start the inbox runner on its own thread (only one at a time).
    StartRunner {
        /// Main checkout of the game repo.
        repo: PathBuf,
        /// Branch merged into.
        target: String,
        /// Project profile with checks; `None` merges without checks.
        profile: Option<PathBuf>,
        /// Folder for worktrees; `None` uses [`swarm_git::default_root`].
        worktree_root: Option<PathBuf>,
    },
    /// Cancel the running inbox runner, if any.
    StopRunner,
    /// Load a unified diff for a task's worktree branch vs the runner's merge target.
    LoadDiff {
        /// Task id (`TaskId.0`).
        task: u64,
    },
    /// Throw away a held attempt and queue the task again, or resubmit a failed task.
    RequeueTask {
        /// Task to requeue / resubmit.
        task: TaskId,
    },
    /// Send a held result on to verification and merge.
    AcceptTask {
        /// Held task to accept.
        task: TaskId,
    },
    /// Select one verified candidate for a held best-of task.
    PickTask {
        /// The held best-of task.
        task: TaskId,
        /// The candidate task ID shown in the hold reason.
        candidate: TaskId,
    },
    /// Throw away the attempt and leave the task failed.
    DiscardTask {
        /// Held or failed task to discard.
        task: TaskId,
    },
    /// Remember the repo and worktree root without starting the runner (tests / recovery).
    SetRepo {
        /// Main checkout of the game repo.
        repo: PathBuf,
        /// Folder for worktrees.
        worktree_root: PathBuf,
    },
    /// Start `rojo serve` for a task worktree (running / reviewing / held).
    StartPreview {
        /// Task whose worktree should be served.
        task: TaskId,
        /// Rojo program to run. Empty string means the engine's default (`"rojo"` on `PATH`).
        rojo: String,
    },
    /// Stop a task's preview server and free its port.
    StopPreview {
        /// Task whose preview should stop.
        task: TaskId,
    },
    /// Rebuild the usage dashboard from the store (off the UI thread).
    RefreshUsage,
    /// Rebuild the agent-lane timeline from the store for `[since, now]`.
    RefreshTimeline {
        /// Inclusive window start (unix ms).
        since: Timestamp,
    },
    /// Run installation checks for Git, Roblox tools, and agent CLIs off the UI thread.
    RunDoctor {
        /// Optional game repo path so Rokit can read `rokit.toml`.
        repo: Option<PathBuf>,
    },
    /// Inspect a candidate game repository folder (Git + Rojo `default.project.json`).
    InspectRepo {
        /// Folder path to inspect.
        path: PathBuf,
    },
    /// Persist first-run wizard settings (`wizard.json`) and emit [`Event::Setup`].
    SaveSetup {
        /// Game repo path, if chosen.
        repo: Option<PathBuf>,
        /// Profile name or path, if chosen.
        profile: Option<String>,
        /// Whether the user finished or skipped the first-run wizard.
        first_run_done: bool,
    },
    /// Open an external URL through the platform opener.
    OpenUrl {
        /// URL to open.
        url: String,
    },
    /// Download the Windows MSI for a known update, verify SHA-256, launch msiexec, then ask the
    /// app to close. On non-Windows the engine opens the release page instead.
    InstallUpdate {
        /// Version string from [`Event::UpdateAvailable`].
        version: String,
        /// Release page URL.
        url: String,
        /// Windows MSI asset URL, when present.
        msi_url: Option<String>,
        /// Matching `.sha256` asset URL.
        sha256_url: Option<String>,
    },
    /// Stop the background thread.
    Shutdown,
}

/// Diff payload for [`Event::Diff`]: either the text or a one-line reason it is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffBody {
    /// Unified diff text (may be truncated at [`DIFF_TEXT_CAP`]).
    Text(String),
    /// One-line reason the diff could not be produced.
    Unavailable(String),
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
    /// When a recorded usage rate limit expires (Unix ms), if currently limited.
    pub rate_limited_until_ms: Option<u64>,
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
            rate_limited_until_ms: None,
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
    /// Whether the recorded worktree folder still exists on disk.
    pub has_worktree: bool,
    /// Parent task id when this task is a planned subtask.
    pub parent_id: Option<TaskId>,
    /// Short subtask title from the plan, when this task is a planned subtask.
    pub subtask_title: Option<String>,
    /// Sibling subtask ids that must merge before this subtask starts.
    pub depends_on: Vec<TaskId>,
    /// Repo-relative paths or globs owned by this subtask.
    pub owns: Vec<String>,
    /// Named exclusive resources (for example `"studio"`) required by this subtask.
    pub resources: Vec<String>,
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
            has_worktree: false,
            parent_id: None,
            subtask_title: None,
            depends_on: Vec::new(),
            owns: Vec::new(),
            resources: Vec::new(),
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
    /// Per-agent live output lines (kinds in [`AGENT_OUTPUT_KINDS`]), newest last,
    /// at most [`AGENT_OUTPUT_LIMIT`] each.
    pub agent_output: BTreeMap<String, Vec<EventRow>>,
}

impl From<&BoardSnapshot> for Snapshot {
    fn from(board: &BoardSnapshot) -> Self {
        Self {
            agents: board.agents.iter().map(AgentRow::from).collect(),
            tasks: board.tasks.iter().map(TaskRow::from).collect(),
            events: board.events.iter().map(EventRow::from).collect(),
            agent_output: BTreeMap::new(),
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
    /// Login-status check result for one agent.
    LoginStatus {
        /// Agent id.
        id: String,
        /// Human-readable status (`logged in`, `logged out`, …).
        status: String,
    },
    /// Interactive login window lifecycle for one agent ([`Command::OpenLogin`]).
    LoginWindow {
        /// Agent id.
        id: String,
        /// `"opened"`, `"closed"`, or a clear error (e.g. swarm-cli missing).
        message: String,
    },
    /// Inbox runner started, stopped, finished, or failed to start.
    RunnerState {
        /// Whether a runner thread is currently active.
        running: bool,
        /// Short status for the run bar.
        message: String,
    },
    /// Diff for one task (from [`Command::LoadDiff`]).
    Diff {
        /// Task that was requested.
        task: TaskId,
        /// Diff text or a clear unavailable reason.
        body: DiffBody,
    },
    /// Result of a recover action ([`Command::RequeueTask`] / Accept / Discard).
    TaskAction {
        /// Task the action was about.
        task: TaskId,
        /// Human-readable outcome (success or why it was refused).
        message: String,
    },
    /// Rojo preview started, stopped, or failed for a task ([`Command::StartPreview`]).
    Preview {
        /// Task the preview belongs to.
        task: TaskId,
        /// Listening port while serving; `None` after stop or failure.
        port: Option<u16>,
        /// Human-readable status (`serving on port …`, `stopped`, …).
        message: String,
    },
    /// Whether the loaded project profile runs Rojo (so the app may offer Preview).
    ///
    /// Emitted when [`Command::StartRunner`] loads a profile (including `None` → no checks).
    PreviewAvailable {
        /// `true` when the profile's checks include a `rojo` program.
        rojo: bool,
    },
    /// Usage dashboard payload ([`Command::RefreshUsage`]).
    Usage(UsageDashboard),
    /// Agent-lane timeline ([`Command::RefreshTimeline`]).
    Timeline(TimelineView),
    /// Installation check results from [`Command::RunDoctor`].
    Doctor(DoctorReport),
    /// Folder check result from [`Command::InspectRepo`].
    RepoInspected {
        /// Inspected folder path.
        path: PathBuf,
        /// Whether `git` recognises this folder as a repository.
        is_git_repo: bool,
        /// Whether `default.project.json` exists directly in this folder.
        has_rojo_project: bool,
        /// Human-readable summary.
        message: String,
    },
    /// Persisted first-run wizard settings loaded on startup or after [`Command::SaveSetup`].
    Setup {
        /// Game repo path, if saved.
        repo: Option<PathBuf>,
        /// Profile name or path, if saved.
        profile: Option<String>,
        /// Whether the first-run wizard has been completed or skipped.
        first_run_done: bool,
    },
    /// Available project profile names discovered by the engine.
    Profiles(Vec<String>),
    /// New stable app version available.
    UpdateAvailable {
        /// Latest release version.
        version: String,
        /// Release page URL.
        url: String,
        /// Windows MSI asset URL, when the release publishes one.
        msi_url: Option<String>,
        /// Matching `.sha256` asset URL.
        sha256_url: Option<String>,
    },
    /// Progress text for an in-flight Windows update install (banner / status line).
    UpdateStatus(String),
    /// The MSI installer was launched; the UI should close so files can be replaced.
    UpdateInstallStarted,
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

/// Optional overrides for [`EngineService`] (test hooks and future config).
#[derive(Debug, Clone, Default)]
pub struct EngineOptions {
    /// Override path to `swarm-cli` for [`Command::OpenLogin`].
    ///
    /// When `None`, the engine looks beside [`std::env::current_exe`] (Windows only). Tests may
    /// inject a stand-in binary; this is not a process-wide global.
    pub login_cli: Option<PathBuf>,
    /// Ask GitHub Releases for a newer version on start (M7.5). Off by default so tests and
    /// headless callers never touch the network; the desktop app turns it on.
    pub check_updates: bool,
}

/// Entry point that spawns the background engine.
pub struct EngineService;

impl EngineService {
    /// Spawn one background thread that owns a Tokio runtime and the store at `data_dir`.
    ///
    /// `providers` builds adapters for login checks (and later dispatch). `waker` is called after
    /// every event is queued so the UI can request a repaint. Store open failures become
    /// [`Event::Error`]; this returns [`Err`] only if the thread itself cannot start.
    pub fn start(
        data_dir: PathBuf,
        waker: Box<dyn Fn() + Send>,
        providers: ProviderFactory,
    ) -> Result<EngineHandle, ServiceError> {
        Self::start_with(data_dir, waker, providers, EngineOptions::default())
    }

    /// Like [`Self::start`], with optional overrides (e.g. a test `login_cli` path).
    pub fn start_with(
        data_dir: PathBuf,
        waker: Box<dyn Fn() + Send>,
        providers: ProviderFactory,
        options: EngineOptions,
    ) -> Result<EngineHandle, ServiceError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("swarm-engine".into())
            .spawn(move || engine_thread(data_dir, cmd_rx, event_tx, waker, providers, options))
            .map_err(|e| ServiceError::Spawn(e.to_string()))?;
        Ok(EngineHandle {
            cmd_tx,
            event_rx,
            join: Some(join),
        })
    }
}

/// Clear message when the app cannot open an interactive login window.
pub fn login_cli_missing_message(agent_id: &str) -> String {
    format!(
        "swarm-cli was not found next to the app; reinstall with the Swarm installer (one MSI that includes swarm.exe and swarm-cli.exe), or run: swarm-cli agent login {agent_id}"
    )
}

/// Resolve `swarm-cli` beside the running executable, or `None` when missing / not Windows.
pub fn resolve_login_cli(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(path.to_path_buf());
    }
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        let candidate = dir.join(format!("swarm-cli{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            return Some(candidate);
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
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
    providers: ProviderFactory,
    options: EngineOptions,
) {
    // Shareable waker so the runner thread can emit RunnerState without blocking the engine.
    let waker: Arc<dyn Fn() + Send + Sync> = {
        let inner = Mutex::new(waker);
        Arc::new(move || {
            if let Ok(guard) = inner.lock() {
                (guard)();
            }
        })
    };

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

    // `data_dir` is already the AppDirs root (chosen by the app or a test). Skip the under-temp
    // check by passing a path that cannot contain it.
    let app = match AppDirs::new(data_dir.clone(), Path::new("__swarm_no_temp_check__")) {
        Ok(app) => app,
        Err(e) => {
            emit(
                &event_tx,
                &waker,
                Event::Error(format!("could not open the data folder: {e}")),
            );
            drain_until_shutdown(&cmd_rx);
            return;
        }
    };

    let mut store = match open_store(&data_dir) {
        Ok(store) => Some(store),
        Err(message) => {
            emit(&event_tx, &waker, Event::Error(message));
            None
        }
    };
    let mut last_snapshot: Option<Snapshot> = None;
    let mut active_runner: Option<ActiveRunner> = None;
    // Branch the last successfully started runner merges into; DEFAULT_DIFF_TARGET until then.
    let mut merge_target = DEFAULT_DIFF_TARGET.to_owned();
    // Repo + worktree root from the last successful StartRunner (or SetRepo).
    let mut runner_paths: Option<RunnerPaths> = None;
    // Per-task Rojo preview servers (M6.3c).
    let mut previews = ActivePreviews::default();
    // Login checks / login windows run on the tokio runtime so the engine thread stays free.
    let login_cancel = CancellationToken::new();
    let login_inflight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let login_windows: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut login_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // Blocks a second InstallUpdate while download/verify/msiexec launch is still running.
    let update_inflight = Arc::new(AtomicBool::new(false));
    if let Some(store) = store.as_ref() {
        push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
    }
    emit(&event_tx, &waker, Event::Profiles(discover_profiles()));
    let setup = match load_wizard_settings(&data_dir) {
        Ok(settings) => settings,
        Err(message) => {
            emit(&event_tx, &waker, Event::Error(message));
            WizardSettings::default()
        }
    };
    emit(
        &event_tx,
        &waker,
        Event::Setup {
            repo: setup.repo,
            profile: setup.profile,
            first_run_done: setup.first_run_done,
        },
    );
    if options.check_updates {
        start_update_check(&runtime, &event_tx, &waker);
    }

    loop {
        reap_runner_if_finished(&mut active_runner, &event_tx, &waker);
        login_tasks.retain(|task| !task.is_finished());
        if let Some(store) = store.as_mut() {
            reap_previews(PreviewCtx {
                store,
                runtime: &runtime,
                previews: &mut previews,
                last_snapshot: &mut last_snapshot,
                event_tx: &event_tx,
                waker: &waker,
            });
        }
        match cmd_rx.recv_timeout(SNAPSHOT_REFRESH) {
            Ok(Command::Shutdown) => {
                login_cancel.cancel();
                for task in login_tasks.drain(..) {
                    let _ = runtime.block_on(task);
                }
                if let Some(store) = store.as_mut() {
                    stop_all_previews(PreviewCtx {
                        store,
                        runtime: &runtime,
                        previews: &mut previews,
                        last_snapshot: &mut last_snapshot,
                        event_tx: &event_tx,
                        waker: &waker,
                    });
                } else {
                    drop_all_previews(&runtime, &mut previews);
                }
                if let Some(runner) = active_runner.take() {
                    runner.cancel.cancel();
                    let _ = runner.join.join();
                    emit(
                        &event_tx,
                        &waker,
                        Event::RunnerState {
                            running: false,
                            message: "runner stopped".into(),
                        },
                    );
                }
                break;
            }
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
            Ok(Command::AddAgent {
                id,
                provider,
                display_name,
                concurrency_cap,
                model,
                orchestrator,
            }) => match store.as_mut() {
                Some(store) => add_agent(
                    store,
                    &app,
                    &providers,
                    AddAgentArgs {
                        id,
                        provider,
                        display_name,
                        concurrency_cap,
                        model,
                        orchestrator,
                    },
                    &mut last_snapshot,
                    &event_tx,
                    &waker,
                ),
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::RemoveAgent { id }) => match store.as_mut() {
                Some(store) => {
                    remove_agent(store, &app, &id, &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::SetOrchestrator { id }) => match store.as_mut() {
                Some(store) => {
                    set_orchestrator(store, id.as_deref(), &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::CheckLogin { id }) => match store.as_ref() {
                Some(store) => {
                    if let Some(task) = start_check_login(
                        CheckLoginCtx {
                            store,
                            app: &app,
                            providers: &providers,
                            runtime: &runtime,
                            login_cancel: &login_cancel,
                            login_inflight: &login_inflight,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        &id,
                    ) {
                        login_tasks.push(task);
                    }
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::OpenLogin { id }) => match store.as_mut() {
                Some(store) => {
                    if let Some(task) = start_open_login(
                        OpenLoginCtx {
                            store,
                            app: &app,
                            providers: &providers,
                            runtime: &runtime,
                            data_dir: &data_dir,
                            login_cli: options.login_cli.as_deref(),
                            login_cancel: &login_cancel,
                            login_inflight: &login_inflight,
                            login_windows: &login_windows,
                            last_snapshot: &mut last_snapshot,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        &id,
                    ) {
                        login_tasks.push(task);
                    }
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::StartRunner {
                repo,
                target,
                profile,
                worktree_root,
            }) => match store.as_ref() {
                Some(store) => {
                    let paths = RunnerPaths {
                        repo: repo.clone(),
                        worktree_root: worktree_root
                            .clone()
                            .unwrap_or_else(swarm_git::default_root),
                    };
                    let started = start_runner(
                        StartRunnerCtx {
                            store,
                            app: &app,
                            providers: &providers,
                            data_dir: &data_dir,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        StartRunnerArgs {
                            repo,
                            target: target.clone(),
                            profile,
                            worktree_root,
                        },
                        &mut active_runner,
                    );
                    if started {
                        merge_target = if target.trim().is_empty() {
                            DEFAULT_DIFF_TARGET.to_owned()
                        } else {
                            target
                        };
                        runner_paths = Some(paths);
                    }
                }
                None => emit(
                    &event_tx,
                    &waker,
                    Event::RunnerState {
                        running: false,
                        message: "store is not open".into(),
                    },
                ),
            },
            Ok(Command::StopRunner) => {
                if let Some(store) = store.as_mut() {
                    stop_all_previews(PreviewCtx {
                        store,
                        runtime: &runtime,
                        previews: &mut previews,
                        last_snapshot: &mut last_snapshot,
                        event_tx: &event_tx,
                        waker: &waker,
                    });
                } else {
                    drop_all_previews(&runtime, &mut previews);
                }
                stop_runner(&mut active_runner, &event_tx, &waker);
            }
            Ok(Command::StartPreview { task, rojo }) => match store.as_mut() {
                Some(store) => start_preview(
                    PreviewCtx {
                        store,
                        runtime: &runtime,
                        previews: &mut previews,
                        last_snapshot: &mut last_snapshot,
                        event_tx: &event_tx,
                        waker: &waker,
                    },
                    task,
                    &rojo,
                ),
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::StopPreview { task }) => match store.as_mut() {
                Some(store) => {
                    if !stop_preview_if_any(
                        PreviewCtx {
                            store,
                            runtime: &runtime,
                            previews: &mut previews,
                            last_snapshot: &mut last_snapshot,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        task,
                    ) {
                        emit(
                            &event_tx,
                            &waker,
                            Event::Error(format!("no preview running for {task}")),
                        );
                    }
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::OpenUrl { url }) => match runtime.block_on(open_url::open_url(&url)) {
                Ok(()) => {}
                Err(error) => emit(
                    &event_tx,
                    &waker,
                    Event::Error(format!("could not open URL: {error}")),
                ),
            },
            Ok(Command::InstallUpdate {
                version,
                url,
                msi_url,
                sha256_url,
            }) => {
                if tasks_blocking_update(store.as_ref()) {
                    emit(
                        &event_tx,
                        &waker,
                        Event::Error(
                            "cannot install update while tasks are running or reviewing — finish or cancel them first"
                                .into(),
                        ),
                    );
                } else if update_inflight
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    emit(
                        &event_tx,
                        &waker,
                        Event::UpdateStatus("Downloading update…".into()),
                    );
                } else {
                    handle_install_update(
                        &runtime,
                        &event_tx,
                        &waker,
                        Arc::clone(&update_inflight),
                        update::AvailableUpdate {
                            version,
                            url,
                            msi_url,
                            sha256_url,
                        },
                    );
                }
            }
            Ok(Command::LoadDiff { task }) => match store.as_ref() {
                Some(store) => load_diff(
                    store,
                    &runtime,
                    TaskId(task),
                    &merge_target,
                    &event_tx,
                    &waker,
                ),
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::SetRepo {
                repo,
                worktree_root,
            }) => {
                runner_paths = Some(RunnerPaths {
                    repo,
                    worktree_root,
                });
            }
            Ok(Command::RequeueTask { task }) => match store.as_mut() {
                Some(store) => {
                    stop_preview_if_any(
                        PreviewCtx {
                            store,
                            runtime: &runtime,
                            previews: &mut previews,
                            last_snapshot: &mut last_snapshot,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        task,
                    );
                    recover_requeue(
                        store,
                        &runtime,
                        runner_paths.as_ref(),
                        task,
                        &mut last_snapshot,
                        &event_tx,
                        &waker,
                    );
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::PickTask { task, candidate }) => match store.as_mut() {
                Some(store) => {
                    let message = match crate::pick_candidate(store, task, candidate) {
                        Ok(()) => format!("{task}: selected {candidate} for merge"),
                        Err(err) => err.to_string(),
                    };
                    emit_task_action(&event_tx, &waker, task, message);
                    push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::AcceptTask { task }) => match store.as_mut() {
                Some(store) => {
                    recover_accept(store, task, &mut last_snapshot, &event_tx, &waker);
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::RefreshUsage) => match store.as_ref() {
                Some(store) => refresh_usage(store, &event_tx, &waker),
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::RefreshTimeline { since }) => match store.as_ref() {
                Some(store) => refresh_timeline(store, since, &event_tx, &waker),
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::DiscardTask { task }) => match store.as_mut() {
                Some(store) => {
                    stop_preview_if_any(
                        PreviewCtx {
                            store,
                            runtime: &runtime,
                            previews: &mut previews,
                            last_snapshot: &mut last_snapshot,
                            event_tx: &event_tx,
                            waker: &waker,
                        },
                        task,
                    );
                    recover_discard(
                        store,
                        &runtime,
                        runner_paths.as_ref(),
                        task,
                        &mut last_snapshot,
                        &event_tx,
                        &waker,
                    );
                }
                None => emit(&event_tx, &waker, Event::Error("store is not open".into())),
            },
            Ok(Command::RunDoctor { repo }) => {
                let cancel = login_cancel.child_token();
                let event_tx = event_tx.clone();
                let waker = Arc::clone(&waker);
                login_tasks.push(runtime.spawn(async move {
                    let report = run_doctor(repo.as_deref(), cancel).await;
                    emit(&event_tx, &waker, Event::Doctor(report));
                }));
            }
            Ok(Command::InspectRepo { path }) => {
                let event_tx = event_tx.clone();
                let waker = Arc::clone(&waker);
                login_tasks.push(runtime.spawn(async move {
                    let inspected = inspect_repo(path).await;
                    emit(
                        &event_tx,
                        &waker,
                        Event::RepoInspected {
                            path: inspected.path,
                            is_git_repo: inspected.is_git_repo,
                            has_rojo_project: inspected.has_rojo_project,
                            message: inspected.message,
                        },
                    );
                }));
            }
            Ok(Command::SaveSetup {
                repo,
                profile,
                first_run_done,
            }) => {
                let settings = WizardSettings {
                    repo: repo.clone(),
                    profile: profile.clone(),
                    first_run_done,
                    ..WizardSettings::default()
                };
                match save_wizard_settings(&data_dir, &settings) {
                    Ok(()) => emit(
                        &event_tx,
                        &waker,
                        Event::Setup {
                            repo,
                            profile,
                            first_run_done,
                        },
                    ),
                    Err(message) => emit(&event_tx, &waker, Event::Error(message)),
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(store) = store.as_ref() {
                    push_snapshot_if_changed(store, &mut last_snapshot, &event_tx, &waker);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                login_cancel.cancel();
                for task in login_tasks.drain(..) {
                    let _ = runtime.block_on(task);
                }
                if let Some(store) = store.as_mut() {
                    stop_all_previews(PreviewCtx {
                        store,
                        runtime: &runtime,
                        previews: &mut previews,
                        last_snapshot: &mut last_snapshot,
                        event_tx: &event_tx,
                        waker: &waker,
                    });
                } else {
                    drop_all_previews(&runtime, &mut previews);
                }
                if let Some(runner) = active_runner.take() {
                    runner.cancel.cancel();
                    let _ = runner.join.join();
                }
                break;
            }
        }
    }
}

/// Background inbox runner owned by the engine thread.
struct ActiveRunner {
    cancel: CancellationToken,
    join: JoinHandle<Result<(), String>>,
}

/// Running Rojo preview servers owned by the engine thread.
#[derive(Default)]
struct ActivePreviews {
    pool: PortPool,
    servers: BTreeMap<TaskId, PreviewServer>,
}

/// Repo paths remembered from [`Command::StartRunner`] / [`Command::SetRepo`] for recovery.
#[derive(Debug, Clone)]
struct RunnerPaths {
    repo: PathBuf,
    worktree_root: PathBuf,
}

struct StartRunnerArgs {
    repo: PathBuf,
    target: String,
    profile: Option<PathBuf>,
    worktree_root: Option<PathBuf>,
}

struct StartRunnerCtx<'a> {
    store: &'a Store,
    app: &'a AppDirs,
    providers: &'a ProviderFactory,
    data_dir: &'a Path,
    event_tx: &'a Sender<Event>,
    waker: &'a Arc<dyn Fn() + Send + Sync>,
}

fn reap_runner_if_finished(
    active: &mut Option<ActiveRunner>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let finished = active.as_ref().is_some_and(|r| r.join.is_finished());
    if !finished {
        return;
    }
    let Some(runner) = active.take() else {
        return;
    };
    let message = match runner.join.join() {
        Ok(Ok(())) => "runner finished".into(),
        Ok(Err(err)) => format!("runner error: {err}"),
        Err(_) => "runner thread panicked".into(),
    };
    emit(
        event_tx,
        waker,
        Event::RunnerState {
            running: false,
            message,
        },
    );
}

fn stop_runner(
    active: &mut Option<ActiveRunner>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let Some(runner) = active.as_ref() else {
        emit(
            event_tx,
            waker,
            Event::RunnerState {
                running: false,
                message: "runner is not running".into(),
            },
        );
        return;
    };
    if runner.cancel.is_cancelled() {
        emit(
            event_tx,
            waker,
            Event::RunnerState {
                running: true,
                message: "runner is stopping".into(),
            },
        );
        return;
    }
    runner.cancel.cancel();
    emit(
        event_tx,
        waker,
        Event::RunnerState {
            running: true,
            message: "runner stopping".into(),
        },
    );
}

/// Returns whether the runner thread was actually started.
fn start_runner(
    ctx: StartRunnerCtx<'_>,
    args: StartRunnerArgs,
    active: &mut Option<ActiveRunner>,
) -> bool {
    reap_runner_if_finished(active, ctx.event_tx, ctx.waker);
    if active.is_some() {
        emit(
            ctx.event_tx,
            ctx.waker,
            Event::RunnerState {
                running: true,
                message: "a runner is already running".into(),
            },
        );
        return false;
    }

    let profile = match args.profile.as_ref() {
        Some(path) => {
            let resolved = resolve_profile_path(path);
            match ProjectProfile::load(&resolved) {
                Ok(profile) => profile,
                Err(err) => {
                    emit(
                        ctx.event_tx,
                        ctx.waker,
                        Event::PreviewAvailable { rojo: false },
                    );
                    emit(
                        ctx.event_tx,
                        ctx.waker,
                        Event::RunnerState {
                            running: false,
                            message: format!("could not load profile: {err}"),
                        },
                    );
                    return false;
                }
            }
        }
        None => ProjectProfile::without_checks("none"),
    };
    emit(
        ctx.event_tx,
        ctx.waker,
        Event::PreviewAvailable {
            rojo: profile_has_rojo(&profile),
        },
    );

    // Fast path only: build agent handles without login checks (those run on the runner thread).
    let agents =
        match build_runner_agents(ctx.store, ctx.app, ctx.providers, ctx.event_tx, ctx.waker) {
            Ok(agents) => agents,
            Err(err) => {
                emit(
                    ctx.event_tx,
                    ctx.waker,
                    Event::RunnerState {
                        running: false,
                        message: err,
                    },
                );
                return false;
            }
        };
    if agents.is_empty() {
        emit(
            ctx.event_tx,
            ctx.waker,
            Event::RunnerState {
                running: false,
                message: "no agents configured; add one before starting".into(),
            },
        );
        return false;
    }

    let orchestrator = match ctx.store.orchestrator() {
        Ok(orch) => orch.map(|a| a.id),
        Err(err) => {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::RunnerState {
                    running: false,
                    message: err.to_string(),
                },
            );
            return false;
        }
    };

    let worktree_root = args.worktree_root.unwrap_or_else(swarm_git::default_root);
    let db = ctx.data_dir.join(DB_FILE);
    let cfg = RunnerConfig {
        db,
        repo: args.repo,
        target: args.target,
        worktree_root,
        profile,
        run_timeout: DEFAULT_RUN_TIMEOUT,
        orchestrator_timeout: DEFAULT_ORCHESTRATOR_TIMEOUT,
        rate_limit_backoff: crate::runner::DEFAULT_RATE_LIMIT_BACKOFF,
        max_retries: crate::runner::DEFAULT_MAX_RETRIES,
        simple_file_limit: crate::runner::DEFAULT_SIMPLE_FILE_LIMIT,
        conflict_scan_every: crate::runner::DEFAULT_CONFLICT_SCAN_EVERY,
    };
    let cancel = CancellationToken::new();
    let child = cancel.child_token();
    let event_tx = ctx.event_tx.clone();
    let waker = Arc::clone(ctx.waker);
    let join = match thread::Builder::new()
        .name("swarm-runner".into())
        .spawn(move || run_inbox_on_thread(cfg, agents, orchestrator, child, event_tx, waker))
    {
        Ok(join) => join,
        Err(err) => {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::RunnerState {
                    running: false,
                    message: format!("could not start the runner thread: {err}"),
                },
            );
            return false;
        }
    };

    *active = Some(ActiveRunner { cancel, join });
    emit(
        ctx.event_tx,
        ctx.waker,
        Event::RunnerState {
            running: true,
            message: "starting runner…".into(),
        },
    );
    true
}

struct PreviewCtx<'a> {
    store: &'a mut Store,
    runtime: &'a tokio::runtime::Runtime,
    previews: &'a mut ActivePreviews,
    last_snapshot: &'a mut Option<Snapshot>,
    event_tx: &'a Sender<Event>,
    waker: &'a Arc<dyn Fn() + Send + Sync>,
}

fn start_preview(ctx: PreviewCtx<'_>, task: TaskId, rojo: &str) {
    if let Some(server) = ctx.previews.servers.get(&task) {
        let port = server.port();
        let message = format!("preview for {task} is already running on port {port}");
        if let Err(err) = ctx.store.add_event("preview", Some(task), None, &message) {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("could not record preview event: {err}")),
            );
        }
        emit(ctx.event_tx, ctx.waker, Event::Error(message));
        push_snapshot_if_changed(ctx.store, ctx.last_snapshot, ctx.event_tx, ctx.waker);
        return;
    }

    let record = match ctx.store.task(task) {
        Ok(Some(record)) => record,
        Ok(None) => {
            let message = format!("no task named {task}");
            preview_side_effect(
                ctx.store,
                ctx.last_snapshot,
                ctx.event_tx,
                ctx.waker,
                task,
                None,
                &message,
            );
            emit(ctx.event_tx, ctx.waker, Event::Error(message));
            return;
        }
        Err(err) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(err.to_string()));
            return;
        }
    };
    if !previewable_state(record.state().name()) {
        let message = format!(
            "task {task} is {}; preview needs running, reviewing, or held",
            record.state().name()
        );
        preview_side_effect(
            ctx.store,
            ctx.last_snapshot,
            ctx.event_tx,
            ctx.waker,
            task,
            None,
            &message,
        );
        emit(ctx.event_tx, ctx.waker, Event::Error(message));
        return;
    }

    let run = match ctx.store.task_run(task) {
        Ok(Some(run)) => run,
        Ok(None) => {
            let message = format!("task {task} has no worktree");
            preview_side_effect(
                ctx.store,
                ctx.last_snapshot,
                ctx.event_tx,
                ctx.waker,
                task,
                None,
                &message,
            );
            emit(ctx.event_tx, ctx.waker, Event::Error(message));
            return;
        }
        Err(err) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(err.to_string()));
            return;
        }
    };
    if !run.worktree.is_dir() {
        let message = format!(
            "task {task} worktree folder is missing or inaccessible: {}",
            run.worktree.display()
        );
        preview_side_effect(
            ctx.store,
            ctx.last_snapshot,
            ctx.event_tx,
            ctx.waker,
            task,
            None,
            &message,
        );
        emit(ctx.event_tx, ctx.waker, Event::Error(message));
        return;
    }

    let rojo = if rojo.trim().is_empty() {
        "rojo"
    } else {
        rojo.trim()
    };
    // Enter the runtime so PreviewServer can spawn without blocking this thread on the child.
    let started = {
        let _enter = ctx.runtime.enter();
        start_managed(
            &mut ctx.previews.pool,
            task,
            &run.worktree,
            DEFAULT_PROJECT_FILE,
            rojo,
        )
    };
    match started {
        Ok(started) => {
            if started.removed_stale
                && let Err(err) =
                    ctx.store
                        .add_event("warning", Some(task), None, STALE_PREVIEW_REMOVED)
            {
                emit(
                    ctx.event_tx,
                    ctx.waker,
                    Event::Error(format!("could not record preview warning: {err}")),
                );
            }
            let port = started.server.port();
            let message = format!("serving on port {port}");
            ctx.previews.servers.insert(task, started.server);
            preview_side_effect(
                ctx.store,
                ctx.last_snapshot,
                ctx.event_tx,
                ctx.waker,
                task,
                Some(port),
                &message,
            );
        }
        Err(err) => {
            let message = format!("preview for {task} failed: {err}");
            preview_side_effect(
                ctx.store,
                ctx.last_snapshot,
                ctx.event_tx,
                ctx.waker,
                task,
                None,
                &message,
            );
            emit(ctx.event_tx, ctx.waker, Event::Error(message));
        }
    }
}

/// Stop one task's preview when present. Returns whether a server was stopped.
fn stop_preview_if_any(ctx: PreviewCtx<'_>, task: TaskId) -> bool {
    let Some(server) = ctx.previews.servers.remove(&task) else {
        return false;
    };
    if let Err(err) = ctx
        .runtime
        .block_on(stop_managed(&mut ctx.previews.pool, task, server))
    {
        let message = format!("preview for {task} stop cleanup failed: {err}");
        preview_side_effect(
            ctx.store,
            ctx.last_snapshot,
            ctx.event_tx,
            ctx.waker,
            task,
            None,
            &message,
        );
        emit(ctx.event_tx, ctx.waker, Event::Error(message));
        return true;
    }
    preview_side_effect(
        ctx.store,
        ctx.last_snapshot,
        ctx.event_tx,
        ctx.waker,
        task,
        None,
        "stopped",
    );
    true
}

fn stop_all_previews(ctx: PreviewCtx<'_>) {
    let tasks: Vec<TaskId> = ctx.previews.servers.keys().copied().collect();
    for task in tasks {
        stop_preview_if_any(
            PreviewCtx {
                store: ctx.store,
                runtime: ctx.runtime,
                previews: ctx.previews,
                last_snapshot: ctx.last_snapshot,
                event_tx: ctx.event_tx,
                waker: ctx.waker,
            },
            task,
        );
    }
}

fn drop_all_previews(runtime: &tokio::runtime::Runtime, previews: &mut ActivePreviews) {
    let servers = std::mem::take(&mut previews.servers);
    for (task, server) in servers {
        let _ = runtime.block_on(stop_managed(&mut previews.pool, task, server));
    }
}

/// Stop previews whose process died or whose task left running/reviewing/held.
fn reap_previews(ctx: PreviewCtx<'_>) {
    if ctx.previews.servers.is_empty() {
        return;
    }
    let mut stop = Vec::new();
    for (task, server) in &ctx.previews.servers {
        if !server.is_running() {
            stop.push(*task);
            continue;
        }
        match ctx.store.task(*task) {
            Ok(Some(record)) if previewable_state(record.state().name()) => {}
            Ok(_) => stop.push(*task),
            Err(_) => stop.push(*task),
        }
    }
    for task in stop {
        stop_preview_if_any(
            PreviewCtx {
                store: ctx.store,
                runtime: ctx.runtime,
                previews: ctx.previews,
                last_snapshot: ctx.last_snapshot,
                event_tx: ctx.event_tx,
                waker: ctx.waker,
            },
            task,
        );
    }
}

fn preview_side_effect(
    store: &mut Store,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
    task: TaskId,
    port: Option<u16>,
    message: &str,
) {
    if let Err(err) = store.add_event("preview", Some(task), None, message) {
        emit(
            event_tx,
            waker,
            Event::Error(format!("could not record preview event: {err}")),
        );
    }
    emit(
        event_tx,
        waker,
        Event::Preview {
            task,
            port,
            message: message.to_owned(),
        },
    );
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn load_diff(
    store: &Store,
    runtime: &tokio::runtime::Runtime,
    task: TaskId,
    merge_target: &str,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let body = match store.task_run(task) {
        Ok(None) => DiffBody::Unavailable("no run recorded for this task".into()),
        Ok(Some(run)) => {
            if !run.worktree.is_dir() {
                DiffBody::Unavailable(format!("worktree is gone: {}", run.worktree.display()))
            } else {
                let target = if merge_target.trim().is_empty() {
                    DEFAULT_DIFF_TARGET
                } else {
                    merge_target
                };
                let worktree = run.worktree.clone();
                match runtime.block_on(swarm_git::branch_diff(&worktree, target)) {
                    Ok(text) => DiffBody::Text(cap_diff_text(text)),
                    Err(err) => DiffBody::Unavailable(format!("git diff failed: {err}")),
                }
            }
        }
        Err(err) => DiffBody::Unavailable(format!("could not read the task run: {err}")),
    };
    emit(event_tx, waker, Event::Diff { task, body });
}

fn refresh_usage(store: &Store, event_tx: &Sender<Event>, waker: &Arc<dyn Fn() + Send + Sync>) {
    match crate::usage::usage_dashboard(store, Timestamp::now()) {
        Ok(dashboard) => emit(event_tx, waker, Event::Usage(dashboard)),
        Err(err) => emit(
            event_tx,
            waker,
            Event::Error(format!("could not build usage dashboard: {err}")),
        ),
    }
}

fn refresh_timeline(
    store: &Store,
    since: Timestamp,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let until = Timestamp::now();
    let since = if since.0 > until.0 { until } else { since };
    match crate::timeline::timeline_view(store, since, until) {
        Ok(view) => emit(event_tx, waker, Event::Timeline(view)),
        Err(err) => emit(
            event_tx,
            waker,
            Event::Error(format!("could not build timeline: {err}")),
        ),
    }
}

const NO_REPO_MESSAGE: &str = "start the runner once so Swarm knows the repo";

fn format_recovered(recovered: &crate::Recovered) -> String {
    match recovered {
        crate::Recovered::Requeued(id) => format!("{id} is queued again"),
        crate::Recovered::Resubmitted { from, new } => {
            format!("{from} submitted again as {new}")
        }
        crate::Recovered::Accepted(id) => {
            format!("{id} accepted; checks still run before merge")
        }
        crate::Recovered::Discarded(id) => format!("{id} discarded"),
    }
}

fn emit_task_action(
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
    task: TaskId,
    message: String,
) {
    emit(event_tx, waker, Event::TaskAction { task, message });
}

fn recover_accept(
    store: &mut Store,
    task: TaskId,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let message = match crate::accept(store, task) {
        Ok(recovered) => format_recovered(&recovered),
        Err(err) => err.to_string(),
    };
    emit_task_action(event_tx, waker, task, message);
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn recover_requeue(
    store: &mut Store,
    runtime: &tokio::runtime::Runtime,
    paths: Option<&RunnerPaths>,
    task: TaskId,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let Some(paths) = paths else {
        emit_task_action(event_tx, waker, task, NO_REPO_MESSAGE.into());
        return;
    };
    let worktrees = match swarm_git::Worktrees::new(paths.worktree_root.clone()) {
        Ok(trees) => trees,
        Err(err) => {
            emit_task_action(event_tx, waker, task, err.to_string());
            return;
        }
    };
    let message = match runtime.block_on(crate::requeue(store, &worktrees, &paths.repo, task)) {
        Ok(recovered) => format_recovered(&recovered),
        Err(err) => err.to_string(),
    };
    emit_task_action(event_tx, waker, task, message);
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn recover_discard(
    store: &mut Store,
    runtime: &tokio::runtime::Runtime,
    paths: Option<&RunnerPaths>,
    task: TaskId,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let Some(paths) = paths else {
        emit_task_action(event_tx, waker, task, NO_REPO_MESSAGE.into());
        return;
    };
    let worktrees = match swarm_git::Worktrees::new(paths.worktree_root.clone()) {
        Ok(trees) => trees,
        Err(err) => {
            emit_task_action(event_tx, waker, task, err.to_string());
            return;
        }
    };
    let message = match runtime.block_on(crate::discard(store, &worktrees, &paths.repo, task)) {
        Ok(recovered) => format_recovered(&recovered),
        Err(err) => err.to_string(),
    };
    emit_task_action(event_tx, waker, task, message);
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

/// Truncate `text` to at most [`DIFF_TEXT_CAP`] bytes on a char boundary.
fn cap_diff_text(text: String) -> String {
    if text.len() <= DIFF_TEXT_CAP {
        return text;
    }
    let mut end = DIFF_TEXT_CAP;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let Some(kept) = text.get(..end) else {
        return text;
    };
    let mut out = kept.to_owned();
    out.push_str("\n… (diff truncated at 2 MB)");
    out
}

fn run_inbox_on_thread(
    cfg: RunnerConfig,
    agents: Vec<RunnerAgent>,
    orchestrator: Option<AgentId>,
    cancel: CancellationToken,
    event_tx: Sender<Event>,
    waker: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    let mut store = Store::open(&cfg.db).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    runtime.block_on(async move {
        let agents = filter_logged_in_agents(agents, &cancel, &event_tx, &waker).await?;
        if agents.is_empty() {
            return Err("no logged-in agents; log one in before starting".into());
        }
        let orchestrator = orchestrator.filter(|id| agents.iter().any(|a| &a.id == id));
        let names: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
        let started_message = match &orchestrator {
            Some(id) => format!(
                "running with {} ({}); orchestrator {id}",
                names.join(", "),
                agents.len()
            ),
            None => format!(
                "running with {} ({}); no orchestrator",
                names.join(", "),
                agents.len()
            ),
        };
        emit(
            &event_tx,
            &waker,
            Event::RunnerState {
                running: true,
                message: started_message,
            },
        );

        let mut runner =
            Runner::new(cfg, agents, orchestrator, cancel.clone()).map_err(|e| e.to_string())?;
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut last_status: Option<String> = None;

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }

            // Prefer Runner::in_flight; fall back to store pending so the bar shows work
            // about to start (run_until_idle holds the runner mutably, so we cannot poll mid-run).
            let count = runner.in_flight().max(pending_work_count(&store));
            publish_runner_status(count, &in_flight, &mut last_status, &event_tx, &waker);

            runner
                .run_until_idle(&mut store)
                .await
                .map_err(|e| e.to_string())?;

            if cancel.is_cancelled() {
                return Ok(());
            }

            publish_runner_status(0, &in_flight, &mut last_status, &event_tx, &waker);

            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                () = tokio::time::sleep(RUNNER_IDLE_POLL) => {}
            }
        }
    })
}

/// Status text for the run bar while the runner thread is alive.
fn runner_status_message(in_flight: usize) -> String {
    if in_flight == 0 {
        "running — idle, waiting for tasks".into()
    } else {
        format!("running — {in_flight} in flight")
    }
}

/// Queued / running / reviewing tasks still waiting on the runner.
fn pending_work_count(store: &Store) -> usize {
    match store.tasks() {
        Ok(tasks) => tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.state(),
                    TaskState::Queued | TaskState::Running | TaskState::Reviewing
                )
            })
            .count(),
        Err(_) => 0,
    }
}

/// Emit [`Event::RunnerState`] only when the status text changes.
fn publish_runner_status(
    count: usize,
    in_flight: &AtomicUsize,
    last_status: &mut Option<String>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    in_flight.store(count, Ordering::Relaxed);
    let message = runner_status_message(count);
    if last_status.as_ref() == Some(&message) {
        return;
    }
    *last_status = Some(message.clone());
    emit(
        event_tx,
        waker,
        Event::RunnerState {
            running: true,
            message,
        },
    );
}

/// Drop agents that are not logged in. Reports each skip through [`Event::Error`].
async fn filter_logged_in_agents(
    agents: Vec<RunnerAgent>,
    cancel: &CancellationToken,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) -> Result<Vec<RunnerAgent>, String> {
    let mut kept = Vec::new();
    for agent in agents {
        if cancel.is_cancelled() {
            return Err("runner stopped while checking logins".into());
        }
        let status = driver::check_login(
            agent.provider.as_ref(),
            &agent.context,
            LOGIN_CHECK_TIMEOUT,
            cancel.child_token(),
        )
        .await;
        match status {
            Ok(LoginStatus::LoggedIn) => kept.push(agent),
            Ok(LoginStatus::LoggedOut) => emit(
                event_tx,
                waker,
                Event::Error(format!(
                    "Skipping {}: logged out (check login from the agents panel)",
                    agent.id
                )),
            ),
            Ok(LoginStatus::Unknown { reason }) => emit(
                event_tx,
                waker,
                Event::Error(format!("Skipping {}: login unknown ({reason})", agent.id)),
            ),
            Err(err) => emit(
                event_tx,
                waker,
                Event::Error(format!("Skipping {}: {err}", agent.id)),
            ),
        }
    }
    Ok(kept)
}

/// Build runner agents from the store without blocking on login checks (M5.2b).
fn build_runner_agents(
    store: &Store,
    app: &AppDirs,
    providers: &ProviderFactory,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) -> Result<Vec<RunnerAgent>, String> {
    let records = store.agents().map_err(|e| e.to_string())?;
    let mut agents = Vec::new();
    for record in records {
        let provider: Arc<dyn Provider> = Arc::from((providers)(record.provider, record.model));
        let profile = match app.ensure_profile(&record.id, record.provider) {
            Ok(profile) => profile,
            Err(err) => {
                emit(
                    event_tx,
                    waker,
                    Event::Error(format!(
                        "Skipping {}: could not open the profile folder: {err}",
                        record.id
                    )),
                );
                continue;
            }
        };
        let context = match AgentContext::resolve(provider.as_ref(), profile) {
            Ok(context) => context,
            Err(err) => {
                emit(
                    event_tx,
                    waker,
                    Event::Error(format!("Skipping {}: {err}", record.id)),
                );
                continue;
            }
        };
        agents.push(RunnerAgent {
            id: record.id.clone(),
            provider,
            context,
            concurrency_cap: record.concurrency_cap,
        });
    }
    Ok(agents)
}

struct AddAgentArgs {
    id: String,
    provider: ProviderKind,
    display_name: String,
    concurrency_cap: u8,
    model: Option<String>,
    orchestrator: bool,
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
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    match store.add_task(prompt) {
        Ok(record) => {
            emit(event_tx, waker, Event::TaskQueued(record.id));
            push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
        }
        Err(e) => emit(event_tx, waker, Event::Error(e.to_string())),
    }
}

fn add_agent(
    store: &mut Store,
    app: &AppDirs,
    providers: &ProviderFactory,
    args: AddAgentArgs,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let id = match AgentId::new(args.id.clone()) {
        Ok(id) => id,
        Err(e) => {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    };
    let provider = (providers)(args.provider, args.model.clone());
    match store.agent(&id) {
        Ok(Some(_)) => {
            emit(
                event_tx,
                waker,
                Event::Error(format!("an agent named {:?} already exists", id.as_str())),
            );
            return;
        }
        Ok(None) => {}
        Err(e) => {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    }
    if provider.login_isolation() == LoginIsolation::MachineWide {
        match store.agents() {
            Ok(agents) => {
                let existing: Vec<String> = agents
                    .into_iter()
                    .filter(|a| a.provider == args.provider)
                    .map(|a| a.id.as_str().to_owned())
                    .collect();
                if !existing.is_empty() {
                    emit(
                        event_tx,
                        waker,
                        Event::Error(format!(
                            "{} keeps one login per OS user (outside any profile folder), so a \
                             second agent would share the account of {}; add one agent per \
                             provider like this",
                            args.provider.display_name(),
                            existing.join(", ")
                        )),
                    );
                    return;
                }
            }
            Err(e) => {
                emit(event_tx, waker, Event::Error(e.to_string()));
                return;
            }
        }
    }

    let reused = app.profile_dir(&id).exists();
    if let Err(e) = app.ensure_profile(&id, args.provider) {
        emit(
            event_tx,
            waker,
            Event::Error(format!("could not set up the profile folder: {e}")),
        );
        return;
    }

    let mut new = NewAgent::new(id.clone(), args.provider);
    if !args.display_name.trim().is_empty() {
        new.display_name = args.display_name;
    }
    new.concurrency_cap = args.concurrency_cap;
    new.model = args.model;
    let mut record = match store.add_agent(new) {
        Ok(record) => record,
        Err(e) => {
            if !reused {
                let _ = app.remove_profile(&id);
            }
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    };

    let make_orchestrator = args.orchestrator
        || (args.provider == ProviderKind::Claude && store.orchestrator().ok().flatten().is_none());
    if make_orchestrator {
        if let Err(e) = store.set_orchestrator(Some(&record.id)) {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
        record.is_orchestrator = true;
    }

    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn remove_agent(
    store: &Store,
    app: &AppDirs,
    id_raw: &str,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let id = match AgentId::new(id_raw.to_owned()) {
        Ok(id) => id,
        Err(e) => {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    };
    match store.agent(&id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            emit(
                event_tx,
                waker,
                Event::Error(format!("no agent named {:?}", id.as_str())),
            );
            return;
        }
        Err(e) => {
            emit(event_tx, waker, Event::Error(e.to_string()));
            return;
        }
    }
    if let Err(e) = store.remove_agent(&id) {
        emit(event_tx, waker, Event::Error(e.to_string()));
        return;
    }
    if let Err(e) = app.remove_profile(&id) {
        emit(
            event_tx,
            waker,
            Event::Error(format!(
                "the agent is removed, but its profile folder was not deleted: {e}"
            )),
        );
    }
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn set_orchestrator(
    store: &mut Store,
    id_raw: Option<&str>,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let id = match id_raw {
        None => None,
        Some(raw) => match AgentId::new(raw.to_owned()) {
            Ok(id) => Some(id),
            Err(e) => {
                emit(event_tx, waker, Event::Error(e.to_string()));
                return;
            }
        },
    };
    // Same store transaction the CLI uses (`Store::set_orchestrator`).
    if let Err(e) = store.set_orchestrator(id.as_ref()) {
        emit(event_tx, waker, Event::Error(e.to_string()));
        return;
    }
    let message = match &id {
        Some(id) => format!("set to {}", id.as_str()),
        None => "cleared".to_owned(),
    };
    if let Err(e) = store.add_event("orchestrator", None, id.as_ref(), &message) {
        emit(event_tx, waker, Event::Error(e.to_string()));
        return;
    }
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

struct CheckLoginCtx<'a> {
    store: &'a Store,
    app: &'a AppDirs,
    providers: &'a ProviderFactory,
    runtime: &'a tokio::runtime::Runtime,
    login_cancel: &'a CancellationToken,
    login_inflight: &'a Arc<Mutex<HashSet<String>>>,
    event_tx: &'a Sender<Event>,
    waker: &'a Arc<dyn Fn() + Send + Sync>,
}

/// Start a login check on the engine tokio runtime. Returns a join handle when a new check
/// was spawned; `None` when the request was rejected (bad id, already running, …).
fn start_check_login(ctx: CheckLoginCtx<'_>, id_raw: &str) -> Option<tokio::task::JoinHandle<()>> {
    let id = match AgentId::new(id_raw.to_owned()) {
        Ok(id) => id,
        Err(e) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(e.to_string()));
            return None;
        }
    };
    let id_str = id.as_str().to_owned();
    let record = match ctx.store.agent(&id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("no agent named {:?}", id.as_str())),
            );
            return None;
        }
        Err(e) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(e.to_string()));
            return None;
        }
    };

    {
        let mut set = match ctx.login_inflight.lock() {
            Ok(set) => set,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !set.insert(id_str.clone()) {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!(
                    "login check for {id_str} is already running; ignoring duplicate"
                )),
            );
            return None;
        }
    }

    let provider = (ctx.providers)(record.provider, record.model.clone());
    let profile = match ctx.app.ensure_profile(&id, record.provider) {
        Ok(profile) => profile,
        Err(e) => {
            clear_login_inflight(ctx.login_inflight, &id_str);
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("could not open the profile folder: {e}")),
            );
            return None;
        }
    };
    let agent_ctx = match AgentContext::resolve(provider.as_ref(), profile) {
        Ok(agent_ctx) => agent_ctx,
        Err(e) => {
            clear_login_inflight(ctx.login_inflight, &id_str);
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("login check for {id_str}: {e}")),
            );
            return None;
        }
    };

    emit(
        ctx.event_tx,
        ctx.waker,
        Event::LoginStatus {
            id: id_str.clone(),
            status: LOGIN_STATUS_CHECKING.into(),
        },
    );

    let cancel = ctx.login_cancel.child_token();
    let event_tx = ctx.event_tx.clone();
    let waker = Arc::clone(ctx.waker);
    let inflight = Arc::clone(ctx.login_inflight);
    Some(ctx.runtime.spawn(async move {
        let status =
            driver::check_login(provider.as_ref(), &agent_ctx, LOGIN_CHECK_TIMEOUT, cancel).await;
        match status {
            Ok(status) => emit(
                &event_tx,
                &waker,
                Event::LoginStatus {
                    id: id_str.clone(),
                    status: format_login_status(&status),
                },
            ),
            Err(e) => emit(
                &event_tx,
                &waker,
                Event::Error(format!("login check for {id_str}: {e}")),
            ),
        }
        clear_login_inflight(&inflight, &id_str);
    }))
}

fn clear_login_inflight(inflight: &Arc<Mutex<HashSet<String>>>, id: &str) {
    let mut set = match inflight.lock() {
        Ok(set) => set,
        Err(poisoned) => poisoned.into_inner(),
    };
    set.remove(id);
}

struct OpenLoginCtx<'a> {
    store: &'a mut Store,
    app: &'a AppDirs,
    providers: &'a ProviderFactory,
    runtime: &'a tokio::runtime::Runtime,
    data_dir: &'a Path,
    login_cli: Option<&'a Path>,
    login_cancel: &'a CancellationToken,
    login_inflight: &'a Arc<Mutex<HashSet<String>>>,
    login_windows: &'a Arc<Mutex<HashSet<String>>>,
    last_snapshot: &'a mut Option<Snapshot>,
    event_tx: &'a Sender<Event>,
    waker: &'a Arc<dyn Fn() + Send + Sync>,
}

/// Open a visible console running `swarm-cli agent login`, then re-check login status.
fn start_open_login(ctx: OpenLoginCtx<'_>, id_raw: &str) -> Option<tokio::task::JoinHandle<()>> {
    let id = match AgentId::new(id_raw.to_owned()) {
        Ok(id) => id,
        Err(e) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(e.to_string()));
            return None;
        }
    };
    let id_str = id.as_str().to_owned();
    let record = match ctx.store.agent(&id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("no agent named {:?}", id.as_str())),
            );
            return None;
        }
        Err(e) => {
            emit(ctx.event_tx, ctx.waker, Event::Error(e.to_string()));
            return None;
        }
    };

    {
        let mut set = match ctx.login_windows.lock() {
            Ok(set) => set,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !set.insert(id_str.clone()) {
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!(
                    "login window for {id_str} is already open; ignoring duplicate"
                )),
            );
            return None;
        }
    }

    let provider = (ctx.providers)(record.provider, record.model.clone());
    let profile = match ctx.app.ensure_profile(&id, record.provider) {
        Ok(profile) => profile,
        Err(e) => {
            clear_login_inflight(ctx.login_windows, &id_str);
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("could not open the profile folder: {e}")),
            );
            return None;
        }
    };
    let agent_ctx = match AgentContext::resolve(provider.as_ref(), profile) {
        Ok(agent_ctx) => agent_ctx,
        Err(e) => {
            clear_login_inflight(ctx.login_windows, &id_str);
            emit(
                ctx.event_tx,
                ctx.waker,
                Event::Error(format!("login check for {id_str}: {e}")),
            );
            return None;
        }
    };

    let Some(cli_path) = resolve_login_cli(ctx.login_cli) else {
        clear_login_inflight(ctx.login_windows, &id_str);
        let message = login_cli_missing_message(&id_str);
        login_window_side_effect(
            ctx.store,
            ctx.last_snapshot,
            ctx.event_tx,
            ctx.waker,
            &id,
            &message,
        );
        return None;
    };

    let data_dir = ctx.data_dir.to_path_buf();
    let child = match swarm_platform::process::spawn_console(
        &cli_path,
        [
            OsString::from("--data-dir"),
            data_dir.as_os_str().to_owned(),
            OsString::from("agent"),
            OsString::from("login"),
            OsString::from(id_str.as_str()),
        ],
    ) {
        Ok(child) => child,
        Err(e) => {
            clear_login_inflight(ctx.login_windows, &id_str);
            let message = format!("could not open login window: {e}");
            login_window_side_effect(
                ctx.store,
                ctx.last_snapshot,
                ctx.event_tx,
                ctx.waker,
                &id,
                &message,
            );
            return None;
        }
    };

    login_window_side_effect(
        ctx.store,
        ctx.last_snapshot,
        ctx.event_tx,
        ctx.waker,
        &id,
        "opened",
    );

    let cancel = ctx.login_cancel.child_token();
    let event_tx = ctx.event_tx.clone();
    let waker = Arc::clone(ctx.waker);
    let windows = Arc::clone(ctx.login_windows);
    let inflight = Arc::clone(ctx.login_inflight);
    let data_dir_for_event = data_dir;
    let id_for_event = id.clone();
    Some(ctx.runtime.spawn(async move {
        let wait_message = match child.wait_async().await {
            Ok(_) => "closed".to_owned(),
            Err(e) => format!("login window wait failed: {e}"),
        };
        record_login_store_event(&data_dir_for_event, Some(&id_for_event), &wait_message);
        emit(
            &event_tx,
            &waker,
            Event::LoginWindow {
                id: id_str.clone(),
                message: wait_message,
            },
        );
        clear_login_inflight(&windows, &id_str);

        // Same login-status check as CheckLogin, after the console closes.
        {
            let mut set = match inflight.lock() {
                Ok(set) => set,
                Err(poisoned) => poisoned.into_inner(),
            };
            if !set.insert(id_str.clone()) {
                return;
            }
        }
        emit(
            &event_tx,
            &waker,
            Event::LoginStatus {
                id: id_str.clone(),
                status: LOGIN_STATUS_CHECKING.into(),
            },
        );
        let status =
            driver::check_login(provider.as_ref(), &agent_ctx, LOGIN_CHECK_TIMEOUT, cancel).await;
        match status {
            Ok(status) => emit(
                &event_tx,
                &waker,
                Event::LoginStatus {
                    id: id_str.clone(),
                    status: format_login_status(&status),
                },
            ),
            Err(e) => emit(
                &event_tx,
                &waker,
                Event::Error(format!("login check for {id_str}: {e}")),
            ),
        }
        clear_login_inflight(&inflight, &id_str);
    }))
}

fn login_window_side_effect(
    store: &mut Store,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
    id: &AgentId,
    message: &str,
) {
    if let Err(err) = store.add_event("login", None, Some(id), message) {
        emit(
            event_tx,
            waker,
            Event::Error(format!("could not record login event: {err}")),
        );
    }
    emit(
        event_tx,
        waker,
        Event::LoginWindow {
            id: id.as_str().to_owned(),
            message: message.to_owned(),
        },
    );
    push_snapshot_if_changed(store, last_snapshot, event_tx, waker);
}

fn record_login_store_event(data_dir: &Path, agent: Option<&AgentId>, message: &str) {
    let db = data_dir.join(DB_FILE);
    let Ok(store) = Store::open(&db) else {
        return;
    };
    let _ = store.add_event("login", None, agent, message);
}

fn format_login_status(status: &LoginStatus) -> String {
    match status {
        LoginStatus::LoggedIn => "logged in".into(),
        LoginStatus::LoggedOut => "logged out".into(),
        LoginStatus::Unknown { reason } => {
            if reason.contains("timed out") {
                "unknown (timed out)".into()
            } else if reason.is_empty() {
                "unknown".into()
            } else {
                format!("unknown: {reason}")
            }
        }
    }
}

fn push_snapshot_if_changed(
    store: &Store,
    last_snapshot: &mut Option<Snapshot>,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let snapshot = match build_snapshot(store) {
        Ok(snapshot) => snapshot,
        Err(e) => {
            emit(event_tx, waker, Event::Error(e));
            return;
        }
    };
    if last_snapshot.as_ref() == Some(&snapshot) {
        return;
    }
    *last_snapshot = Some(snapshot.clone());
    emit(event_tx, waker, Event::Snapshot(snapshot));
}

fn build_snapshot(store: &Store) -> Result<Snapshot, String> {
    let board = store
        .board_snapshot(SNAPSHOT_EVENT_LIMIT)
        .map_err(|e| e.to_string())?;
    let mut snapshot = Snapshot::from(&board);
    let now = Timestamp::now();
    for agent in &mut snapshot.agents {
        if let Ok(id) = AgentId::new(agent.id.clone()) {
            agent.rate_limited_until_ms = match store.rate_limit(&id, now) {
                Ok(limit) => limit.map(|r| r.until.0),
                Err(err) => return Err(err.to_string()),
            };
        }
    }
    for task in &mut snapshot.tasks {
        task.has_worktree = match store.task_run(task.id) {
            Ok(Some(run)) => run.worktree.is_dir(),
            Ok(None) => false,
            Err(err) => return Err(err.to_string()),
        };
        match store.subtask_spec(task.id) {
            Ok(Some(spec)) => {
                task.parent_id = Some(spec.parent);
                task.subtask_title = Some(spec.title);
                task.depends_on = spec.depends_on;
                task.owns = spec.owns;
                task.resources = spec.resources;
            }
            Ok(None) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    snapshot.agent_output = agent_output_from_store(store)?;
    Ok(snapshot)
}

/// Last [`AGENT_OUTPUT_LIMIT`] output events per agent, newest last, via existing store reads.
fn agent_output_from_store(store: &Store) -> Result<BTreeMap<String, Vec<EventRow>>, String> {
    let agents = store.agents().map_err(|e| e.to_string())?;
    let tasks = store.tasks().map_err(|e| e.to_string())?;
    let mut by_agent: BTreeMap<String, Vec<EventRow>> = BTreeMap::new();
    for agent in &agents {
        by_agent.insert(agent.id.as_str().to_owned(), Vec::new());
    }

    let mut collected: Vec<EventRecord> = Vec::new();
    for task in &tasks {
        let events = store.events_for_task(task.id).map_err(|e| e.to_string())?;
        for event in events {
            if event.agent_id.is_none() {
                continue;
            }
            if !AGENT_OUTPUT_KINDS.iter().any(|k| *k == event.kind) {
                continue;
            }
            collected.push(event);
        }
    }
    collected.sort_by_key(|event| event.id);

    for event in collected {
        let Some(agent_id) = event.agent_id.as_ref() else {
            continue;
        };
        let lines = by_agent.entry(agent_id.as_str().to_owned()).or_default();
        lines.push(EventRow::from(&event));
    }

    for lines in by_agent.values_mut() {
        if lines.len() > AGENT_OUTPUT_LIMIT {
            let skip = lines.len() - AGENT_OUTPUT_LIMIT;
            lines.drain(..skip);
        }
    }
    Ok(by_agent)
}

fn start_update_check(
    runtime: &tokio::runtime::Runtime,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
) {
    let event_tx = event_tx.clone();
    let waker = Arc::clone(waker);
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let repository = env!("CARGO_PKG_REPOSITORY").to_owned();
    runtime.spawn(async move {
        if let Some(update) = update::check_for_update(&current_version, &repository).await
            && event_tx
                .send(Event::UpdateAvailable {
                    version: update.version,
                    url: update.url,
                    msi_url: update.msi_url,
                    sha256_url: update.sha256_url,
                })
                .is_ok()
        {
            (waker.as_ref())();
        }
    });
}

/// True when any task is [`TaskState::Running`] or [`TaskState::Reviewing`] (blocks in-app update).
fn tasks_blocking_update(store: Option<&Store>) -> bool {
    let Some(store) = store else {
        return false;
    };
    match store.tasks() {
        Ok(tasks) => tasks
            .iter()
            .any(|t| matches!(t.state(), TaskState::Running | TaskState::Reviewing)),
        Err(_) => false,
    }
}

fn handle_install_update(
    runtime: &tokio::runtime::Runtime,
    event_tx: &Sender<Event>,
    waker: &Arc<dyn Fn() + Send + Sync>,
    update_inflight: Arc<AtomicBool>,
    update: update::AvailableUpdate,
) {
    let event_tx = event_tx.clone();
    let waker = Arc::clone(waker);
    let repository = env!("CARGO_PKG_REPOSITORY").to_owned();
    emit(
        &event_tx,
        &waker,
        Event::UpdateStatus("Downloading update…".into()),
    );
    runtime.spawn(async move {
        let clear_inflight = || {
            update_inflight.store(false, Ordering::SeqCst);
        };
        if !cfg!(windows) {
            match open_url::open_url(&update.url).await {
                Ok(()) => {}
                Err(e) => emit(&event_tx, &waker, Event::Error(e.to_string())),
            }
            clear_inflight();
            return;
        }
        let temp_root = std::env::temp_dir();
        match update::install_windows_update(&update, &repository, &temp_root).await {
            Ok(_launched) => {
                // Keep inflight true until the process exits for the installer.
                emit(&event_tx, &waker, Event::UpdateInstallStarted);
            }
            Err(e) => {
                clear_inflight();
                emit(
                    &event_tx,
                    &waker,
                    Event::Error(format!("update failed: {e}")),
                );
            }
        }
    });
}

fn emit(event_tx: &Sender<Event>, waker: &Arc<dyn Fn() + Send + Sync>, event: Event) {
    if event_tx.send(event).is_ok() {
        (waker.as_ref())();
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

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use swarm_core::TaskState;
    use swarm_providers::{AntigravityProvider, ClaudeProvider, CodexProvider, CursorProvider};
    use swarm_store::{DB_FILE, NewAgent, Store, TaskRun};
    use swarm_testkit::FakeProvider;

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

    /// Providers that must not be invoked (existing smoke tests).
    fn unused_providers() -> ProviderFactory {
        Arc::new(|kind, model| match kind {
            ProviderKind::Claude => Box::new(ClaudeProvider {
                model,
                ..ClaudeProvider::default()
            }),
            ProviderKind::Codex => Box::new(CodexProvider { model }),
            ProviderKind::Antigravity => Box::new(AntigravityProvider { model }),
            ProviderKind::Cursor => Box::new(CursorProvider { model }),
        })
    }

    fn fake_providers() -> ProviderFactory {
        let exe = swarm_testkit::fake_agent_exe()
            .expect("build fake-agent first (cargo build -p swarm-testkit --bins)")
            .to_string_lossy()
            .into_owned();
        Arc::new(move |kind, _model| {
            let mut fake = FakeProvider::new(exe.clone());
            fake.kind = kind;
            Box::new(fake)
        })
    }

    fn start(dir: PathBuf, providers: ProviderFactory) -> EngineHandle {
        EngineService::start(dir, Box::new(|| {}), providers).unwrap()
    }

    fn wait_for(handle: &EngineHandle, pred: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(10);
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
        let handle = EngineService::start(dir.clone(), waker, unused_providers()).unwrap();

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
        let handle = start(dir.clone(), unused_providers());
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
        let handle = start(dir.clone(), unused_providers());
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
        let handle = start(dir.clone(), unused_providers());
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

        let handle = start(path.clone(), unused_providers());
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
        let handle = EngineService::start(dir.clone(), waker, unused_providers()).unwrap();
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

    #[test]
    fn add_agent_creates_profile_and_first_claude_is_orchestrator() {
        let dir = temp_data_dir("add");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "claude-1".into(),
                provider: ProviderKind::Claude,
                display_name: "Main Claude".into(),
                concurrency_cap: 2,
                model: None,
                orchestrator: false,
            })
            .unwrap();

        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        ) else {
            panic!("expected Snapshot with agent");
        };
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].id, "claude-1");
        assert_eq!(snapshot.agents[0].display_name, "Main Claude");
        assert_eq!(snapshot.agents[0].concurrency_cap, 2);
        assert!(snapshot.agents[0].is_orchestrator);

        let profile = dir.join("profiles").join("claude-1");
        assert!(
            profile.join(".swarm-profile.json").is_file(),
            "profile marker missing at {profile:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_rejects_second_machine_wide_provider() {
        // AntigravityProvider reports MachineWide; add only reads login_isolation().
        let providers: ProviderFactory = Arc::new(|kind, model| match kind {
            ProviderKind::Antigravity => Box::new(AntigravityProvider { model }),
            _ => Box::new(ClaudeProvider {
                model,
                ..ClaudeProvider::default()
            }),
        });
        let dir = temp_data_dir("agy-once");
        let handle = start(dir.clone(), providers);
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "agy-1".into(),
                provider: ProviderKind::Antigravity,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.agents.len() == 1),
        );

        handle
            .send(Command::AddAgent {
                id: "agy-2".into(),
                provider: ProviderKind::Antigravity,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let Event::Error(msg) = wait_for(&handle, |e| matches!(e, Event::Error(_))) else {
            panic!("expected Error for second agy");
        };
        assert!(
            msg.contains("agy-1") || msg.contains("one login"),
            "unexpected error: {msg}"
        );
        assert!(!dir.join("profiles").join("agy-2").exists());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_agent_deletes_row_and_profile() {
        let dir = temp_data_dir("remove");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "codex-1".into(),
                provider: ProviderKind::Codex,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        assert!(dir.join("profiles").join("codex-1").is_dir());

        handle
            .send(Command::RemoveAgent {
                id: "codex-1".into(),
            })
            .unwrap();
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.agents.is_empty()),
        ) else {
            panic!("expected empty Snapshot");
        };
        assert!(snapshot.agents.is_empty());
        assert!(!dir.join("profiles").join("codex-1").exists());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_orchestrator_switches_the_star() {
        let dir = temp_data_dir("orch");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        for (id, provider, orch) in [
            ("claude-1", ProviderKind::Claude, false),
            ("codex-1", ProviderKind::Codex, false),
        ] {
            handle
                .send(Command::AddAgent {
                    id: id.into(),
                    provider,
                    display_name: String::new(),
                    concurrency_cap: 1,
                    model: None,
                    orchestrator: orch,
                })
                .unwrap();
        }
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.agents.len() == 2),
        ) else {
            panic!("expected two agents");
        };
        assert!(
            snapshot
                .agents
                .iter()
                .any(|a| a.id == "claude-1" && a.is_orchestrator)
        );

        handle
            .send(Command::SetOrchestrator {
                id: Some("codex-1".into()),
            })
            .unwrap();
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.agents.iter().any(|a| a.id == "codex-1" && a.is_orchestrator)),
        ) else {
            panic!("expected codex orchestrator");
        };
        assert!(
            snapshot
                .agents
                .iter()
                .any(|a| a.id == "codex-1" && a.is_orchestrator)
        );
        assert!(
            snapshot
                .agents
                .iter()
                .any(|a| a.id == "claude-1" && !a.is_orchestrator)
        );

        handle.send(Command::SetOrchestrator { id: None }).unwrap();
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.agents.iter().all(|a| !a.is_orchestrator)),
        ) else {
            panic!("expected no orchestrator");
        };
        assert!(snapshot.agents.iter().all(|a| !a.is_orchestrator));

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_login_emits_status_from_fake_agent() {
        let dir = temp_data_dir("login");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "fake-1".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        handle
            .send(Command::CheckLogin {
                id: "fake-1".into(),
            })
            .unwrap();
        let Event::LoginStatus { id, status } = wait_for(&handle, |e| {
            matches!(
                e,
                Event::LoginStatus { status, .. } if status != LOGIN_STATUS_CHECKING
            )
        }) else {
            panic!("expected LoginStatus while logged out");
        };
        assert_eq!(id, "fake-1");
        assert_eq!(status, "logged out");

        let profile = dir.join("profiles").join("fake-1");
        std::fs::write(profile.join("logged-in"), "yes").unwrap();

        handle
            .send(Command::CheckLogin {
                id: "fake-1".into(),
            })
            .unwrap();
        let Event::LoginStatus { id, status } = wait_for(&handle, |e| {
            matches!(
                e,
                Event::LoginStatus { status, .. } if status != LOGIN_STATUS_CHECKING
            )
        }) else {
            panic!("expected LoginStatus while logged in");
        };
        assert_eq!(id, "fake-1");
        assert_eq!(status, "logged in");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_login_does_not_block_submit() {
        let dir = temp_data_dir("login-noblock");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--sleep-ms", "2500"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "slow-1".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        let started = Instant::now();
        handle
            .send(Command::CheckLogin {
                id: "slow-1".into(),
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::LoginStatus { status, .. } if status == LOGIN_STATUS_CHECKING),
        );

        handle
            .send(Command::SubmitTask("while login checks".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued while login check runs");
        };
        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.tasks.iter().any(|t| t.id == task_id)),
        ) else {
            panic!("expected Snapshot with new task while login check runs");
        };
        assert!(
            snapshot.tasks.iter().any(|t| t.id == task_id),
            "snapshot missing queued task: {:?}",
            snapshot.tasks
        );
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "Submit/Refresh path waited on the slow login check: {:?}",
            started.elapsed()
        );

        let Event::LoginStatus { id, status } =
            wait_for_timeout(&handle, Duration::from_secs(10), |e| {
                matches!(
                    e,
                    Event::LoginStatus { status, .. } if status != LOGIN_STATUS_CHECKING
                )
            })
        else {
            panic!("expected final LoginStatus after slow check");
        };
        assert_eq!(id, "slow-1");
        assert_eq!(status, "logged out");
        assert!(
            started.elapsed() >= Duration::from_millis(2000),
            "login check finished too fast; sleep may not have applied: {:?}",
            started.elapsed()
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_login_ignores_duplicate_while_running() {
        let dir = temp_data_dir("login-dedupe");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--sleep-ms", "1500"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "dup-1".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        handle
            .send(Command::CheckLogin { id: "dup-1".into() })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::LoginStatus { status, .. } if status == LOGIN_STATUS_CHECKING),
        );

        handle
            .send(Command::CheckLogin { id: "dup-1".into() })
            .unwrap();
        let Event::Error(msg) = wait_for(&handle, |e| matches!(e, Event::Error(_))) else {
            panic!("expected Error for duplicate CheckLogin");
        };
        assert!(
            msg.contains("already running") && msg.contains("dup-1"),
            "{msg}"
        );

        let Event::LoginStatus { id, status } =
            wait_for_timeout(&handle, Duration::from_secs(10), |e| {
                matches!(
                    e,
                    Event::LoginStatus { status, .. } if status != LOGIN_STATUS_CHECKING
                )
            })
        else {
            panic!("expected final LoginStatus");
        };
        assert_eq!(id, "dup-1");
        assert_eq!(status, "logged out");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_during_check_login_returns_quickly() {
        let dir = temp_data_dir("login-shutdown");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--sleep-ms", "60000"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "hang-1".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        handle
            .send(Command::CheckLogin {
                id: "hang-1".into(),
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::LoginStatus { status, .. } if status == LOGIN_STATUS_CHECKING),
        );

        let started = Instant::now();
        handle.shutdown();
        assert!(
            started.elapsed() <= SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            "shutdown during login check took {:?}, limit {:?}",
            started.elapsed(),
            SHUTDOWN_TIMEOUT
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_rejects_invalid_agent_id() {
        let dir = temp_data_dir("bad-id");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "Bad Id!".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let Event::Error(msg) = wait_for(&handle, |e| matches!(e, Event::Error(_))) else {
            panic!("expected Error");
        };
        assert!(msg.contains("agent") || msg.contains("Invalid"), "{msg}");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_login_without_swarm_cli_emits_clear_message() {
        let dir = temp_data_dir("open-login-missing");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "cli-miss".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        handle
            .send(Command::OpenLogin {
                id: "cli-miss".into(),
            })
            .unwrap();
        let Event::LoginWindow { id, message } =
            wait_for(&handle, |e| matches!(e, Event::LoginWindow { .. }))
        else {
            panic!("expected LoginWindow");
        };
        assert_eq!(id, "cli-miss");
        assert_eq!(message, login_cli_missing_message("cli-miss"));

        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        let events = store.board_snapshot(SNAPSHOT_EVENT_LIMIT).unwrap().events;
        assert!(
            events.iter().any(|e| {
                e.kind == "login"
                    && e.message.contains("swarm-cli agent login cli-miss")
                    && e.agent_id.as_ref().map(AgentId::as_str) == Some("cli-miss")
            }),
            "{events:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_login_with_injected_cli_closes_then_checks_login() {
        let dir = temp_data_dir("open-login-fake");
        let fake = swarm_testkit::fake_agent_exe()
            .expect("build fake-agent first (cargo build -p swarm-testkit --bins)");
        let handle = EngineService::start_with(
            dir.clone(),
            Box::new(|| {}),
            fake_providers(),
            EngineOptions {
                login_cli: Some(fake),
                check_updates: false,
            },
        )
        .unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "cli-ok".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: false,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );

        handle
            .send(Command::OpenLogin {
                id: "cli-ok".into(),
            })
            .unwrap();
        let Event::LoginWindow { id, .. } = wait_for(
            &handle,
            |e| matches!(e, Event::LoginWindow { message, .. } if message == "opened"),
        ) else {
            panic!("expected opened LoginWindow");
        };
        assert_eq!(id, "cli-ok");

        let Event::LoginWindow {
            id,
            message: closed,
        } = wait_for(
            &handle,
            |e| matches!(e, Event::LoginWindow { message, .. } if message == "closed"),
        )
        else {
            panic!("expected closed LoginWindow");
        };
        assert_eq!(id, "cli-ok");
        assert_eq!(closed, "closed");

        let Event::LoginStatus { id, status } = wait_for(&handle, |e| {
            matches!(
                e,
                Event::LoginStatus { status, .. } if status != LOGIN_STATUS_CHECKING
            )
        }) else {
            panic!("expected LoginStatus after login window");
        };
        assert_eq!(id, "cli-ok");
        assert_eq!(status, "logged out");

        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        let events = store.board_snapshot(SNAPSHOT_EVENT_LIMIT).unwrap().events;
        assert!(
            events
                .iter()
                .any(|e| e.kind == "login" && e.message == "opened"),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == "login" && e.message == "closed"),
            "{events:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_providers_with_args(args: &'static [&'static str]) -> ProviderFactory {
        let exe = swarm_testkit::fake_agent_exe()
            .expect("build fake-agent first (cargo build -p swarm-testkit --bins)")
            .to_string_lossy()
            .into_owned();
        let extra: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        Arc::new(move |kind, _model| {
            let mut fake = FakeProvider::new(exe.clone()).with_args(extra.clone());
            fake.kind = kind;
            Box::new(fake)
        })
    }

    fn init_git_repo(dir: &Path) -> PathBuf {
        let repo = dir.join("game");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README"), "game\n").unwrap();
        run_git(&repo, &["add", "README"]);
        run_git(&repo, &["commit", "-m", "init"]);
        dunce::canonicalize(&repo).unwrap()
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn mark_logged_in(data_dir: &Path, id: &str) {
        let profile = data_dir.join("profiles").join(id);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("logged-in"), "yes").unwrap();
    }

    fn wait_for_timeout(
        handle: &EngineHandle,
        timeout: Duration,
        pred: impl Fn(&Event) -> bool,
    ) -> Event {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            while let Some(event) = handle.try_recv() {
                if pred(&event) {
                    return event;
                }
                // Keep a short trail for the timeout panic; Snapshots are huge so summarize.
                match &event {
                    Event::Snapshot(s) => seen.push(format!(
                        "Snapshot(agents={}, tasks={:?})",
                        s.agents.len(),
                        s.tasks
                            .iter()
                            .map(|t| format!("{}:{}", t.id, t.state))
                            .collect::<Vec<_>>()
                    )),
                    other => seen.push(format!("{other:?}")),
                }
                if seen.len() > 40 {
                    seen.remove(0);
                }
            }
            if Instant::now() >= deadline {
                panic!("timed out after {timeout:?} waiting for engine event; seen: {seen:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn start_runner_merges_quick_task_and_emits_runner_state() {
        let dir = temp_data_dir("start-run");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktrees = dir.join("wt");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--say", "hello-from-agent", "--write", "out.txt=ok"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "worker".into(),
                provider: ProviderKind::Claude,
                display_name: "Worker".into(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        mark_logged_in(&dir, "worker");

        handle
            .send(Command::SubmitTask("!quick write out.txt".into()))
            .unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)));
        let _ = drain(&handle);

        handle
            .send(Command::StartRunner {
                repo: repo.clone(),
                target: "main".into(),
                profile: None,
                worktree_root: Some(worktrees),
            })
            .unwrap();

        let mut saw_running = false;
        let mut saw_idle = false;
        let mut merged: Option<Snapshot> = None;
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline && !(saw_running && merged.is_some() && saw_idle) {
            while let Some(event) = handle.try_recv() {
                match event {
                    Event::RunnerState {
                        running: true,
                        message,
                    } => {
                        assert!(
                            message.contains("worker")
                                || message.contains("running")
                                || message.contains("starting"),
                            "{message}"
                        );
                        saw_running = true;
                        if message.contains("idle, waiting for tasks") {
                            saw_idle = true;
                        }
                    }
                    Event::RunnerState {
                        running: false,
                        message,
                    } => panic!("runner stopped early: {message}"),
                    Event::Snapshot(snapshot) => {
                        if snapshot.tasks.iter().any(|t| t.state == "merged") {
                            merged = Some(snapshot);
                        }
                    }
                    Event::Error(msg) => panic!("unexpected error during run: {msg}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_running, "expected RunnerState running=true");
        assert!(saw_idle, "expected idle keepalive status after merge");
        while let Some(event) = handle.try_recv() {
            if let Event::Snapshot(snapshot) = event
                && snapshot.tasks.iter().any(|t| t.state == "merged")
            {
                merged = Some(snapshot);
            }
        }

        let snapshot = if let Some(snapshot) = merged {
            snapshot
        } else {
            handle.send(Command::Refresh).unwrap();
            let Event::Snapshot(snapshot) =
                wait_for_timeout(&handle, Duration::from_secs(10), |e| {
                    matches!(
                        e,
                        Event::Snapshot(s) if s.tasks.iter().any(|t| t.state == "merged")
                    )
                })
            else {
                panic!("expected Snapshot with merged task");
            };
            snapshot
        };
        assert!(
            snapshot.tasks.iter().any(|t| t.state == "merged"),
            "{:?}",
            snapshot.tasks
        );
        let lines = snapshot
            .agent_output
            .get("worker")
            .cloned()
            .unwrap_or_default();
        assert!(
            lines
                .iter()
                .any(|e| e.kind == "text" && e.message.contains("hello-from-agent"))
                || lines.iter().any(|e| e.kind == "tool"),
            "expected agent output in snapshot, got {lines:?}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("out.txt"))
                .unwrap()
                .trim(),
            "ok"
        );

        handle.send(Command::StopRunner).unwrap();
        let _ = wait_for_timeout(&handle, Duration::from_secs(10), |e| {
            matches!(e, Event::RunnerState { running: false, .. })
        });

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_runner_cancels_a_long_run() {
        let dir = temp_data_dir("stop-run");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktrees = dir.join("wt");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--sleep-ms", "30000"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "sleeper".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        mark_logged_in(&dir, "sleeper");

        handle
            .send(Command::SubmitTask("!quick sleep a while".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };
        let _ = drain(&handle);

        handle
            .send(Command::StartRunner {
                repo,
                target: "main".into(),
                profile: None,
                worktree_root: Some(worktrees),
            })
            .unwrap();

        let mut saw_running_state = false;
        let mut task_left_queued = false;
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline && !(saw_running_state && task_left_queued) {
            while let Some(event) = handle.try_recv() {
                match event {
                    Event::RunnerState { running: true, .. } => saw_running_state = true,
                    Event::Snapshot(snapshot) => {
                        if snapshot.tasks.iter().any(|t| {
                            t.id == task_id
                                && matches!(
                                    t.state.as_str(),
                                    "running" | "failed" | "merged" | "reviewing" | "held"
                                )
                        }) {
                            task_left_queued = true;
                        }
                    }
                    Event::Error(msg) => panic!("unexpected error during run: {msg}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_running_state, "expected RunnerState running=true");
        assert!(task_left_queued, "expected task to leave queued");

        handle.send(Command::StopRunner).unwrap();

        let mut saw_stopped = false;
        let mut final_snapshot: Option<Snapshot> = None;
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline && !saw_stopped {
            while let Some(event) = handle.try_recv() {
                match event {
                    Event::RunnerState { running: false, .. } => saw_stopped = true,
                    Event::Snapshot(snapshot)
                        if snapshot
                            .tasks
                            .iter()
                            .any(|t| t.id == task_id && t.state != "running") =>
                    {
                        final_snapshot = Some(snapshot);
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_stopped, "expected RunnerState running=false after Stop");
        while let Some(event) = handle.try_recv() {
            if let Event::Snapshot(snapshot) = event
                && snapshot
                    .tasks
                    .iter()
                    .any(|t| t.id == task_id && t.state != "running")
            {
                final_snapshot = Some(snapshot);
            }
        }

        let snapshot = if let Some(snapshot) = final_snapshot {
            snapshot
        } else {
            handle.send(Command::Refresh).unwrap();
            let Event::Snapshot(snapshot) =
                wait_for_timeout(&handle, Duration::from_secs(10), |e| {
                    matches!(
                        e,
                        Event::Snapshot(s)
                            if s.tasks.iter().any(|t| t.id == task_id && t.state != "running")
                    )
                })
            else {
                panic!("expected task to leave running");
            };
            snapshot
        };
        let task = snapshot
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .expect("task present");
        assert_ne!(
            task.state, "running",
            "task left running after StopRunner: {task:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keepalive_picks_up_task_submitted_after_idle() {
        let dir = temp_data_dir("keepalive");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktrees = dir.join("wt");
        let handle = start(
            dir.clone(),
            fake_providers_with_args(&["--say", "keepalive-ok", "--write", "kept.txt=yes"]),
        );
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "keeper".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        mark_logged_in(&dir, "keeper");
        let _ = drain(&handle);

        handle
            .send(Command::StartRunner {
                repo: repo.clone(),
                target: "main".into(),
                profile: None,
                worktree_root: Some(worktrees),
            })
            .unwrap();

        let _ = wait_for_timeout(&handle, Duration::from_secs(30), |e| {
            matches!(
                e,
                Event::RunnerState {
                    running: true,
                    message,
                } if message.contains("idle, waiting for tasks")
            )
        });
        let _ = drain(&handle);

        handle
            .send(Command::SubmitTask("!quick write kept.txt".into()))
            .unwrap();
        let _ = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)));

        let deadline = Instant::now() + Duration::from_secs(90);
        let mut merged = false;
        while Instant::now() < deadline && !merged {
            while let Some(event) = handle.try_recv() {
                match event {
                    Event::Snapshot(snapshot)
                        if snapshot.tasks.iter().any(|t| t.state == "merged") =>
                    {
                        merged = true;
                    }
                    Event::RunnerState {
                        running: false,
                        message,
                    } => panic!("runner stopped before merge: {message}"),
                    Event::Error(msg) => panic!("unexpected error: {msg}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(merged, "expected late task to merge without a second Start");
        assert_eq!(
            std::fs::read_to_string(repo.join("kept.txt"))
                .unwrap()
                .trim(),
            "yes"
        );

        handle.send(Command::StopRunner).unwrap();
        let _ = wait_for_timeout(&handle, Duration::from_secs(10), |e| {
            matches!(e, Event::RunnerState { running: false, .. })
        });
        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_runner_while_idle_ends_within_three_seconds() {
        let dir = temp_data_dir("stop-idle");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktrees = dir.join("wt");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "idle-agent".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        mark_logged_in(&dir, "idle-agent");
        let _ = drain(&handle);

        handle
            .send(Command::StartRunner {
                repo,
                target: "main".into(),
                profile: None,
                worktree_root: Some(worktrees),
            })
            .unwrap();
        let _ = wait_for_timeout(&handle, Duration::from_secs(30), |e| {
            matches!(
                e,
                Event::RunnerState {
                    running: true,
                    message,
                } if message.contains("idle, waiting for tasks")
            )
        });
        let _ = drain(&handle);

        let stop_started = Instant::now();
        handle.send(Command::StopRunner).unwrap();
        let _ = wait_for_timeout(&handle, Duration::from_secs(3), |e| {
            matches!(e, Event::RunnerState { running: false, .. })
        });
        assert!(
            stop_started.elapsed() < Duration::from_secs(3),
            "StopRunner while idle took {:?}",
            stop_started.elapsed()
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_state_idle_message_is_not_repeated() {
        let dir = temp_data_dir("no-spam");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktrees = dir.join("wt");
        let handle = start(dir.clone(), fake_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::AddAgent {
                id: "quiet".into(),
                provider: ProviderKind::Claude,
                display_name: String::new(),
                concurrency_cap: 1,
                model: None,
                orchestrator: true,
            })
            .unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if !s.agents.is_empty()),
        );
        mark_logged_in(&dir, "quiet");
        let _ = drain(&handle);

        handle
            .send(Command::StartRunner {
                repo,
                target: "main".into(),
                profile: None,
                worktree_root: Some(worktrees),
            })
            .unwrap();

        let idle_msg = "running — idle, waiting for tasks";
        let _ = wait_for_timeout(&handle, Duration::from_secs(30), |e| {
            matches!(
                e,
                Event::RunnerState {
                    running: true,
                    message,
                } if message == idle_msg
            )
        });

        // Watch several idle poll intervals: the same idle text must not be re-emitted.
        let mut idle_events = 0usize;
        let deadline = Instant::now() + RUNNER_IDLE_POLL * 3 + Duration::from_millis(500);
        while Instant::now() < deadline {
            while let Some(event) = handle.try_recv() {
                match event {
                    Event::RunnerState {
                        running: true,
                        message,
                    } if message == idle_msg => {
                        idle_events += 1;
                    }
                    Event::RunnerState {
                        running: false,
                        message,
                    } => panic!("runner stopped: {message}"),
                    Event::Error(msg) => panic!("unexpected error: {msg}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            idle_events, 0,
            "idle RunnerState must not repeat when nothing changes"
        );

        handle.send(Command::StopRunner).unwrap();
        let _ = wait_for_timeout(&handle, Duration::from_secs(10), |e| {
            matches!(e, Event::RunnerState { running: false, .. })
        });
        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn add_branch_worktree(repo: &Path, worktree: &Path, branch: &str, file: &str, contents: &str) {
        run_git(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                worktree.to_str().expect("utf-8 worktree path"),
                "main",
            ],
        );
        std::fs::write(worktree.join(file), contents).unwrap();
        run_git(worktree, &["add", file]);
        run_git(worktree, &["commit", "-m", "task change"]);
    }

    #[test]
    fn load_diff_returns_text_for_task_with_worktree() {
        let dir = temp_data_dir("load-diff-ok");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktree = dir.join("wt-task");
        add_branch_worktree(
            &repo,
            &worktree,
            "swarm/t1",
            "changed.txt",
            "hello from task\n",
        );
        let worktree = dunce::canonicalize(&worktree).unwrap();

        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::SubmitTask("show me the diff".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };
        let _ = drain(&handle);

        let mut store = Store::open(&dir.join(DB_FILE)).unwrap();
        store.transition_task(task_id, TaskState::Running).unwrap();
        store
            .set_task_run(&TaskRun {
                task: task_id,
                agent: AgentId::new("worker").unwrap(),
                worktree: worktree.clone(),
                branch: "swarm/t1".into(),
                session_id: None,
            })
            .unwrap();
        drop(store);

        handle.send(Command::LoadDiff { task: task_id.0 }).unwrap();
        let Event::Diff { task, body } = wait_for(&handle, |e| matches!(e, Event::Diff { .. }))
        else {
            panic!("expected Diff");
        };
        assert_eq!(task, task_id);
        let DiffBody::Text(text) = body else {
            panic!("expected DiffBody::Text, got {body:?}");
        };
        assert!(
            text.contains("changed.txt") && text.contains("hello from task"),
            "diff missing expected content: {text}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_diff_unavailable_when_task_has_no_run() {
        let dir = temp_data_dir("load-diff-none");
        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::SubmitTask("queued only".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };

        handle.send(Command::LoadDiff { task: task_id.0 }).unwrap();
        let Event::Diff { task, body } = wait_for(&handle, |e| matches!(e, Event::Diff { .. }))
        else {
            panic!("expected Diff");
        };
        assert_eq!(task, task_id);
        let DiffBody::Unavailable(msg) = body else {
            panic!("expected DiffBody::Unavailable, got {body:?}");
        };
        assert!(
            msg.to_lowercase().contains("no run"),
            "unexpected unavailable message: {msg}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Held task with a real worktree, after SetRepo (cheap StartRunner stand-in).
    fn setup_held_task(tag: &str) -> (PathBuf, EngineHandle, TaskId, PathBuf) {
        let dir = temp_data_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);
        let worktree_root = dir.join("wt-root");
        std::fs::create_dir_all(&worktree_root).unwrap();
        let worktree_root = dunce::canonicalize(&worktree_root).unwrap();
        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::SetRepo {
                repo: repo.clone(),
                worktree_root: worktree_root.clone(),
            })
            .unwrap();

        handle
            .send(Command::SubmitTask("held for recovery".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };
        let _ = drain(&handle);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let trees = swarm_git::Worktrees::new(worktree_root.clone()).unwrap();
        let wt = runtime.block_on(trees.create(&repo, task_id)).unwrap();
        std::fs::write(wt.path.join("held.txt"), "held\n").unwrap();
        run_git(&wt.path, &["add", "held.txt"]);
        run_git(&wt.path, &["commit", "-m", "held change"]);

        let mut store = Store::open(&dir.join(DB_FILE)).unwrap();
        store.transition_task(task_id, TaskState::Running).unwrap();
        store
            .set_task_run(&TaskRun {
                task: task_id,
                agent: AgentId::new("worker").unwrap(),
                worktree: wt.path.clone(),
                branch: wt.branch.clone(),
                session_id: None,
            })
            .unwrap();
        store
            .transition_task(
                task_id,
                TaskState::Held {
                    reason: "too many files".into(),
                },
            )
            .unwrap();
        drop(store);

        (dir, handle, task_id, wt.path)
    }

    #[test]
    fn accept_task_moves_held_to_reviewing_and_emits_task_action() {
        let (dir, handle, task_id, _wt) = setup_held_task("accept-cmd");

        handle.send(Command::AcceptTask { task: task_id }).unwrap();
        let Event::TaskAction { task, message } =
            wait_for(&handle, |e| matches!(e, Event::TaskAction { .. }))
        else {
            panic!("expected TaskAction");
        };
        assert_eq!(task, task_id);
        assert!(
            message.contains("accepted") || message.contains(&task_id.to_string()),
            "{message}"
        );

        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.tasks.iter().any(|t| t.id == task_id && t.state == "reviewing")),
        ) else {
            panic!("expected reviewing snapshot");
        };
        let row = snapshot.tasks.iter().find(|t| t.id == task_id).unwrap();
        assert_eq!(row.state, "reviewing");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requeue_task_queues_again_and_removes_worktree() {
        let (dir, handle, task_id, wt_path) = setup_held_task("requeue-cmd");
        assert!(wt_path.is_dir());

        handle.send(Command::RequeueTask { task: task_id }).unwrap();
        let Event::TaskAction { task, message } =
            wait_for(&handle, |e| matches!(e, Event::TaskAction { .. }))
        else {
            panic!("expected TaskAction");
        };
        assert_eq!(task, task_id);
        assert!(
            message.contains("queued again"),
            "unexpected message: {message}"
        );

        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.tasks.iter().any(|t| t.id == task_id && t.state == "queued")),
        ) else {
            panic!("expected queued snapshot");
        };
        assert!(
            snapshot
                .tasks
                .iter()
                .any(|t| t.id == task_id && t.state == "queued")
        );
        assert!(!wt_path.exists(), "worktree should be gone");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_task_fails_the_held_task() {
        let (dir, handle, task_id, wt_path) = setup_held_task("discard-cmd");

        handle.send(Command::DiscardTask { task: task_id }).unwrap();
        let Event::TaskAction { task, message } =
            wait_for(&handle, |e| matches!(e, Event::TaskAction { .. }))
        else {
            panic!("expected TaskAction");
        };
        assert_eq!(task, task_id);
        assert!(message.contains("discarded"), "{message}");

        let Event::Snapshot(snapshot) = wait_for(
            &handle,
            |e| matches!(e, Event::Snapshot(s) if s.tasks.iter().any(|t| t.id == task_id && t.state == "failed")),
        ) else {
            panic!("expected failed snapshot");
        };
        let row = snapshot.tasks.iter().find(|t| t.id == task_id).unwrap();
        assert_eq!(row.state, "failed");
        assert!(!wt_path.exists());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requeue_before_repo_known_emits_error_task_action() {
        let dir = temp_data_dir("requeue-no-repo");
        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::SubmitTask("no repo yet".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };
        let _ = drain(&handle);

        // Put it in held without a worktree so the only failure is the missing repo.
        let mut store = Store::open(&dir.join(DB_FILE)).unwrap();
        store.transition_task(task_id, TaskState::Running).unwrap();
        store
            .transition_task(
                task_id,
                TaskState::Held {
                    reason: "stray files".into(),
                },
            )
            .unwrap();
        drop(store);

        handle.send(Command::RequeueTask { task: task_id }).unwrap();
        let Event::TaskAction { task, message } =
            wait_for(&handle, |e| matches!(e, Event::TaskAction { .. }))
        else {
            panic!("expected TaskAction");
        };
        assert_eq!(task, task_id);
        assert!(
            message.contains("start the runner once so Swarm knows the repo"),
            "{message}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_rojo() -> String {
        swarm_testkit::fake_agent_exe()
            .expect("build swarm-testkit's fake-agent")
            .into_os_string()
            .into_string()
            .unwrap()
    }

    /// Running task with a Rojo project that fake-agent will serve on `servePort`.
    /// Preview tests share the default port range; each engine has its own pool, so two tests
    /// probing at once could both pick the same free port. They take turns.
    static PREVIEW_PORTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn preview_turn() -> std::sync::MutexGuard<'static, ()> {
        PREVIEW_PORTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn setup_preview_task(tag: &str) -> (PathBuf, EngineHandle, TaskId, PathBuf) {
        let dir = temp_data_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let worktree = dir.join("wt-preview");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(crate::preview::DEFAULT_PROJECT_FILE),
            r#"{"name":"demo","tree":{"$className":"DataModel"},"fakeAgentSleepMs":60000}"#,
        )
        .unwrap();
        let worktree = dunce::canonicalize(&worktree).unwrap();

        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));
        handle
            .send(Command::SubmitTask("preview this".into()))
            .unwrap();
        let Event::TaskQueued(task_id) = wait_for(&handle, |e| matches!(e, Event::TaskQueued(_)))
        else {
            panic!("expected TaskQueued");
        };
        let _ = drain(&handle);

        let mut store = Store::open(&dir.join(DB_FILE)).unwrap();
        store
            .add_agent(NewAgent::new(
                AgentId::new("worker").unwrap(),
                ProviderKind::Codex,
            ))
            .unwrap();
        store.transition_task(task_id, TaskState::Running).unwrap();
        store
            .set_task_run(&TaskRun {
                task: task_id,
                agent: AgentId::new("worker").unwrap(),
                worktree: worktree.clone(),
                branch: "swarm/preview".into(),
                session_id: None,
            })
            .unwrap();
        drop(store);

        (dir, handle, task_id, worktree)
    }

    fn wait_until_port_accepts(port: u16) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for preview port {port}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn start_preview_emits_port_and_accepts_connections() {
        let _turn = preview_turn();
        let (dir, handle, task_id, _wt) = setup_preview_task("preview-start");

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Preview {
            task,
            port,
            message,
        } = wait_for(&handle, |e| {
            matches!(e, Event::Preview { port: Some(_), .. })
        })
        else {
            panic!("expected Preview with port");
        };
        assert_eq!(task, task_id);
        let port = port.expect("port");
        assert!(
            message.contains(&format!("serving on port {port}")),
            "{message}"
        );
        wait_until_port_accepts(port);

        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        let events = store.events_for_task(task_id).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == "preview" && e.message.contains("serving on port")),
            "{events:?}"
        );

        handle.send(Command::StopPreview { task: task_id }).unwrap();
        let Event::Preview { task, port, .. } = wait_for(
            &handle,
            |e| matches!(e, Event::Preview { port: None, message, .. } if message == "stopped"),
        ) else {
            panic!("expected stopped Preview");
        };
        assert_eq!(task, task_id);
        assert!(port.is_none());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_start_preview_is_refused() {
        let _turn = preview_turn();
        let (dir, handle, task_id, _wt) = setup_preview_task("preview-dup");

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Preview { port, .. } = wait_for(&handle, |e| {
            matches!(e, Event::Preview { port: Some(_), .. })
        }) else {
            panic!("expected Preview with port");
        };
        let port = port.expect("port");
        wait_until_port_accepts(port);

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Error(message) = wait_for(&handle, |e| matches!(e, Event::Error(_))) else {
            panic!("expected Error refusing second start");
        };
        assert!(
            message.contains("already running") && message.contains(&port.to_string()),
            "{message}"
        );

        handle.send(Command::StopPreview { task: task_id }).unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Preview { port: None, message, .. } if message == "stopped"),
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_preview_removes_stale_preview_file() {
        let _turn = preview_turn();
        let (dir, handle, task_id, worktree) = setup_preview_task("preview-stale");
        let leftover = worktree.join(crate::preview::PREVIEW_PROJECT_FILE);
        std::fs::write(&leftover, r#"{"name":"stale","servePort":1,"tree":{}}"#).unwrap();
        assert!(leftover.is_file());

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Preview { port, .. } = wait_for(&handle, |e| {
            matches!(e, Event::Preview { port: Some(_), .. })
        }) else {
            panic!("expected Preview with port");
        };
        let port = port.expect("port");
        wait_until_port_accepts(port);

        let store = Store::open(&dir.join(DB_FILE)).unwrap();
        let events = store.events_for_task(task_id).unwrap();
        assert!(
            events.iter().any(|e| {
                e.kind == "warning" && e.message == crate::preview::STALE_PREVIEW_REMOVED
            }),
            "{events:?}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&leftover).unwrap()).unwrap();
        assert_eq!(parsed["servePort"], serde_json::json!(port));

        handle.send(Command::StopPreview { task: task_id }).unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Preview { port: None, message, .. } if message == "stopped"),
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_preview_frees_the_port() {
        let _turn = preview_turn();
        let (dir, handle, task_id, _wt) = setup_preview_task("preview-free");

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Preview { port, .. } = wait_for(&handle, |e| {
            matches!(e, Event::Preview { port: Some(_), .. })
        }) else {
            panic!("expected Preview with port");
        };
        let port = port.expect("port");
        wait_until_port_accepts(port);

        handle.send(Command::StopPreview { task: task_id }).unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Preview { port: None, message, .. } if message == "stopped"),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "port {port} was not freed after stop"
            );
            thread::sleep(Duration::from_millis(20));
        }

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_runner_emits_preview_available_for_rojo_and_non_rojo_profiles() {
        let dir = temp_data_dir("preview-avail");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = init_git_repo(&dir);

        let with_rojo = dir.join("with-rojo.toml");
        std::fs::write(
            &with_rojo,
            r#"version = 1
name = "roblox"
[[checks]]
program = "rojo"
args = ["build", "default.project.json"]
"#,
        )
        .unwrap();
        let without_rojo = dir.join("without-rojo.toml");
        std::fs::write(
            &without_rojo,
            r#"version = 1
name = "plain"
[[checks]]
program = "selene"
args = ["src"]
"#,
        )
        .unwrap();

        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        // No agents → StartRunner fails after the profile load, but PreviewAvailable still fires.
        handle
            .send(Command::StartRunner {
                repo: repo.clone(),
                target: "main".into(),
                profile: Some(with_rojo),
                worktree_root: None,
            })
            .unwrap();
        let Event::PreviewAvailable { rojo } =
            wait_for(&handle, |e| matches!(e, Event::PreviewAvailable { .. }))
        else {
            panic!("expected PreviewAvailable for rojo profile");
        };
        assert!(rojo);

        handle
            .send(Command::StartRunner {
                repo,
                target: "main".into(),
                profile: Some(without_rojo),
                worktree_root: None,
            })
            .unwrap();
        let Event::PreviewAvailable { rojo } =
            wait_for(&handle, |e| matches!(e, Event::PreviewAvailable { .. }))
        else {
            panic!("expected PreviewAvailable for non-rojo profile");
        };
        assert!(!rojo);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_stops_preview_and_frees_port() {
        let _turn = preview_turn();
        let (dir, handle, task_id, wt_path) = setup_held_task("preview-discard");
        std::fs::write(
            wt_path.join(crate::preview::DEFAULT_PROJECT_FILE),
            r#"{"name":"demo","tree":{"$className":"DataModel"},"fakeAgentSleepMs":60000}"#,
        )
        .unwrap();

        handle
            .send(Command::StartPreview {
                task: task_id,
                rojo: fake_rojo(),
            })
            .unwrap();
        let Event::Preview { port, .. } = wait_for(&handle, |e| {
            matches!(e, Event::Preview { port: Some(_), .. })
        }) else {
            panic!("expected Preview with port");
        };
        let port = port.expect("port");
        wait_until_port_accepts(port);

        handle.send(Command::DiscardTask { task: task_id }).unwrap();
        let _ = wait_for(
            &handle,
            |e| matches!(e, Event::Preview { port: None, message, .. } if message == "stopped"),
        );
        let Event::TaskAction { message, .. } =
            wait_for(&handle, |e| matches!(e, Event::TaskAction { .. }))
        else {
            panic!("expected TaskAction");
        };
        assert!(message.contains("discarded"), "{message}");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "port {port} was not freed after discard"
            );
            thread::sleep(Duration::from_millis(20));
        }

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_doctor_emits_doctor_report() {
        let dir = temp_data_dir("doctor");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::RunDoctor {
                repo: Some(dir.clone()),
            })
            .unwrap();
        let Event::Doctor(report) = wait_for_timeout(&handle, Duration::from_secs(30), |e| {
            matches!(e, Event::Doctor(_))
        }) else {
            panic!("expected Doctor event");
        };
        assert!(!report.items.is_empty());
        assert_eq!(report.items[0].name, "git");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_repo_distinguishes_non_repo_and_rojo_git_repo() {
        let dir = temp_data_dir("inspect-repo");
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("not-a-repo");
        std::fs::create_dir_all(&plain).unwrap();

        let repo = init_git_repo(&dir);
        std::fs::write(
            repo.join(crate::preview::DEFAULT_PROJECT_FILE),
            r#"{"name":"demo","tree":{"$className":"DataModel"}}"#,
        )
        .unwrap();

        let handle = start(dir.clone(), unused_providers());
        let _ = wait_for(&handle, |e| matches!(e, Event::Snapshot(_)));

        handle
            .send(Command::InspectRepo {
                path: plain.clone(),
            })
            .unwrap();
        let Event::RepoInspected {
            path,
            is_git_repo,
            has_rojo_project,
            message,
        } = wait_for(&handle, |e| matches!(e, Event::RepoInspected { .. }))
        else {
            panic!("expected RepoInspected for non-repo");
        };
        assert_eq!(path, plain);
        assert!(!is_git_repo);
        assert!(!has_rojo_project);
        assert!(!message.is_empty());

        handle
            .send(Command::InspectRepo { path: repo.clone() })
            .unwrap();
        let Event::RepoInspected {
            path,
            is_git_repo,
            has_rojo_project,
            message,
        } = wait_for(&handle, |e| matches!(e, Event::RepoInspected { .. }))
        else {
            panic!("expected RepoInspected for git+rojo repo");
        };
        assert_eq!(path, repo);
        assert!(is_git_repo);
        assert!(has_rojo_project);
        assert!(message.contains("Git"), "{message}");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_setup_persists_wizard_json_across_restart() {
        let dir = temp_data_dir("wizard-setup");
        let handle = start(dir.clone(), unused_providers());
        let Event::Setup {
            repo,
            profile,
            first_run_done,
        } = wait_for(&handle, |e| matches!(e, Event::Setup { .. }))
        else {
            panic!("expected initial Setup event");
        };
        assert!(repo.is_none());
        assert!(profile.is_none());
        assert!(!first_run_done);

        let chosen_repo = PathBuf::from(r"C:\my-roblox-game");
        handle
            .send(Command::SaveSetup {
                repo: Some(chosen_repo.clone()),
                profile: Some("roblox".into()),
                first_run_done: true,
            })
            .unwrap();
        let Event::Setup {
            repo,
            profile,
            first_run_done,
        } = wait_for(&handle, |e| matches!(e, Event::Setup { .. }))
        else {
            panic!("expected saved Setup event");
        };
        assert_eq!(repo.as_ref(), Some(&chosen_repo));
        assert_eq!(profile.as_deref(), Some("roblox"));
        assert!(first_run_done);
        assert!(dir.join(crate::setup::WIZARD_FILE).is_file());

        handle.shutdown();

        // Start a fresh engine on the same data_dir and confirm setup persisted.
        let handle = start(dir.clone(), unused_providers());
        let Event::Setup {
            repo,
            profile,
            first_run_done,
        } = wait_for(&handle, |e| matches!(e, Event::Setup { .. }))
        else {
            panic!("expected persisted Setup event on restart");
        };
        assert_eq!(repo.as_ref(), Some(&chosen_repo));
        assert_eq!(profile.as_deref(), Some("roblox"));
        assert!(first_run_done);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_snapshot_includes_rate_limit_and_subtask_metadata() {
        let mut store = Store::open_in_memory().unwrap();
        let agent_id = AgentId::new("claude-1").unwrap();
        store
            .add_agent(NewAgent::new(agent_id.clone(), ProviderKind::Claude))
            .unwrap();
        let now = Timestamp::now();
        let future = Timestamp(now.0.saturating_add(600_000));
        store
            .record_rate_limit(
                &agent_id,
                Some(future),
                now,
                swarm_store::Backoff::default(),
            )
            .unwrap();

        let parent = store.add_task("build shop").unwrap().id;
        let plan = swarm_core::Plan {
            kind: swarm_core::PlanKind::Multi,
            subtasks: vec![
                swarm_core::Subtask {
                    id: "s1".into(),
                    title: "Shared types".into(),
                    prompt: "Add shared types".into(),
                    owns: vec!["src/shared/Types.luau".into()],
                    reads: vec![],
                    resources: vec![],
                    depends_on: vec![],
                    preferred_agent: None,
                    acceptance: vec!["types compile".into()],
                },
                swarm_core::Subtask {
                    id: "s2".into(),
                    title: "Shop server".into(),
                    prompt: "Implement server shop".into(),
                    owns: vec!["src/server/Shop/**".into()],
                    reads: vec!["src/shared/Types.luau".into()],
                    resources: vec!["studio".into()],
                    depends_on: vec!["s1".into()],
                    preferred_agent: None,
                    acceptance: vec!["validated".into()],
                },
            ],
        };
        let child_ids = store.add_subtasks(parent, &plan).unwrap();

        let snapshot = build_snapshot(&store).unwrap();
        let agent_row = snapshot.agents.iter().find(|a| a.id == "claude-1").unwrap();
        assert_eq!(agent_row.rate_limited_until_ms, Some(future.0));

        let s1 = snapshot
            .tasks
            .iter()
            .find(|t| t.id == child_ids[0])
            .unwrap();
        assert_eq!(s1.parent_id, Some(parent));
        assert_eq!(s1.subtask_title.as_deref(), Some("Shared types"));
        assert!(s1.depends_on.is_empty());
        assert_eq!(s1.owns, vec!["src/shared/Types.luau"]);
        assert!(s1.resources.is_empty());

        let s2 = snapshot
            .tasks
            .iter()
            .find(|t| t.id == child_ids[1])
            .unwrap();
        assert_eq!(s2.parent_id, Some(parent));
        assert_eq!(s2.subtask_title.as_deref(), Some("Shop server"));
        assert_eq!(s2.depends_on, vec![child_ids[0]]);
        assert_eq!(s2.owns, vec!["src/server/Shop/**"]);
        assert_eq!(s2.resources, vec!["studio"]);
    }
}
