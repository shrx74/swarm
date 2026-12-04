//! Provider adapters for agent CLIs (Claude, Codex, Gemini, Cursor).
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }
}
