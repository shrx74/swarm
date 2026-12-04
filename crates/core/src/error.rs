//! Error type shared by the domain layer.

use crate::agent::AgentState;
use crate::task::TaskState;

/// Errors from validating or changing domain values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// An id string does not satisfy the rules for its kind.
    #[error("invalid {kind} id {value:?}: {reason}")]
    InvalidId {
        /// Which kind of id ("agent", "task", "subtask").
        kind: &'static str,
        /// The rejected input (ids are not secrets).
        value: String,
        /// Human-readable rule that was broken.
        reason: &'static str,
    },
    /// The provider name is not one Swarm knows.
    #[error("unknown provider {0:?} (expected claude, codex, antigravity or cursor)")]
    UnknownProvider(String),
    /// A state change that the agent state machine does not allow.
    #[error("agent cannot go from {from} to {to}")]
    InvalidTransition {
        /// State before the attempted change.
        from: AgentState,
        /// Requested state.
        to: AgentState,
    },
    /// A state change that the task state machine does not allow.
    #[error("task cannot go from {from} to {to}")]
    InvalidTaskTransition {
        /// State before the attempted change.
        from: TaskState,
        /// Requested state.
        to: TaskState,
    },
    /// A task value that does not satisfy the rules (for example a blank failure reason).
    #[error("invalid task: {0}")]
    InvalidTask(&'static str),
}
