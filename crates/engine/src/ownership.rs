//! Ownership check on the real worktree diff.
//!
//! Agents may edit anything; Swarm decides what is allowed. Paths outside the subtask's `owns`
//! globs, and never-valid paths (`.git`, lock files), hold the task.

use std::path::{Component, Path};

use globset::{Glob, GlobSet, GlobSetBuilder};

/// A changed path that is not allowed for this task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrayPath {
    /// Path relative to the worktree, forward slashes.
    pub path: String,
    /// Why it is not allowed.
    pub reason: StrayReason,
}

/// Why a path failed the ownership check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrayReason {
    /// Under `.git` or is the `.git` file/dir pointer.
    DotGit,
    /// A dependency lock file. Swarm, not the agent, owns those.
    LockFile,
    /// Outside the task's `owns` globs.
    OutsideOwns,
}

impl StrayReason {
    fn label(self) -> &'static str {
        match self {
            Self::DotGit => "touches .git",
            Self::LockFile => "lock file",
            Self::OutsideOwns => "outside owns",
        }
    }
}

/// Why ownership could not be checked.
#[derive(Debug, thiserror::Error)]
pub enum OwnershipError {
    /// An `owns` glob did not parse.
    #[error("invalid owns glob {glob:?}: {source}")]
    BadGlob {
        /// The pattern.
        glob: String,
        /// globset's error.
        #[source]
        source: globset::Error,
    },
}

/// Paths from `changed` that the task is not allowed to edit.
///
/// - Empty `owns`: every path is allowed except never-valid ones (`.git`, lock files). Used for
///   simple M2 tasks that have no plan yet.
/// - Non-empty `owns`: a path must match at least one glob (after the never-valid filter).
pub fn stray_paths(changed: &[String], owns: &[String]) -> Result<Vec<StrayPath>, OwnershipError> {
    let owns_set = if owns.is_empty() {
        None
    } else {
        Some(build_owns(owns)?)
    };
    let mut stray = Vec::new();
    for raw in changed {
        let path = normalize(raw);
        if path.is_empty() {
            continue;
        }
        if is_dot_git(&path) {
            stray.push(StrayPath {
                path,
                reason: StrayReason::DotGit,
            });
            continue;
        }
        if is_lock_file(&path) {
            stray.push(StrayPath {
                path,
                reason: StrayReason::LockFile,
            });
            continue;
        }
        if let Some(set) = &owns_set
            && !set.is_match(Path::new(&path))
        {
            stray.push(StrayPath {
                path,
                reason: StrayReason::OutsideOwns,
            });
        }
    }
    Ok(stray)
}

/// One-line reason for a Held task, listing stray paths.
pub fn hold_reason(stray: &[StrayPath]) -> String {
    const MAX: usize = 2_000;
    let mut parts: Vec<String> = stray
        .iter()
        .map(|s| format!("{} ({})", s.path, s.reason.label()))
        .collect();
    parts.sort();
    let body = format!("stray files: {}", parts.join(", "));
    if body.chars().count() <= MAX {
        body
    } else {
        let mut short: String = body.chars().take(MAX - 1).collect();
        short.push('…');
        short
    }
}

fn build_owns(owns: &[String]) -> Result<GlobSet, OwnershipError> {
    let mut builder = GlobSetBuilder::new();
    for glob in owns {
        let parsed = Glob::new(glob).map_err(|source| OwnershipError::BadGlob {
            glob: glob.clone(),
            source,
        })?;
        builder.add(parsed);
    }
    builder.build().map_err(|source| OwnershipError::BadGlob {
        glob: "*".into(),
        source,
    })
}

fn normalize(path: &str) -> String {
    path.trim().replace('\\', "/")
}

fn is_dot_git(path: &str) -> bool {
    Path::new(path).components().any(|c| match c {
        Component::Normal(name) => name == ".git",
        _ => false,
    })
}

fn is_lock_file(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "composer.lock"
            | "Gemfile.lock"
            | "poetry.lock"
            | "Pipfile.lock"
            | "bun.lockb"
            | "bun.lock"
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn empty_owns_allows_normal_files() {
        let stray = stray_paths(&["src/a.luau".into(), "README".into()], &[]).unwrap();
        assert!(stray.is_empty());
    }

    #[test]
    fn empty_owns_still_blocks_git_and_locks() {
        let stray = stray_paths(
            &[
                "src/a.luau".into(),
                ".git/config".into(),
                "Cargo.lock".into(),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(stray.len(), 2);
        assert!(stray.iter().any(|s| s.reason == StrayReason::DotGit));
        assert!(stray.iter().any(|s| s.reason == StrayReason::LockFile));
    }

    #[test]
    fn owns_globs_catch_strays() {
        let owns = vec!["src/server/**".into()];
        let stray = stray_paths(
            &[
                "src/server/Shop.luau".into(),
                "src/client/Ui.luau".into(),
                "note.txt".into(),
            ],
            &owns,
        )
        .unwrap();
        assert_eq!(
            stray.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            vec!["src/client/Ui.luau", "note.txt"]
        );
    }

    #[test]
    fn hold_reason_lists_paths() {
        let reason = hold_reason(&[StrayPath {
            path: "note.txt".into(),
            reason: StrayReason::OutsideOwns,
        }]);
        assert!(reason.contains("note.txt"));
        assert!(reason.contains("outside owns"));
    }
}
