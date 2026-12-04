//! Git worktrees, branches, diffs and merges via the git CLI.
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
//! It sits above `platform` because every git command goes through `platform::process`.
#![forbid(unsafe_code)]

mod commit;
mod diff;
mod merge;
mod merge_tree;
mod run;
mod worktree;

pub use commit::{CommitOutcome, commit_all};
pub use diff::{
    SWARM_SCRATCH_FILES, branch_changed_paths, branch_diff, changed_path_bufs, changed_paths,
    committed_changed_paths,
};
pub use merge::{
    FastForwardOutcome, RebaseOutcome, common_git_dir, delete_merged_branch, discard_task_branch,
    fast_forward, rebase_onto, rev_parse,
};
pub use merge_tree::{MergePreview, local_branch_tips, preview_merge};
pub use worktree::{DetachedWorktree, GitError, Worktree, Worktrees, default_root};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }
}
