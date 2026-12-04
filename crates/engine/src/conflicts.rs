//! Merge previews for active tasks and event deduplication across scans.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;
use swarm_core::{TaskId, TaskState};
use swarm_git::{GitError, MergePreview, local_branch_tips, preview_merge, rev_parse};
use swarm_store::{Store, StoreError, TaskRun};

/// A conflict between a task and the target branch or another task.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ConflictWarning {
    /// The task, or the older task in a pair.
    pub a: TaskId,
    /// The newer task in a pair, or `None` for the target branch.
    pub b: Option<TaskId>,
    /// Paths with conflicts, in sorted order.
    pub paths: Vec<String>,
}

impl ConflictWarning {
    /// A single-line description suitable for the console and event log.
    pub fn describe(&self, target: &str) -> String {
        let paths = self
            .paths
            .iter()
            .map(|path| escape_controls(path))
            .collect::<Vec<_>>()
            .join(", ");
        let paths_suffix = if paths.is_empty() {
            String::new()
        } else {
            format!(" in: {paths}")
        };
        match self.b {
            Some(b) => format!("{} and {b} conflict{paths_suffix}", self.a),
            None => format!(
                "{} conflicts with {}{paths_suffix}",
                self.a,
                escape_controls(target)
            ),
        }
    }
}

/// A conflict scan could not read its tasks or complete a Git operation.
#[derive(Debug, thiserror::Error)]
pub enum ConflictScanError {
    /// Reading the task or run records failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Git could not complete the scan.
    #[error(transparent)]
    Git(#[from] GitError),
}

pub(crate) fn active_runs(store: &Store) -> Result<Vec<TaskRun>, StoreError> {
    let mut runs = Vec::new();
    for task in store.tasks()? {
        if matches!(task.state(), TaskState::Running | TaskState::Reviewing)
            && let Some(run) = store.task_run(task.id)?
        {
            runs.push(run);
        }
    }
    Ok(runs)
}

/// Preview each active task against the target, then each pair of active tasks.
pub async fn scan(
    store: &Store,
    repo: &Path,
    target: &str,
) -> Result<Vec<ConflictWarning>, ConflictScanError> {
    let runs = active_runs(store)?;
    Ok(scan_runs(&runs, repo, target).await?)
}

pub(crate) async fn scan_runs(
    runs: &[TaskRun],
    repo: &Path,
    target: &str,
) -> Result<Vec<ConflictWarning>, GitError> {
    if runs.is_empty() {
        return Ok(Vec::new());
    }

    let tips = local_branch_tips(repo).await?;
    let active: Vec<_> = runs
        .iter()
        .filter_map(|run| tips.get(&run.branch).map(|tip| (run.task, tip)))
        .collect();
    if active.is_empty() {
        return Ok(Vec::new());
    }
    let target_tip = match tips.get(target) {
        Some(tip) => tip.clone(),
        None => rev_parse(repo, target).await?,
    };
    let mut warnings = Vec::new();
    for &(a, tip) in &active {
        if let MergePreview::Conflicts { paths } = preview_merge(repo, &target_tip, tip).await? {
            warnings.push(ConflictWarning { a, b: None, paths });
        }
    }
    let mut pairs = active.iter();
    while let Some(&(a, tip)) = pairs.next() {
        for &(b, other) in pairs.as_slice() {
            if let MergePreview::Conflicts { paths } = preview_merge(repo, tip, other).await? {
                warnings.push(ConflictWarning {
                    a,
                    b: Some(b),
                    paths,
                });
            }
        }
    }
    Ok(warnings)
}

/// Remembers the warnings reported by successive scans of one repo and target.
#[derive(Debug, Default)]
pub struct ConflictWatch {
    reported: BTreeSet<ConflictWarning>,
}

impl ConflictWatch {
    /// Start a watch with no previously reported warnings.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn has_warnings(&self) -> bool {
        !self.reported.is_empty()
    }

    /// Append one event for each new or cleared warning.
    pub fn record(
        &mut self,
        store: &Store,
        warnings: &[ConflictWarning],
    ) -> Result<(), StoreError> {
        let current: BTreeSet<_> = warnings.iter().cloned().collect();
        let cleared: Vec<_> = self.reported.difference(&current).cloned().collect();
        for warning in cleared {
            let message = format!("Cleared: {}", warning.describe("target branch"));
            store.add_event("conflict_cleared", Some(warning.a), None, &message)?;
            self.reported.remove(&warning);
        }
        for warning in current {
            if !self.reported.contains(&warning) {
                store.add_event(
                    "conflict_warning",
                    Some(warning.a),
                    None,
                    &warning.describe("target branch"),
                )?;
                self.reported.insert(warning);
            }
        }
        Ok(())
    }
}

fn escape_controls(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            escaped.extend(c.escape_debug());
        } else {
            escaped.push(c);
        }
    }
    escaped
}
