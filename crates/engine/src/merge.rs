//! The merge queue: one merge at a time into the target branch.
//!
//! For a task in [`TaskState::Reviewing`] the queue rebases its branch onto the latest target in
//! the task's own worktree, runs the project checks there, then fast-forwards the main checkout.
//! If the target moved in between, it rebases and runs the checks again: files that merge
//! cleanly can still break each other, so a passing check on an old base proves nothing.
//!
//! Outcomes:
//! - rebase conflict → `Held` (the person or a retry decides), worktree kept;
//! - previously passing checks fail after rebase → returned to the runner for retry or hold;
//! - other check failures or cancellation → `Failed`, worktree kept;
//! - main checkout on the wrong branch or dirty → `Held`, worktree kept;
//! - merged → `Merged`, then the worktree and branch are removed (a failed removal is logged,
//!   never swallowed, and does not undo the merge).

use std::path::{Path, PathBuf};

use swarm_core::{TaskId, TaskState};
use swarm_git::{
    FastForwardOutcome, GitError, RebaseOutcome, Worktree, Worktrees, delete_merged_branch,
    fast_forward, rebase_onto, rev_parse,
};
use swarm_store::{RunOutcome, Store, StoreError};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::checks::{CheckReport, GateStatus, ProjectProfile, run_checks};

/// How many times the queue rebases when the target keeps moving under it.
pub const DEFAULT_MAX_REBASES: u32 = 3;

/// Serialises merges into one target branch of one repository.
#[derive(Debug)]
pub struct MergeQueue {
    repo: PathBuf,
    target: String,
    max_rebases: u32,
    gate: Mutex<()>,
}

/// What one merge attempt ended in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// The task.
    pub task: TaskId,
    /// Its state afterwards (`Merged`, `Held` or `Failed`).
    pub state: TaskState,
    /// The target's new tip when merged.
    pub head: Option<String>,
}

/// Why the queue could not complete the merge.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    /// The database rejected a read or write.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The task is not waiting to merge.
    #[error("task {task} is {state}, not reviewing")]
    NotReviewing {
        /// The task.
        task: TaskId,
        /// Its current state.
        state: TaskState,
    },
    /// The task has no recorded worktree.
    #[error("task {0} has no worktree")]
    NoWorktree(TaskId),
    /// Manual merge requires the runner to verify planned subtasks first.
    #[error("subtask {0} needs review before merge; use the Swarm runner")]
    SubtaskNeedsReview(TaskId),
    /// Checks passed at the verified commit but failed on the rebased branch.
    #[error("{reason}")]
    RebasedChecksFailed {
        /// The target and failing check.
        reason: String,
        /// Capped check output.
        output: String,
    },
    /// The repository path is unusable.
    #[error(transparent)]
    Git(#[from] GitError),
}

impl MergeQueue {
    /// A queue merging into `target` (e.g. `main`) of the main checkout at `repo` (absolute).
    pub fn new(repo: &Path, target: impl Into<String>) -> Result<Self, MergeError> {
        if !repo.is_absolute() {
            return Err(GitError::NotAbsolute(repo.to_path_buf()).into());
        }
        let repo = dunce::canonicalize(repo).map_err(|source| GitError::Io {
            path: repo.to_path_buf(),
            source,
        })?;
        Ok(Self {
            repo,
            target: target.into(),
            max_rebases: DEFAULT_MAX_REBASES,
            gate: Mutex::new(()),
        })
    }

    /// Change how many rebases are tried when the target keeps moving (at least 1).
    pub fn with_max_rebases(mut self, n: u32) -> Self {
        self.max_rebases = n.max(1);
        self
    }

    /// The branch merged into.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Merge one reviewed task. Waits for any merge already running on this queue.
    pub async fn merge(
        &self,
        store: &mut Store,
        task: TaskId,
        profile: &ProjectProfile,
        worktrees: &Worktrees,
        cancel: CancellationToken,
    ) -> Result<MergeResult, MergeError> {
        if store.subtask_spec(task)?.is_some()
            && store.worker_outcome(task)? != Some(RunOutcome::Passed)
        {
            return Err(MergeError::SubtaskNeedsReview(task));
        }
        self.merge_checked(store, task, profile, worktrees, None, cancel)
            .await
    }

    /// [`merge`](Self::merge), when the checks already passed on the branch at commit
    /// `checked_head`: if the rebase leaves the branch at exactly that commit (the target has
    /// not moved), the checks are not run a second time. When checks fail at a new commit,
    /// [`MergeError::RebasedChecksFailed`] leaves the rebased worktree in `Reviewing`.
    pub async fn merge_checked(
        &self,
        store: &mut Store,
        task: TaskId,
        profile: &ProjectProfile,
        worktrees: &Worktrees,
        checked_head: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<MergeResult, MergeError> {
        let _turn = self.gate.lock().await;
        let record = store.task(task)?.ok_or(StoreError::TaskNotFound(task))?;
        if record.state() != &TaskState::Reviewing {
            return Err(MergeError::NotReviewing {
                task,
                state: record.state().clone(),
            });
        }
        if store
            .best_candidate(task)?
            .is_some_and(|candidate| !candidate.selected)
        {
            return Err(StoreError::InvalidValue(format!(
                "{task} has not won its best-of selection"
            ))
            .into());
        }
        let run = store.task_run(task)?.ok_or(MergeError::NoWorktree(task))?;
        let agent = run.agent.clone();
        let wt = Worktree {
            repo: self.repo.clone(),
            path: run.worktree.clone(),
            branch: run.branch.clone(),
            task,
        };
        let log = |store: &Store, kind: &str, msg: &str| {
            store
                .add_event(kind, Some(task), Some(&agent), msg)
                .map(drop)
        };
        log(
            store,
            "merge",
            &format!("merging {} into {}", wt.branch, self.target),
        )?;

        let mut merged_head = None;
        for attempt in 1..=self.max_rebases {
            let base = match rev_parse(&self.repo, &self.target).await {
                Ok(sha) => sha,
                Err(err) => return finish(store, task, &agent, failed(&err.to_string())),
            };
            let head = match rebase_onto(&wt.path, &base).await {
                Ok(RebaseOutcome::Rebased { head }) => {
                    log(
                        store,
                        "rebase",
                        &format!(
                            "{} rebased onto {} at {}",
                            wt.branch,
                            short(&base),
                            short(&head)
                        ),
                    )?;
                    head
                }
                Ok(RebaseOutcome::Conflict { paths }) => {
                    let reason = conflict_reason(&self.target, &paths);
                    return finish(store, task, &agent, held(&reason));
                }
                Err(err) => return finish(store, task, &agent, failed(&err.to_string())),
            };

            if checked_head.is_some_and(|checked| checked == head) {
                log(
                    store,
                    "checks",
                    &format!(
                        "checks already passed at {} ({} has not moved)",
                        short(&head),
                        self.target
                    ),
                )?;
            } else {
                let report = match run_checks(profile, &wt.path, cancel.clone()).await {
                    Ok(report) => report,
                    Err(err) => return finish(store, task, &agent, failed(&err.to_string())),
                };
                match report.status {
                    GateStatus::Passed => {
                        store.finish_worker_attempt(task, RunOutcome::Passed)?;
                        log(
                            store,
                            "checks",
                            &format!("{} check(s) passed", report.checks.len()),
                        )?;
                    }
                    GateStatus::Cancelled => {
                        store.finish_worker_attempt(task, RunOutcome::Cancelled)?;
                        return finish(store, task, &agent, failed("cancelled during checks"));
                    }
                    GateStatus::Failed => {
                        store.finish_worker_attempt(task, RunOutcome::FailedChecks)?;
                        store.fail_rebased_attempt(task)?;
                        let (reason, output) = check_failure(&report);
                        store.set_task_output(task, &output)?;
                        if checked_head.is_some() {
                            let reason = format!(
                                "checks failed after rebasing onto the latest {}: {reason}",
                                self.target
                            );
                            log(store, "checks", &reason)?;
                            return Err(MergeError::RebasedChecksFailed { reason, output });
                        }
                        return finish(store, task, &agent, failed(&reason));
                    }
                }
            }

            match fast_forward(&self.repo, &self.target, &wt.branch).await {
                Ok(FastForwardOutcome::Merged { head }) => {
                    merged_head = Some(head);
                    break;
                }
                Ok(FastForwardOutcome::NotFastForward) => log(
                    store,
                    "merge",
                    &format!(
                        "{} moved during checks (attempt {attempt}); rebasing again",
                        self.target
                    ),
                )?,
                Err(err @ (GitError::WrongBranch { .. } | GitError::DirtyCheckout { .. })) => {
                    return finish(store, task, &agent, held(&err.to_string()));
                }
                Err(err) => return finish(store, task, &agent, failed(&err.to_string())),
            }
        }

        let Some(head) = merged_head else {
            let reason = format!(
                "{} kept moving; gave up after {} rebase(s)",
                self.target, self.max_rebases
            );
            return finish(store, task, &agent, held(&reason));
        };
        store.transition_task(task, TaskState::Merged)?;
        log(
            store,
            "merge",
            &format!("merged into {} at {}", self.target, short(&head)),
        )?;

        match worktrees.remove(&wt).await {
            Ok(()) => log(store, "worktree", "worktree removed")?,
            Err(err) => log(store, "error", &format!("worktree not removed: {err}"))?,
        }
        match delete_merged_branch(&self.repo, &wt.branch).await {
            Ok(()) => log(store, "branch", &format!("deleted {}", wt.branch))?,
            Err(err) => log(store, "error", &format!("branch not deleted: {err}"))?,
        }
        Ok(MergeResult {
            task,
            state: TaskState::Merged,
            head: Some(head),
        })
    }
}

fn held(reason: &str) -> TaskState {
    TaskState::Held {
        reason: clip(reason, 500),
    }
}

fn failed(reason: &str) -> TaskState {
    TaskState::Failed {
        reason: clip(reason, 500),
    }
}

fn finish(
    store: &mut Store,
    task: TaskId,
    agent: &swarm_core::AgentId,
    state: TaskState,
) -> Result<MergeResult, MergeError> {
    let kind = if matches!(state, TaskState::Held { .. }) {
        "hold"
    } else {
        "error"
    };
    store.add_event(kind, Some(task), Some(agent), state.reason().unwrap_or(""))?;
    store.finish_worker_attempt(task, RunOutcome::Held)?;
    store.transition_task(task, state.clone())?;
    Ok(MergeResult {
        task,
        state,
        head: None,
    })
}

fn conflict_reason(target: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        format!("conflicts with {target}")
    } else {
        format!("conflicts with {target} in: {}", paths.join(", "))
    }
}

/// A one-line reason naming the failing check, and its output (capped).
pub(crate) fn check_failure(report: &CheckReport) -> (String, String) {
    let Some(last) = report.checks.last() else {
        return ("checks failed".to_owned(), String::new());
    };
    let mut name = last.command.program.clone();
    for arg in &last.command.args {
        name.push(' ');
        name.push_str(arg);
    }
    let why = match &last.outcome {
        Ok(outcome) => match outcome.exit_code {
            Some(code) => format!("exit {code}"),
            None => format!("{:?}", outcome.end),
        },
        Err(err) => err.to_string(),
    };
    let output = last
        .output
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (
        format!("check failed: {name} ({why})"),
        tail(&output, 8_000),
    )
}

fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

fn clip(text: &str, max: usize) -> String {
    let text = text.replace('\0', " ");
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut out = String::from("…");
    out.extend(text.chars().skip(count - max + 1));
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn short_handles_short_input() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("0123456789abcdef"), "0123456789");
    }

    #[test]
    fn tail_keeps_the_end() {
        assert_eq!(tail("abcdef", 10), "abcdef");
        let t = tail("abcdefghij", 4);
        assert_eq!(t.chars().count(), 4);
        assert!(t.ends_with("hij"));
    }

    #[test]
    fn conflict_reason_names_paths() {
        assert_eq!(conflict_reason("main", &[]), "conflicts with main");
        assert_eq!(
            conflict_reason("main", &["a.luau".into(), "b.luau".into()]),
            "conflicts with main in: a.luau, b.luau"
        );
    }
}
