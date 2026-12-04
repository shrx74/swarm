//! Cancelling in-flight runs, and the output kept when a run does not succeed.
//!
//! Killing never happens here: cancelling a run's [`CancellationToken`] makes
//! `platform::process` kill the agent's whole process tree (job object / process group).
//!
//! Two ways in:
//! - **In process** (the app): [`CancelRegistry`] maps a running task to its token.
//!   [`CancelRegistry::cancel`] fires it.
//! - **From another process** (`swarm-cli task cancel`): the request is a flag in the store.
//!   The process running the task polls it through [`watch`] and fires the token.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use swarm_core::TaskId;
use swarm_providers::AgentEvent;
use tokio_util::sync::CancellationToken;

/// How often a running task checks the store for a cancel request.
pub const CANCEL_POLL: Duration = Duration::from_millis(250);

/// Lines of agent output kept on a task whose run did not succeed.
pub const FAILURE_TAIL_LINES: usize = 40;

/// Tokens of the runs this process owns, by task.
#[derive(Debug, Clone, Default)]
pub struct CancelRegistry {
    runs: Arc<Mutex<HashMap<TaskId, (u64, CancellationToken)>>>,
    next: Arc<AtomicU64>,
}

impl CancelRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a run of `task`. Its token is a child of `parent`, so cancelling the parent
    /// (app exit) still stops it. The entry goes away when the handle is dropped. A second
    /// registration of the same task replaces the first.
    pub fn register(&self, task: TaskId, parent: &CancellationToken) -> RunHandle {
        let token = parent.child_token();
        let generation = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(task, (generation, token.clone()));
        RunHandle {
            task,
            generation,
            token,
            registry: self.clone(),
        }
    }

    /// Cancel the run of `task`. `false` when this process is not running it.
    pub fn cancel(&self, task: TaskId) -> bool {
        match self.lock().get(&task) {
            Some((_, token)) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Whether this process is running `task`.
    pub fn is_running(&self, task: TaskId) -> bool {
        self.lock().contains_key(&task)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TaskId, (u64, CancellationToken)>> {
        // A poisoned map is still a valid map: every operation on it is a single call.
        self.runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One registered run. Pass [`RunHandle::token`] to dispatch; drop the handle when it ends.
#[derive(Debug)]
pub struct RunHandle {
    task: TaskId,
    generation: u64,
    token: CancellationToken,
    registry: CancelRegistry,
}

impl RunHandle {
    /// The run's token.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        let mut runs = self.registry.lock();
        // Only remove our own entry, not a later registration of the same task.
        if runs
            .get(&self.task)
            .is_some_and(|(g, _)| *g == self.generation)
        {
            runs.remove(&self.task);
        }
    }
}

/// Drive `run` to completion. Every `every`, ask `requested` whether someone wants the run
/// stopped; on the first yes, cancel `token` (which kills the process tree) and keep waiting
/// for `run` to report how it ended.
pub async fn watch<T>(
    run: impl Future<Output = T>,
    token: &CancellationToken,
    every: Duration,
    mut requested: impl FnMut() -> bool,
) -> T {
    let run = std::pin::pin!(run);
    let mut run = run;
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            out = &mut run => return out,
            _ = tick.tick(), if !token.is_cancelled() => {
                if requested() {
                    token.cancel();
                }
            }
        }
    }
}

/// The tail of what the agent said, for a run that did not succeed: its text, errors and
/// stderr (last [`FAILURE_TAIL_LINES`] lines), then `final_text` if there is one. The store
/// caps the length again.
pub fn failure_output(events: &[AgentEvent], final_text: Option<&str>) -> String {
    let lines: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text { text } => Some(text.clone()),
            AgentEvent::Error { message } => Some(format!("error: {message}")),
            AgentEvent::Stderr { text } => Some(format!("stderr: {text}")),
            AgentEvent::Warning { message } => Some(format!("warning: {message}")),
            _ => None,
        })
        .collect();
    let skip = lines.len().saturating_sub(FAILURE_TAIL_LINES);
    let mut kept: Vec<String> = lines.into_iter().skip(skip).collect();
    if let Some(text) = final_text.filter(|t| !t.is_empty())
        && kept.last().map(String::as_str) != Some(text)
    {
        kept.push(text.to_owned());
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    #[test]
    fn registry_cancels_only_its_task_and_forgets_on_drop() {
        let registry = CancelRegistry::new();
        let app = CancellationToken::new();
        let one = registry.register(TaskId(1), &app);
        let two = registry.register(TaskId(2), &app);
        assert!(registry.cancel(TaskId(1)));
        assert!(one.token().is_cancelled());
        assert!(!two.token().is_cancelled());
        assert!(!app.is_cancelled());
        let again = registry.register(TaskId(2), &app);
        drop(two); // an older handle must not remove the newer registration
        assert!(registry.is_running(TaskId(2)));
        drop(again);
        drop(one);
        assert!(!registry.is_running(TaskId(1)));
        assert!(!registry.cancel(TaskId(1)));
        assert!(!registry.is_running(TaskId(2)));
    }

    #[test]
    fn app_exit_cancels_every_run() {
        let registry = CancelRegistry::new();
        let app = CancellationToken::new();
        let run = registry.register(TaskId(1), &app);
        app.cancel();
        assert!(run.token().is_cancelled());
    }

    #[tokio::test]
    async fn watch_cancels_when_asked_and_waits_for_the_run() {
        let token = CancellationToken::new();
        let inner = token.clone();
        let run = async move {
            inner.cancelled().await;
            "stopped"
        };
        let mut polls = 0;
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            watch(run, &token, Duration::from_millis(5), || {
                polls += 1;
                polls >= 3
            }),
        )
        .await
        .unwrap();
        assert_eq!(out, "stopped");
        assert!(token.is_cancelled());
        assert_eq!(polls, 3);
    }

    #[tokio::test]
    async fn watch_returns_a_finished_run_untouched() {
        let token = CancellationToken::new();
        let out = watch(async { 7 }, &token, Duration::from_millis(5), || false).await;
        assert_eq!(out, 7);
        assert!(!token.is_cancelled());
    }

    #[test]
    fn failure_output_keeps_the_tail_and_the_final_text() {
        let mut events: Vec<AgentEvent> = (0..100)
            .map(|i| AgentEvent::Text {
                text: format!("line {i}"),
            })
            .collect();
        events.push(AgentEvent::Stderr {
            text: "boom".into(),
        });
        let out = failure_output(&events, Some("gave up"));
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), FAILURE_TAIL_LINES + 1);
        assert_eq!(lines[0], "line 61");
        assert_eq!(lines[FAILURE_TAIL_LINES - 1], "stderr: boom");
        assert_eq!(lines[FAILURE_TAIL_LINES], "gave up");
        assert_eq!(failure_output(&[], None), "");
    }
}
