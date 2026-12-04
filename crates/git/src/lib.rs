//! Git worktrees, branches, diffs and merges via the git CLI.
//!
//! Layer: L1. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 1);
    }
}
