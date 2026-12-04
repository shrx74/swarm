//! Roblox Studio MCP client over stdio (JSON-RPC 2.0, newline-delimited JSON).
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

mod client;
mod error;
mod types;

pub use client::{MAX_LINE_BYTES, PROTOCOL_VERSION, StudioClient};
pub use error::StudioError;
pub use types::{StudioInstance, StudioLaunch, ToolInfo, ToolResult};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }
}
