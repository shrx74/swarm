//! The `tasks` table.
//!
//! Task state lives here (unlike an agent's login, which is re-checked through the provider
//! CLI). Writes go through [`Task::transition`](swarm_core::Task::transition), so a row can only
//! move the way the state machine allows.

use rusqlite::{Connection, OptionalExtension, Row, params};
use swarm_core::{CoreError, Task, TaskId, TaskState, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Longest task prompt, in characters.
pub const MAX_TASK_PROMPT_CHARS: usize = 100_000;
/// Longest failure or hold reason, in characters. Long enough for the check output kept on a
/// failed task.
pub const MAX_TASK_REASON_CHARS: usize = 100_000;

const COLUMNS: &str = "id, prompt, state, reason, created_at_ms, updated_at_ms";

/// A task as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    /// Assigned on insert.
    pub id: TaskId,
    /// What the user asked for.
    pub prompt: String,
    state: TaskState,
    /// When it was submitted.
    pub created_at: Timestamp,
    /// Last state change.
    pub updated_at: Timestamp,
}

impl TaskRecord {
    /// Current state.
    pub fn state(&self) -> &TaskState {
        &self.state
    }

    /// The domain task (a snapshot; changing it does not write).
    pub fn to_task(&self) -> Task {
        Task::from_stored(self.id, self.prompt.clone(), self.state.clone())
    }
}

impl Store {
    /// Submit a task. It starts [`TaskState::Queued`]. The prompt is trimmed; an empty one is
    /// refused.
    pub fn add_task(&self, prompt: &str) -> Result<TaskRecord, StoreError> {
        let prompt = clean_prompt(prompt)?;
        let now = ms_to_sql(Timestamp::now().0);
        self.conn.execute(
            "INSERT INTO tasks (prompt, state, reason, created_at_ms, updated_at_ms)
             VALUES (?1, 'queued', NULL, ?2, ?2)",
            params![prompt, now],
        )?;
        let id = task_id(self.conn.last_insert_rowid())?;
        self.task(id)?
            .ok_or_else(|| StoreError::Corrupt(format!("task {id} disappeared after insert")))
    }

    /// One task, if it exists.
    pub fn task(&self, id: TaskId) -> Result<Option<TaskRecord>, StoreError> {
        read_one(&self.conn, id)
    }

    /// Every task, oldest first (submission order).
    pub fn tasks(&self) -> Result<Vec<TaskRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM tasks ORDER BY id"))?;
        let raws = stmt
            .query_map([], read_raw)?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter().map(RawTask::into_record).collect()
    }

    /// Move `id` to `to` if the state machine allows it. On refusal the row is unchanged.
    pub fn transition_task(&mut self, id: TaskId, to: TaskState) -> Result<TaskRecord, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = transition(&tx, id, to)?;
        tx.commit()?;
        Ok(updated)
    }
}

pub(crate) fn transition(
    conn: &Connection,
    id: TaskId,
    to: TaskState,
) -> Result<TaskRecord, StoreError> {
    if let Some(reason) = to.reason() {
        clean_reason(reason)?;
    }
    let current = read_one(conn, id)?.ok_or(StoreError::TaskNotFound(id))?;
    let from_name = current.state().name();
    let mut task = current.to_task();
    task.transition(to).map_err(|e| map_transition(id, e))?;
    let (state, reason) = state_parts(task.state());
    let now = ms_to_sql(Timestamp::now().0);
    let n = conn.execute(
        "UPDATE tasks SET state = ?1, reason = ?2, updated_at_ms = ?3
         WHERE id = ?4 AND state = ?5",
        params![state, reason, now, id_to_sql(id)?, from_name],
    )?;
    if n != 1 {
        return Err(StoreError::Corrupt(format!(
            "task {id} changed while it was being updated"
        )));
    }
    read_one(conn, id)?.ok_or(StoreError::TaskNotFound(id))
}

fn read_one(conn: &Connection, id: TaskId) -> Result<Option<TaskRecord>, StoreError> {
    let row = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM tasks WHERE id = ?1"),
            [id_to_sql(id)?],
            read_raw,
        )
        .optional()?;
    row.map(RawTask::into_record).transpose()
}

struct RawTask {
    id: i64,
    prompt: String,
    state: String,
    reason: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn read_raw(r: &Row<'_>) -> rusqlite::Result<RawTask> {
    Ok(RawTask {
        id: r.get(0)?,
        prompt: r.get(1)?,
        state: r.get(2)?,
        reason: r.get(3)?,
        created_at_ms: r.get(4)?,
        updated_at_ms: r.get(5)?,
    })
}

impl RawTask {
    fn into_record(self) -> Result<TaskRecord, StoreError> {
        let id = task_id(self.id)?;
        let corrupt = |what: &str| StoreError::Corrupt(format!("task {id}: {what}"));
        let state_name = self.state;
        let state = parse_state(&state_name, self.reason)
            .map_err(|()| corrupt(&format!("state {state_name:?} does not match its reason")))?;
        let created_at =
            timestamp(self.created_at_ms).map_err(|()| corrupt("created_at is out of range"))?;
        let updated_at =
            timestamp(self.updated_at_ms).map_err(|()| corrupt("updated_at is out of range"))?;
        Ok(TaskRecord {
            id,
            prompt: self.prompt,
            state,
            created_at,
            updated_at,
        })
    }
}

fn parse_state(name: &str, reason: Option<String>) -> Result<TaskState, ()> {
    match (name, reason) {
        ("queued", None) => Ok(TaskState::Queued),
        ("running", None) => Ok(TaskState::Running),
        ("reviewing", None) => Ok(TaskState::Reviewing),
        ("merged", None) => Ok(TaskState::Merged),
        ("failed", Some(reason)) if reason_ok(&reason) => Ok(TaskState::Failed { reason }),
        ("held", Some(reason)) if reason_ok(&reason) => Ok(TaskState::Held { reason }),
        _ => Err(()),
    }
}

/// A stored reason: non-blank, no NUL. Length was checked on the way in.
fn reason_ok(reason: &str) -> bool {
    !reason.trim().is_empty() && !reason.contains('\0')
}

fn state_parts(state: &TaskState) -> (&'static str, Option<&str>) {
    (state.name(), state.reason())
}

pub(crate) fn task_id(id: i64) -> Result<TaskId, StoreError> {
    u64::try_from(id)
        .map(TaskId)
        .map_err(|_| StoreError::Corrupt(format!("task id {id} is out of range")))
}

pub(crate) fn id_to_sql(id: TaskId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::Corrupt(format!("task {id} is out of range")))
}

fn timestamp(ms: i64) -> Result<Timestamp, ()> {
    u64::try_from(ms).map(Timestamp).map_err(|_| ())
}

fn map_transition(id: TaskId, err: CoreError) -> StoreError {
    match err {
        CoreError::InvalidTaskTransition { from, to } => StoreError::InvalidTaskTransition {
            id,
            from: from.to_string(),
            to: to.to_string(),
        },
        CoreError::InvalidTask(msg) => StoreError::InvalidValue(msg.to_owned()),
        other => StoreError::InvalidValue(other.to_string()),
    }
}

fn clean_prompt(prompt: &str) -> Result<String, StoreError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(StoreError::InvalidValue(
            "a task prompt cannot be empty".into(),
        ));
    }
    if prompt.contains('\0') {
        return Err(StoreError::InvalidValue(
            "a task prompt cannot contain a NUL byte".into(),
        ));
    }
    if prompt.chars().count() > MAX_TASK_PROMPT_CHARS {
        return Err(StoreError::InvalidValue(format!(
            "a task prompt must be at most {MAX_TASK_PROMPT_CHARS} characters"
        )));
    }
    Ok(prompt.to_owned())
}

fn clean_reason(reason: &str) -> Result<(), StoreError> {
    if reason.trim().is_empty() {
        return Err(StoreError::InvalidValue(
            "a failed or held task needs a reason".into(),
        ));
    }
    if reason.contains('\0') {
        return Err(StoreError::InvalidValue(
            "a task reason cannot contain a NUL byte".into(),
        ));
    }
    if reason.chars().count() > MAX_TASK_REASON_CHARS {
        return Err(StoreError::InvalidValue(format!(
            "a task reason must be at most {MAX_TASK_REASON_CHARS} characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use swarm_core::AgentId;

    use crate::migrate::MIGRATIONS;
    use crate::{DB_FILE, Store};

    #[test]
    fn upgrading_v1_adds_tasks_and_keeps_agents() {
        let dir = std::env::temp_dir().join(format!("swarm tasks upgrade {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DB_FILE);
        {
            let store = Store::open_with(&path, &MIGRATIONS[..1]).unwrap();
            assert_eq!(store.schema_version().unwrap(), 1);
            // Insert with the v1 column set; `add_agent` expects the latest schema.
            store
                .conn
                .execute(
                    "INSERT INTO agents (id, display_name, provider, is_orchestrator,
                                         concurrency_cap, model, created_at_ms, updated_at_ms)
                     VALUES ('claude-1', 'claude-1', 'claude', 0, 1, NULL, 1, 1)",
                    [],
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.schema_version().unwrap(),
            crate::migrate::latest_version()
        );
        assert!(
            store
                .agent(&AgentId::new("claude-1").unwrap())
                .unwrap()
                .is_some()
        );
        assert!(store.tasks().unwrap().is_empty());
        assert!(dir.join("swarm.db.bak-v1").is_file());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod concurrency_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Regression: two processes moving their own tasks at once got "database is locked",
    /// because a deferred transaction that reads and then writes cannot wait for the lock.
    #[test]
    fn two_connections_moving_tasks_at_once_never_fail() {
        let path = std::env::temp_dir().join(format!("swarm concurrent {}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let setup = Store::open(&path).unwrap();
        let ids: Vec<TaskId> = (0..40)
            .map(|i| setup.add_task(&format!("task {i}")).unwrap().id)
            .collect();
        drop(setup);
        let halves: Vec<Vec<TaskId>> = ids.chunks(20).map(<[TaskId]>::to_vec).collect();
        let workers: Vec<_> = halves
            .into_iter()
            .map(|mine| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut store = Store::open(&path).unwrap();
                    for id in mine {
                        store.transition_task(id, TaskState::Running).unwrap();
                        store.add_event("dispatch", Some(id), None, "go").unwrap();
                        store.transition_task(id, TaskState::Reviewing).unwrap();
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(
            store
                .tasks()
                .unwrap()
                .iter()
                .all(|t| t.state() == &TaskState::Reviewing)
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
