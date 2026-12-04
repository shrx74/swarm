//! List paths changed in a worktree (vs HEAD), including untracked files.

use std::path::{Path, PathBuf};

use crate::GitError;
use crate::run::git;

/// Files Swarm itself writes into a worktree (a Rojo preview project, the `rojo build` check
/// output, the `rojo sourcemap` scratch file). They are never an agent's change: not listed by
/// [`changed_paths`] and never committed.
pub const SWARM_SCRATCH_FILES: &[&str] = &[
    ".swarm-preview.project.json",
    ".swarm-check.rbxl",
    ".swarm-sourcemap.json",
];

/// Exclude scratch files, including Rojo previews beside nested project files.
pub(crate) fn pathspec_without_scratch() -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["--".into(), ".".into()];
    for file in SWARM_SCRATCH_FILES {
        args.push(format!(":(top,exclude,literal){file}").into());
    }
    args.push(":(top,exclude,glob)**/.swarm-preview.project.json".into());
    args
}

/// Every path that differs from `HEAD` in `worktree`, including untracked files.
///
/// Paths use forward slashes and are relative to the worktree root. `.git` itself is never
/// listed (git does not report it as a worktree path).
pub async fn changed_paths(worktree: &Path) -> Result<Vec<String>, GitError> {
    if !worktree.is_absolute() {
        return Err(GitError::NotAbsolute(worktree.to_path_buf()));
    }
    // Named + untracked; ignore what is already committed.
    let text = git(
        worktree,
        &[
            "status".into(),
            "--porcelain=v1".into(),
            "-uall".into(),
            "--ignore-submodules=all".into(),
        ]
        .into_iter()
        .chain(pathspec_without_scratch())
        .collect::<Vec<_>>(),
    )
    .await?;
    Ok(parse_porcelain(&text))
}

/// Unified diff of everything committed on the worktree's branch since it left `base`
/// (`git diff base...HEAD`), without Swarm's scratch files. Used for the orchestrator review.
pub async fn branch_diff(worktree: &Path, base: &str) -> Result<String, GitError> {
    if !worktree.is_absolute() {
        return Err(GitError::NotAbsolute(worktree.to_path_buf()));
    }
    git(
        worktree,
        &[
            "diff".into(),
            "--no-color".into(),
            "--no-ext-diff".into(),
            format!("{base}...HEAD").into(),
        ]
        .into_iter()
        .chain(pathspec_without_scratch())
        .collect::<Vec<_>>(),
    )
    .await
}

/// Paths changed on the worktree's branch since it left `base` (`git diff --name-only
/// base...HEAD`), forward slashes, without Swarm's scratch files.
pub async fn branch_changed_paths(worktree: &Path, base: &str) -> Result<Vec<String>, GitError> {
    diff_paths(worktree, format!("{base}...HEAD")).await
}

/// Paths that differ between the original commit and the current `HEAD` of a checkout.
pub async fn committed_changed_paths(worktree: &Path, base: &str) -> Result<Vec<String>, GitError> {
    diff_paths(worktree, format!("{base}..HEAD")).await
}

async fn diff_paths(worktree: &Path, range: String) -> Result<Vec<String>, GitError> {
    if !worktree.is_absolute() {
        return Err(GitError::NotAbsolute(worktree.to_path_buf()));
    }
    let text = git(
        worktree,
        &[
            "-c".into(),
            "core.quotePath=false".into(),
            "diff".into(),
            "--name-only".into(),
            "--no-renames".into(),
            range.into(),
        ]
        .into_iter()
        .chain(pathspec_without_scratch())
        .collect::<Vec<_>>(),
    )
    .await?;
    Ok(text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Paths relative to `worktree` as [`PathBuf`]s (still relative; callers join if needed).
pub async fn changed_path_bufs(worktree: &Path) -> Result<Vec<PathBuf>, GitError> {
    Ok(changed_paths(worktree)
        .await?
        .into_iter()
        .map(PathBuf::from)
        .collect())
}

fn parse_porcelain(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        // XY<space>path  or  XY<space>old -> new
        let rest = &line[3..];
        if let Some((from, to)) = rest.split_once(" -> ") {
            push_unique(&mut out, normalize_status_path(from));
            push_unique(&mut out, normalize_status_path(to));
        } else {
            push_unique(&mut out, normalize_status_path(rest));
        }
    }
    out
}

fn normalize_status_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        // git quotes with C-style escapes when needed; for our tests plain paths are enough.
        trimmed[1..trimmed.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
            .replace("\\n", "\n")
            .replace("\\t", "\t")
    } else {
        trimmed.to_owned()
    };
    unquoted.replace('\\', "/")
}

fn push_unique(out: &mut Vec<String>, path: String) {
    if path.is_empty() {
        return;
    }
    if !out.iter().any(|p| p == &path) {
        out.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_lists_modified_untracked_and_renames() {
        let text = "\
M  src/a.luau
?? note.txt
R  old.txt -> new.txt
";
        let paths = parse_porcelain(text);
        assert_eq!(
            paths,
            vec![
                "src/a.luau".to_owned(),
                "note.txt".to_owned(),
                "old.txt".to_owned(),
                "new.txt".to_owned(),
            ]
        );
    }

    #[test]
    fn scratch_files_exclude_sourcemap() {
        assert!(SWARM_SCRATCH_FILES.contains(&".swarm-sourcemap.json"));
        let args = pathspec_without_scratch();
        assert!(
            args.iter()
                .any(|arg| arg == ":(top,exclude,literal).swarm-sourcemap.json")
        );
    }
}
