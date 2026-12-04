//! Tasks and their state machine.
//!
//! A task is one thing the user typed. It moves
//! `Queued → Running → Reviewing → Merged`. It can also be `Held` (a person has to decide) or
//! `Failed`. `Merged` and `Failed` are finished. Every change goes through [`Task::transition`],
//! which refuses moves the state machine does not allow.

use serde::{Deserialize, Serialize};

use crate::{CoreError, TaskId};

/// What a task is doing right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TaskState {
    /// Accepted, waiting for an agent.
    Queued,
    /// An agent is working on it.
    Running,
    /// The worker finished; checks (and, for a planned task, review) are running.
    Reviewing,
    /// The work has been merged.
    Merged,
    /// Gave up. `reason` is shown to the user (cancel, timeout, checks, retries used up).
    Failed {
        /// Why it failed. Never empty.
        reason: String,
    },
    /// Stopped for a person: stray files, too many files, or a lock. `reason` says which.
    Held {
        /// Why it is held. Never empty.
        reason: String,
    },
}

impl TaskState {
    /// Short name of the state, without its reason. Used in the database, logs and errors.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Reviewing => "reviewing",
            Self::Merged => "merged",
            Self::Failed { .. } => "failed",
            Self::Held { .. } => "held",
        }
    }

    /// The reason, for [`Failed`](Self::Failed) and [`Held`](Self::Held).
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Failed { reason } | Self::Held { reason } => Some(reason),
            _ => None,
        }
    }

    /// Whether the task will not move again (`Merged`, or `Failed` apart from a clearer reason).
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Merged | Self::Failed { .. })
    }

    /// Whether the state machine allows moving from `self` to `to`.
    ///
    /// A blank reason is not a real `Failed` or `Held` state, so it is never a legal target.
    pub fn can_transition_to(&self, to: &TaskState) -> bool {
        if let Self::Failed { reason } | Self::Held { reason } = to
            && bad_reason(reason)
        {
            return false;
        }
        match (self, to) {
            // A merged task stays merged. A failed one only changes to record a clearer reason.
            (Self::Merged, _) => false,
            (Self::Failed { .. }, Self::Failed { .. }) => true,
            (Self::Failed { .. }, _) => false,
            // Cancel, timeout, failed checks, or retries used up.
            (_, Self::Failed { .. }) => true,
            // Dispatch.
            (Self::Queued, Self::Running) => true,
            // Back to the inbox: a rate-limit requeue, or a held task the person puts off.
            (Self::Running | Self::Held { .. }, Self::Queued) => true,
            // The worker finished; checks and review run before merge.
            (Self::Running, Self::Reviewing) | (Self::Reviewing, Self::Merged) => true,
            // Retry the same work, or send a held task back to the worker.
            (Self::Reviewing | Self::Held { .. }, Self::Running) => true,
            // Ownership or safety hold, including a clearer reason for one already held.
            (Self::Running | Self::Reviewing | Self::Held { .. }, Self::Held { .. }) => true,
            // A person accepts a held result and it continues toward merge.
            (Self::Held { .. }, Self::Reviewing) => true,
            _ => false,
        }
    }
}

/// A failure or hold reason that must not be stored: blank, or containing a NUL.
fn bad_reason(reason: &str) -> bool {
    reason.trim().is_empty() || reason.contains('\0')
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One user task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// Assigned by the store.
    pub id: TaskId,
    /// What the user asked for, unchanged after submit.
    pub prompt: String,
    state: TaskState,
}

impl Task {
    /// A new task. It starts [`TaskState::Queued`].
    pub fn queued(id: TaskId, prompt: impl Into<String>) -> Self {
        Self {
            id,
            prompt: prompt.into(),
            state: TaskState::Queued,
        }
    }

    /// A task loaded from storage. The store is responsible for having validated `state`.
    pub fn from_stored(id: TaskId, prompt: impl Into<String>, state: TaskState) -> Self {
        Self {
            id,
            prompt: prompt.into(),
            state,
        }
    }

    /// Current state.
    pub fn state(&self) -> &TaskState {
        &self.state
    }

    /// Move to `to` if allowed; on refusal the state is unchanged. Returns the previous state.
    pub fn transition(&mut self, to: TaskState) -> Result<TaskState, CoreError> {
        if let TaskState::Failed { reason } | TaskState::Held { reason } = &to
            && bad_reason(reason)
        {
            return Err(CoreError::InvalidTask(
                "a failed or held task needs a non-empty reason with no NUL byte",
            ));
        }
        if !self.state.can_transition_to(&to) {
            return Err(CoreError::InvalidTaskTransition {
                from: self.state.clone(),
                to,
            });
        }
        Ok(std::mem::replace(&mut self.state, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Task {
        Task::queued(TaskId(1), "fix the button")
    }
    fn failed(reason: &str) -> TaskState {
        TaskState::Failed {
            reason: reason.into(),
        }
    }
    fn held(reason: &str) -> TaskState {
        TaskState::Held {
            reason: reason.into(),
        }
    }

    #[test]
    fn new_task_is_queued() {
        let t = task();
        assert_eq!(t.state(), &TaskState::Queued);
        assert!(!t.state().is_finished());
        assert_eq!(t.prompt, "fix the button");
    }

    #[test]
    fn happy_path_ends_merged() {
        let mut t = task();
        t.transition(TaskState::Running).unwrap();
        t.transition(TaskState::Reviewing).unwrap();
        assert_eq!(
            t.transition(TaskState::Merged).unwrap(),
            TaskState::Reviewing
        );
        assert!(t.state().is_finished());
        assert!(t.transition(TaskState::Running).is_err());
        assert_eq!(t.state(), &TaskState::Merged);
    }

    #[test]
    fn hold_can_be_sent_back_or_accepted() {
        let mut t = task();
        t.transition(TaskState::Running).unwrap();
        t.transition(held("edited src/other/mod.luau")).unwrap();
        assert_eq!(t.state().reason(), Some("edited src/other/mod.luau"));
        t.transition(TaskState::Running).unwrap();
        t.transition(TaskState::Reviewing).unwrap();
        t.transition(held("touches 12 files")).unwrap();
        t.transition(TaskState::Reviewing).unwrap();
        t.transition(TaskState::Merged).unwrap();
    }

    #[test]
    fn failure_reason_can_be_replaced_and_nothing_else() {
        let mut t = task();
        t.transition(failed("timed out")).unwrap();
        assert!(t.state().is_finished());
        t.transition(failed("timed out after 30m")).unwrap();
        assert_eq!(t.state().reason(), Some("timed out after 30m"));
        let err = t.transition(TaskState::Queued).unwrap_err();
        assert_eq!(err.to_string(), "task cannot go from failed to queued");
        assert_eq!(t.state(), &failed("timed out after 30m"));
    }

    #[test]
    fn a_blank_reason_is_refused() {
        let mut t = task();
        for bad in [failed("  "), held("\n"), failed("ok\0")] {
            let err = t.transition(bad).unwrap_err();
            assert!(err.to_string().contains("reason"), "{err}");
            assert_eq!(t.state(), &TaskState::Queued);
        }
    }

    #[test]
    fn full_transition_table() {
        use TaskState::*;
        let states = [Queued, Running, Reviewing, Merged, failed("x"), held("y")];
        // Rows: from. Columns: to (same order as `states`).
        let allowed = [
            [false, true, false, false, true, false],   // Queued
            [true, false, true, false, true, true],     // Running
            [false, true, false, true, true, true],     // Reviewing
            [false, false, false, false, false, false], // Merged
            [false, false, false, false, true, false],  // Failed
            [true, true, true, false, true, true],      // Held
        ];
        for (from, row) in states.iter().zip(allowed) {
            for (to, expect) in states.iter().zip(row) {
                assert_eq!(from.can_transition_to(to), expect, "{from} -> {to}");
            }
        }
    }

    #[test]
    fn state_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&TaskState::Queued).unwrap(),
            r#"{"state":"queued"}"#
        );
        assert_eq!(
            serde_json::to_string(&held("stray file")).unwrap(),
            r#"{"state":"held","reason":"stray file"}"#
        );
        assert_eq!(
            serde_json::from_str::<TaskState>(r#"{"state":"running"}"#).unwrap(),
            TaskState::Running
        );
    }

    #[test]
    fn task_json_round_trip() {
        let mut t = task();
        t.transition(TaskState::Running).unwrap();
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(serde_json::from_str::<Task>(&json).unwrap(), t);
    }
}
