//! Scheduler, triage, planner, dispatcher, reviewer, merge queue, event bus.
//!
//! Layer: L3. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

pub mod dispatch;

pub use dispatch::{Dispatched, EngineError, IdleAgent, dispatch_one};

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
