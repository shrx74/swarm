//! Provider adapters for agent CLIs (Claude, Codex, Antigravity, Cursor).
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
//!
//! - [`Provider`]: what Swarm needs to know about one CLI (no I/O).
//! - [`driver`]: runs a provider through `platform::process` and guarantees one final event.
//! - [`AgentEvent`] / [`Usage`]: provider output, normalised.
#![forbid(unsafe_code)]

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod driver;
pub mod event;
pub mod provider;
pub mod tiers;

pub use antigravity::AntigravityProvider;
pub use claude::ClaudeProvider;
pub use codex::CodexProvider;
pub use cursor::CursorProvider;
pub use driver::{AgentContext, ProviderError, RunSummary};
pub use event::{AgentEvent, QuotaBucket, QuotaSnapshot, RunStatus, Usage};
pub use provider::{
    EventParser, Invocation, LoginIsolation, LoginStatus, Provider, RunFile, RunRequest,
};
pub use tiers::{tier_args, tier_args_for};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }
}
