//! Ids, domain types and error types for Project Swarm.
//!
//! Layer: L0. Depends on no other workspace crate (see `CLAUDE.md`).
#![forbid(unsafe_code)]

pub mod agent;
pub mod effort;
pub mod error;
pub mod ids;
pub mod plan;
pub mod provider;
pub mod task;
pub mod time;

pub use agent::{Agent, AgentState};
pub use effort::{EffortTier, ParseEffortTierError};
pub use error::CoreError;
pub use ids::{AgentId, SessionId, SubtaskId, TaskId};
pub use plan::{
    MAX_SUBTASKS, Plan, PlanError, PlanKind, PlanProblem, Subtask, parse_plan, plan_json_schema,
};
pub use provider::ProviderKind;
pub use task::{Task, TaskState};
pub use time::Timestamp;

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 0;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 0);
    }
}
