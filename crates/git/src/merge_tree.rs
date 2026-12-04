//! Preview merges without touching the worktree or index.

use std::collections::BTreeMap;
use std::path::Path;

use swarm_platform::process::{EndReason, Stream};
use tokio::sync::OnceCell;

use crate::GitError;
use crate::run::{git, run_git};

static GIT_VERSION: OnceCell<String> = OnceCell::const_new();

/// Result of a virtual merge between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergePreview {
    /// The merge is clean.
    Clean {
        /// Object ID of the resulting tree.
        tree: String,
    },
    /// Git reported a merge conflict.
    Conflicts {
        /// Repository-relative paths Git reported as conflicted.
        paths: Vec<String>,
    },
}

/// Preview merging `other` into `base_branch`. Both inputs may be commit IDs.
///
/// Git may write result objects to the object database.
pub async fn preview_merge(
    repo: &Path,
    base_branch: &str,
    other: &str,
) -> Result<MergePreview, GitError> {
    let version = GIT_VERSION
        .get_or_try_init(|| async { git(repo, &["--version".into()]).await })
        .await?;
    if !supports_merge_tree(version) {
        return Err(GitError::MergeTreeVersion(version.clone()));
    }

    let output = run_git(
        repo,
        &[
            "merge-tree".into(),
            "--write-tree".into(),
            "--name-only".into(),
            "--no-messages".into(),
            "-z".into(),
            "--".into(),
            base_branch.into(),
            other.into(),
        ],
        true,
    )
    .await?;
    let (EndReason::Exited, Some(code @ (0 | 1))) = (&output.outcome.end, output.outcome.exit_code)
    else {
        return Err(output.command_error());
    };
    if output.outcome.output_capped || output.lines.iter().any(|line| line.truncated) {
        return Err(GitError::InvalidOutput("merge-tree"));
    }
    let mut records = output
        .lines
        .iter()
        .filter(|line| line.stream == Stream::Stdout)
        .map(|line| &line.text);
    let Some(tree) = records.next().filter(|tree| is_object_id(tree)) else {
        // An unknown ref can also return 1, with no result tree.
        return Err(if code == 1 {
            output.command_error()
        } else {
            GitError::InvalidOutput("merge-tree")
        });
    };
    if code == 0 {
        return Ok(MergePreview::Clean { tree: tree.clone() });
    }
    let mut paths: Vec<_> = records.filter(|path| !path.is_empty()).cloned().collect();
    paths.sort_unstable();
    paths.dedup();
    Ok(MergePreview::Conflicts { paths })
}

/// Snapshot local branch names (without `refs/heads/`) and their object IDs.
///
/// Callers can preview the captured commits even if a branch moves or disappears mid-scan.
pub async fn local_branch_tips(repo: &Path) -> Result<BTreeMap<String, String>, GitError> {
    let output = run_git(
        repo,
        &[
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            "refs/heads/".into(),
        ],
        false,
    )
    .await?;
    if !output.outcome.success() {
        return Err(output.command_error());
    }
    if output.outcome.output_capped {
        return Err(GitError::InvalidOutput("for-each-ref"));
    }
    output
        .lines
        .iter()
        .filter(|line| line.stream == Stream::Stdout)
        .map(|line| {
            line.text
                .split_once(" refs/heads/")
                .filter(|(id, name)| !line.truncated && is_object_id(id) && !name.is_empty())
                .map(|(id, name)| (name.to_owned(), id.to_owned()))
                .ok_or(GitError::InvalidOutput("for-each-ref"))
        })
        .collect()
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn supports_merge_tree(version: &str) -> bool {
    let Some(version) = version.trim().strip_prefix("git version ") else {
        return false;
    };
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
    matches!((major, minor), (Some(2), Some(38..)) | (Some(3..), Some(_)))
}

#[cfg(test)]
mod tests {
    use super::supports_merge_tree;

    #[test]
    fn requires_git_2_38() {
        assert!(!supports_merge_tree("git version 2.37.6"));
        assert!(supports_merge_tree("git version 2.38.0"));
        assert!(supports_merge_tree("git version 2.55.0.windows.3"));
        assert!(supports_merge_tree("git version 3.0.0"));
        assert!(!supports_merge_tree("unexpected output"));
    }
}
