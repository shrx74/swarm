//! What a person can do with a task that stopped: held or failed (M2.10).
//!
//! - [`requeue`]: throw the attempt away (worktree and branch) and put the task back in the
//!   queue. A failed task cannot go back (its record stays as it ended), so a failed top-level
//!   task is submitted again as a new task with the same text.
//! - [`accept`]: a held result goes on to verification and merge as it is. The simple-task
//!   safety net is not applied again to an accepted result; checks and review still run.
//! - [`discard`]: throw the attempt away and leave the task failed.
//!
//! A held subtask's planned task was held with it; requeue and accept put the planned task back
//! to `running` so it closes when its subtasks merge.

use std::path::Path;

use swarm_core::{TaskId, TaskState};
use swarm_git::{Worktree, Worktrees, common_git_dir, discard_task_branch};
use swarm_store::{Store, StoreError};

/// What a recovery did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered {
    /// The task is queued again.
    Requeued(TaskId),
    /// A failed task was submitted again as this new task.
    Resubmitted {
        /// The failed task.
        from: TaskId,
        /// The new task.
        new: TaskId,
    },
    /// The held result goes on to verification.
    Accepted(TaskId),
    /// The attempt was thrown away; the task is failed.
    Discarded(TaskId),
}

/// Why a recovery was refused.
#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    /// The database rejected a read or write.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// No such task.
    #[error("task {0} does not exist")]
    NotFound(TaskId),
    /// The task is in a state this action does not apply to.
    #[error("task {task} is {state}; {action} works on {allowed} tasks")]
    WrongState {
        /// The task.
        task: TaskId,
        /// Its state name.
        state: String,
        /// The action asked for.
        action: &'static str,
        /// The states it works on.
        allowed: &'static str,
    },
    /// The task was planned into subtasks; act on those.
    #[error("task {0} was planned into subtasks; requeue, accept or discard those instead")]
    HasSubtasks(TaskId),
    /// A failed subtask cannot be submitted again on its own.
    #[error(
        "subtask {0} failed; discard it and submit the change again, or requeue its planned task's \
         other subtasks"
    )]
    FailedSubtask(TaskId),
    /// The held task has no recorded worktree, so there is no result to accept.
    #[error("task {0} has no recorded worktree; there is no result to accept")]
    NoResult(TaskId),
    /// Candidate worktrees are managed by their selection group.
    #[error("candidate {task} is managed by best-of task {group}")]
    BestCandidate { task: TaskId, group: TaskId },
    /// The worktree or branch could not be removed.
    #[error("could not remove the attempt of {task}: {reason}")]
    Cleanup {
        /// The task.
        task: TaskId,
        /// What git said.
        reason: String,
    },
}

/// Throw the attempt away and queue the task again (see the module docs).
pub async fn requeue(
    store: &mut Store,
    worktrees: &Worktrees,
    repo: &Path,
    task: TaskId,
) -> Result<Recovered, RecoverError> {
    if let Some(candidate) = store.best_candidate(task)? {
        return Err(RecoverError::BestCandidate {
            task,
            group: candidate.group,
        });
    }
    let record = store.task(task)?.ok_or(RecoverError::NotFound(task))?;
    if !store.children(task)?.is_empty() {
        return Err(RecoverError::HasSubtasks(task));
    }
    match record.state() {
        TaskState::Held { .. } => {
            if store.is_best_group(task)? {
                return Err(StoreError::InvalidValue(format!(
                    "{task} has results awaiting a best-of pick"
                ))
                .into());
            }
            remove_attempt(store, worktrees, repo, task).await?;
            store.transition_task(task, TaskState::Queued)?;
            store.add_event("requeue", Some(task), None, "requeued by you")?;
            reopen_parent(store, task)?;
            Ok(Recovered::Requeued(task))
        }
        TaskState::Failed { .. } => {
            if store.task_parent(task)?.is_some() {
                return Err(RecoverError::FailedSubtask(task));
            }
            remove_attempt(store, worktrees, repo, task).await?;
            let new = store.add_task(&record.prompt)?.id;
            store.add_event(
                "requeue",
                Some(task),
                None,
                &format!("submitted again as {new}"),
            )?;
            store.add_event(
                "requeue",
                Some(new),
                None,
                &format!("resubmitted from {task}"),
            )?;
            Ok(Recovered::Resubmitted { from: task, new })
        }
        other => Err(wrong_state(task, other, "requeue", "held or failed")),
    }
}

/// Send a held result on to verification and merge as it is.
pub fn accept(store: &mut Store, task: TaskId) -> Result<Recovered, RecoverError> {
    ensure_selected(store, task)?;
    let record = store.task(task)?.ok_or(RecoverError::NotFound(task))?;
    if !store.children(task)?.is_empty() {
        return Err(RecoverError::HasSubtasks(task));
    }
    if !matches!(record.state(), TaskState::Held { .. }) {
        return Err(wrong_state(task, record.state(), "accept", "held"));
    }
    if store.task_run(task)?.is_none() {
        return Err(RecoverError::NoResult(task));
    }
    store.transition_task(task, TaskState::Reviewing)?;
    store.add_event(
        "accept",
        Some(task),
        None,
        "accepted by you; checks (and review for a subtask) still run before merge",
    )?;
    reopen_parent(store, task)?;
    Ok(Recovered::Accepted(task))
}

/// Throw the attempt away and leave the task failed.
pub async fn discard(
    store: &mut Store,
    worktrees: &Worktrees,
    repo: &Path,
    task: TaskId,
) -> Result<Recovered, RecoverError> {
    ensure_selected(store, task)?;
    let record = store.task(task)?.ok_or(RecoverError::NotFound(task))?;
    if !store.children(task)?.is_empty() {
        return Err(RecoverError::HasSubtasks(task));
    }
    if !matches!(
        record.state(),
        TaskState::Held { .. } | TaskState::Failed { .. }
    ) {
        return Err(wrong_state(
            task,
            record.state(),
            "discard",
            "held or failed",
        ));
    }
    for candidate in store.best_candidates(task)? {
        remove_attempt(store, worktrees, repo, candidate.task).await?;
        let candidate_task = store
            .task(candidate.task)?
            .ok_or(RecoverError::NotFound(candidate.task))?;
        if !candidate_task.state().is_finished() {
            store.transition_task(
                candidate.task,
                TaskState::Failed {
                    reason: "best-of task discarded by you".into(),
                },
            )?;
        }
    }
    remove_attempt(store, worktrees, repo, task).await?;
    store.transition_task(
        task,
        TaskState::Failed {
            reason: "discarded by you".into(),
        },
    )?;
    store.add_event("discard", Some(task), None, "discarded by you")?;
    Ok(Recovered::Discarded(task))
}

fn ensure_selected(store: &Store, task: TaskId) -> Result<(), RecoverError> {
    if let Some(candidate) = store.best_candidate(task)?
        && !candidate.selected
    {
        return Err(RecoverError::BestCandidate {
            task,
            group: candidate.group,
        });
    }
    Ok(())
}

/// Remove the task's worktree and branch (if any) and forget its run.
pub(crate) async fn remove_attempt(
    store: &mut Store,
    worktrees: &Worktrees,
    repo: &Path,
    task: TaskId,
) -> Result<bool, RecoverError> {
    let Some(run) = store.task_run(task)? else {
        return Ok(false);
    };
    let wt = Worktree {
        repo: repo.to_path_buf(),
        path: run.worktree.clone(),
        branch: run.branch.clone(),
        task,
    };
    let cleanup = |reason: String| RecoverError::Cleanup { task, reason };
    let repo_git = common_git_dir(repo)
        .await
        .map_err(|e| cleanup(format!("{} is not a git repository: {e}", repo.display())))?;
    if !run.worktree.exists() {
        // Without the worktree there is no proof the branch belongs to `repo`; a task branch
        // of the same name in another repository must never be deleted by mistake.
        store.clear_task_run(task)?;
        store.add_event(
            "warning",
            Some(task),
            None,
            &format!(
                "worktree {} was already gone; branch {} was left for you to delete",
                run.worktree.display(),
                run.branch
            ),
        )?;
        return Ok(false);
    }
    let wt_git = common_git_dir(&run.worktree)
        .await
        .map_err(|e| cleanup(e.to_string()))?;
    if wt_git != repo_git {
        return Err(cleanup(format!(
            "the worktree belongs to {}, not to {}",
            wt_git.display(),
            repo.display()
        )));
    }
    {
        // An agent's lock may still be on it if the run was killed; unlock is harmless if not.
        let _ = worktrees.unlock(&wt).await;
        worktrees
            .remove(&wt)
            .await
            .map_err(|e| cleanup(e.to_string()))?;
        store.add_event("worktree", Some(task), None, "worktree removed")?;
    }
    match discard_task_branch(repo, &run.branch).await {
        Ok(()) => {
            store.add_event(
                "branch",
                Some(task),
                None,
                &format!("deleted {}", run.branch),
            )?;
        }
        // Already gone (removed by hand) is fine; anything else is reported.
        Err(err) if branch_missing(&err) => {}
        Err(err) => return Err(cleanup(err.to_string())),
    }
    store.clear_task_run(task)?;
    Ok(true)
}

fn branch_missing(err: &swarm_git::GitError) -> bool {
    err.to_string().contains("not found")
}

/// A subtask coming back to life puts its held planned task back to `running`.
pub(crate) fn reopen_parent(store: &mut Store, task: TaskId) -> Result<(), StoreError> {
    let Some(parent) = store.task_parent(task)? else {
        return Ok(());
    };
    let Some(record) = store.task(parent)? else {
        return Ok(());
    };
    if matches!(record.state(), TaskState::Held { .. }) {
        store.transition_task(parent, TaskState::Running)?;
        store.add_event(
            "plan",
            Some(parent),
            None,
            &format!("running again: subtask {task} was picked up again"),
        )?;
    }
    Ok(())
}

fn wrong_state(
    task: TaskId,
    state: &TaskState,
    action: &'static str,
    allowed: &'static str,
) -> RecoverError {
    RecoverError::WrongState {
        task,
        state: state.name().to_owned(),
        action,
        allowed,
    }
}
