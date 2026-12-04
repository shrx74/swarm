//! Where a task's worktree and branch live while it is running.

use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};
use swarm_core::{AgentId, SessionId, TaskId, TaskState};

use crate::{Store, StoreError};

/// The worktree recorded for a task that has been dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRun {
    /// The task.
    pub task: TaskId,
    /// Agent that was given the work.
    pub agent: AgentId,
    /// Worktree folder.
    pub worktree: PathBuf,
    /// Branch checked out in the worktree.
    pub branch: String,
    /// Provider conversation id, once the CLI reports one.
    pub session_id: Option<SessionId>,
}

impl Store {
    /// Record where `task` is being worked on. The task must be [`TaskState::Running`], and it
    /// must not already have a worktree.
    pub fn set_task_run(&self, run: &TaskRun) -> Result<(), StoreError> {
        let record = self
            .task(run.task)?
            .ok_or(StoreError::TaskNotFound(run.task))?;
        if record.state() != &TaskState::Running {
            return Err(StoreError::InvalidValue(format!(
                "task {} is {}, so it cannot be given a worktree",
                run.task,
                record.state()
            )));
        }
        if self.task_run(run.task)?.is_some() {
            return Err(StoreError::InvalidValue(format!(
                "task {} already has a worktree",
                run.task
            )));
        }
        let branch = clean_branch(&run.branch)?;
        if !run.worktree.is_absolute() {
            return Err(StoreError::InvalidValue(
                "a worktree path must be absolute".into(),
            ));
        }
        self.conn.execute(
            "INSERT INTO task_runs (task_id, agent_id, worktree, branch, session_id)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![
                id_to_sql(run.task)?,
                run.agent.as_str(),
                run.worktree.to_string_lossy().as_ref(),
                branch,
            ],
        )?;
        Ok(())
    }

    /// The recorded worktree, if dispatch has written one.
    pub fn task_run(&self, task: TaskId) -> Result<Option<TaskRun>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT task_id, agent_id, worktree, branch, session_id
                 FROM task_runs WHERE task_id = ?1",
                [id_to_sql(task)?],
                |row| {
                    Ok(RawRun {
                        task_id: row.get(0)?,
                        agent_id: row.get(1)?,
                        worktree: row.get(2)?,
                        branch: row.get(3)?,
                        session_id: row.get(4)?,
                    })
                },
            )
            .optional()?;
        row.map(RawRun::into_run).transpose()
    }

    /// Forget the worktree of a task that goes back to the queue (its worktree was removed).
    /// Returns whether a row was removed.
    pub fn clear_task_run(&self, task: TaskId) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "DELETE FROM task_runs WHERE task_id = ?1",
            [id_to_sql(task)?],
        )?;
        Ok(n > 0)
    }

    /// Remember the provider conversation id for a later resume.
    pub fn set_task_session(&self, task: TaskId, session: &SessionId) -> Result<(), StoreError> {
        let n = self.conn.execute(
            "UPDATE task_runs SET session_id = ?1 WHERE task_id = ?2",
            params![session.as_str(), id_to_sql(task)?],
        )?;
        if n == 0 {
            return Err(StoreError::InvalidValue(format!(
                "task {task} has no worktree to attach a session to"
            )));
        }
        Ok(())
    }
}

struct RawRun {
    task_id: i64,
    agent_id: String,
    worktree: String,
    branch: String,
    session_id: Option<String>,
}

impl RawRun {
    fn into_run(self) -> Result<TaskRun, StoreError> {
        let task = u64::try_from(self.task_id).map(TaskId).map_err(|_| {
            StoreError::Corrupt(format!("task id {} is out of range", self.task_id))
        })?;
        let agent = AgentId::new(self.agent_id.clone()).map_err(|_| {
            StoreError::Corrupt(format!("task {task}: bad agent id {:?}", self.agent_id))
        })?;
        let session_id = match self.session_id {
            Some(id) => Some(
                SessionId::new(id.clone())
                    .map_err(|_| StoreError::Corrupt(format!("task {task}: bad session id")))?,
            ),
            None => None,
        };
        Ok(TaskRun {
            task,
            agent,
            worktree: PathBuf::from(self.worktree),
            branch: self.branch,
            session_id,
        })
    }
}

fn clean_branch(branch: &str) -> Result<&str, StoreError> {
    let ok = !branch.is_empty()
        && branch.len() <= 128
        && !branch.starts_with('-')
        && !branch.contains('\0')
        && !branch.chars().any(char::is_whitespace)
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c));
    if ok {
        Ok(branch)
    } else {
        Err(StoreError::InvalidValue(format!(
            "branch {branch:?} is not a plain git branch name"
        )))
    }
}

fn id_to_sql(id: TaskId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::Corrupt(format!("task {id} is out of range")))
}
