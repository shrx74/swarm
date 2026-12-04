//! Rebase a task branch onto the target branch and fast-forward the target to it.
//!
//! The merge queue (in `engine`) calls these one at a time. Rebasing happens in the task's own
//! worktree, so the main checkout never sees a half-done rebase. The main checkout only ever
//! moves by fast-forward, and only when it is on the target branch with no tracked changes.

use std::path::Path;

use crate::GitError;
use crate::run::git;

/// What a rebase did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseOutcome {
    /// The branch now sits on top of the target. `head` is its new tip.
    Rebased {
        /// The branch tip after the rebase.
        head: String,
    },
    /// The branch conflicts with the target. The rebase was aborted and the branch is unchanged.
    Conflict {
        /// Files git could not merge (may be empty if git did not say which).
        paths: Vec<String>,
    },
}

/// Why the target branch could not be fast-forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastForwardOutcome {
    /// The target now points at the branch tip.
    Merged {
        /// The new target tip.
        head: String,
    },
    /// The target is not an ancestor of the branch any more (it moved). Rebase again.
    NotFastForward,
}

/// Full object name of `rev` in `repo`.
pub async fn rev_parse(repo: &Path, rev: &str) -> Result<String, GitError> {
    let out = git(
        repo,
        &[
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            format!("{rev}^{{commit}}").into(),
        ],
    )
    .await?;
    Ok(out.trim().to_owned())
}

/// The shared `.git` folder of the repository `path` belongs to (a worktree's main
/// repository, or the repository itself), canonicalised.
pub async fn common_git_dir(path: &Path) -> Result<std::path::PathBuf, GitError> {
    let out = git(
        path,
        &[
            "rev-parse".into(),
            "--path-format=absolute".into(),
            "--git-common-dir".into(),
        ],
    )
    .await?;
    let dir = std::path::PathBuf::from(out.trim());
    dunce::canonicalize(&dir).map_err(|source| GitError::Io { path: dir, source })
}

/// Rebase the branch checked out in `worktree` onto `onto`.
///
/// A conflict aborts the rebase so the worktree is left as it was; the conflicting paths are
/// returned. Commits are never signed and the committer identity comes from the repo config.
pub async fn rebase_onto(worktree: &Path, onto: &str) -> Result<RebaseOutcome, GitError> {
    if !worktree.is_absolute() {
        return Err(GitError::NotAbsolute(worktree.to_path_buf()));
    }
    let result = git(
        worktree,
        &[
            "-c".into(),
            "commit.gpgsign=false".into(),
            "-c".into(),
            "core.longpaths=true".into(),
            "rebase".into(),
            "--no-autostash".into(),
            "--end-of-options".into(),
            onto.into(),
        ],
    )
    .await;
    match result {
        Ok(_) => Ok(RebaseOutcome::Rebased {
            head: rev_parse(worktree, "HEAD").await?,
        }),
        Err(err @ GitError::Command { .. }) => {
            if !rebase_in_progress(worktree).await? {
                // Failed before starting (bad ref, dirty tree): not a conflict.
                return Err(err);
            }
            let paths = unmerged_paths(worktree).await.unwrap_or_default();
            git(worktree, &["rebase".into(), "--abort".into()]).await?;
            Ok(RebaseOutcome::Conflict { paths })
        }
        Err(err) => Err(err),
    }
}

/// Fast-forward `target` in the main checkout `repo` to `branch`.
///
/// `repo` must have `target` checked out and no tracked changes (it may be serving files to
/// Studio). Returns [`FastForwardOutcome::NotFastForward`] when `target` moved since the rebase.
pub async fn fast_forward(
    repo: &Path,
    target: &str,
    branch: &str,
) -> Result<FastForwardOutcome, GitError> {
    if !repo.is_absolute() {
        return Err(GitError::NotAbsolute(repo.to_path_buf()));
    }
    let current = git(
        repo,
        &[
            "symbolic-ref".into(),
            "--quiet".into(),
            "--short".into(),
            "HEAD".into(),
        ],
    )
    .await
    .map(|s| s.trim().to_owned())
    .unwrap_or_default();
    if current != target {
        return Err(GitError::WrongBranch {
            expected: target.to_owned(),
            found: current,
        });
    }
    let dirty = git(
        repo,
        &[
            "status".into(),
            "--porcelain".into(),
            "--untracked-files=no".into(),
        ],
    )
    .await?;
    if !dirty.trim().is_empty() {
        return Err(GitError::DirtyCheckout {
            repo: repo.to_path_buf(),
            paths: dirty.lines().map(|l| l.trim().to_owned()).collect(),
        });
    }
    let is_ancestor = git(
        repo,
        &[
            "merge-base".into(),
            "--is-ancestor".into(),
            target.into(),
            branch.into(),
        ],
    )
    .await;
    match is_ancestor {
        Ok(_) => {}
        Err(GitError::Command { code: Some(1), .. }) => {
            return Ok(FastForwardOutcome::NotFastForward);
        }
        Err(err) => return Err(err),
    }
    git(
        repo,
        &[
            "-c".into(),
            "core.longpaths=true".into(),
            "merge".into(),
            "--ff-only".into(),
            "--no-edit".into(),
            "--end-of-options".into(),
            branch.into(),
        ],
    )
    .await?;
    Ok(FastForwardOutcome::Merged {
        head: rev_parse(repo, "HEAD").await?,
    })
}

/// Delete a branch that has been merged (`git branch -d`, never `-D`).
pub async fn delete_merged_branch(repo: &Path, branch: &str) -> Result<(), GitError> {
    git(
        repo,
        &["branch".into(), "-d".into(), "--".into(), branch.into()],
    )
    .await?;
    Ok(())
}

/// Delete a task branch whose work is being thrown away (`git branch -D`). Only for
/// `swarm/...` branches, so a mistake cannot delete a user's branch.
pub async fn discard_task_branch(repo: &Path, branch: &str) -> Result<(), GitError> {
    if !branch.starts_with("swarm/") {
        return Err(GitError::NotTaskBranch(branch.to_owned()));
    }
    git(
        repo,
        &["branch".into(), "-D".into(), "--".into(), branch.into()],
    )
    .await?;
    Ok(())
}

async fn rebase_in_progress(worktree: &Path) -> Result<bool, GitError> {
    for dir in ["rebase-merge", "rebase-apply"] {
        let path = git(
            worktree,
            &["rev-parse".into(), "--git-path".into(), dir.into()],
        )
        .await?;
        let path = Path::new(path.trim());
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            worktree.join(path)
        };
        if path.exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn unmerged_paths(worktree: &Path) -> Result<Vec<String>, GitError> {
    let out = git(
        worktree,
        &[
            "diff".into(),
            "--name-only".into(),
            "--diff-filter=U".into(),
            "-z".into(),
        ],
    )
    .await?;
    Ok(out
        .split('\0')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}
