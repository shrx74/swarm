//! Swarm-authored commits in a task worktree. Agents never run this.

use std::path::Path;

use crate::GitError;
use crate::diff::changed_paths;
use crate::run::git;

/// Result of a Swarm commit attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Nothing was staged; the worktree matched HEAD.
    Empty,
    /// A commit was created.
    Committed {
        /// Short or full object name from `git rev-parse HEAD`.
        sha: String,
    },
}

/// Stage every change in `worktree` and create one commit with `message`.
///
/// Returns [`CommitOutcome::Empty`] when there is nothing to commit. Uses the repo's existing
/// `user.name` / `user.email` (inherited by the worktree). Does not sign commits.
pub async fn commit_all(worktree: &Path, message: &str) -> Result<CommitOutcome, GitError> {
    if !worktree.is_absolute() {
        return Err(GitError::NotAbsolute(worktree.to_path_buf()));
    }
    let message = message.trim();
    if message.is_empty() {
        return Err(GitError::EmptyCommitMessage);
    }
    if changed_paths(worktree).await?.is_empty() {
        return Ok(CommitOutcome::Empty);
    }
    let mut add: Vec<std::ffi::OsString> = vec!["add".into(), "-A".into()];
    add.extend(crate::diff::pathspec_without_scratch());
    git(worktree, &add).await?;
    // Re-check: add can no-op on ignored-only noise.
    let staged = git(
        worktree,
        &[
            "diff".into(),
            "--cached".into(),
            "--name-only".into(),
            "--".into(),
        ],
    )
    .await?;
    if staged.trim().is_empty() {
        return Ok(CommitOutcome::Empty);
    }
    git(
        worktree,
        &[
            "commit".into(),
            "--no-gpg-sign".into(),
            "-m".into(),
            message.into(),
        ],
    )
    .await?;
    let sha = git(worktree, &["rev-parse".into(), "HEAD".into()])
        .await?
        .trim()
        .to_owned();
    Ok(CommitOutcome::Committed { sha })
}
