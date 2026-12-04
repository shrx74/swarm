//! Scheduler, triage, planner, dispatcher, reviewer, merge queue, event bus.
//!
//! Layer: L3. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

pub mod cancel;
pub mod checks;
pub mod dispatch;
pub mod merge;
pub mod ownership;
pub mod schedule;
pub mod service;

pub use cancel::{CancelRegistry, RunHandle};
pub use checks::{
    CheckCommand, CheckError, CheckReport, CheckResult, GateStatus, ProjectProfile, run_checks,
};
pub use dispatch::{Dispatched, EngineError, IdleAgent, dispatch_one};
pub use merge::{DEFAULT_MAX_REBASES, MergeError, MergeQueue, MergeResult};
pub use ownership::{OwnershipError, StrayPath, StrayReason, hold_reason, stray_paths};
pub use schedule::{AgentSlot, Assignment, Pick, ReadyTask, SkipReason, Skipped, pick};
pub use service::{
    AgentRow, Command, EngineHandle, EngineService, Event, SHUTDOWN_TIMEOUT, ServiceError, TaskRow,
};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 3;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 3);
    }
}

#[cfg(test)]
mod layering {
    #[test]
    fn dependencies_are_lower_layers() {
        for dep in [
            swarm_core::LAYER,
            swarm_platform::LAYER,
            swarm_git::LAYER,
            swarm_providers::LAYER,
            swarm_locks::LAYER,
            swarm_store::LAYER,
        ] {
            assert!(dep < super::LAYER);
        }
    }
}
