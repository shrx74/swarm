//! Git worktrees, branches, diffs and merges via the git CLI.
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
//! It sits above `platform` because every git command goes through `platform::process`.
#![forbid(unsafe_code)]

mod worktree;

pub use worktree::{GitError, Worktree, Worktrees, default_root};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }
}
