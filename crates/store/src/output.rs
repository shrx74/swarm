//! Failure output kept on a task, and cancel requests from other processes.
//!
//! When a run times out, is cancelled or fails, the engine keeps a capped tail of what the
//! agent printed on the task ([`Store::set_task_output`]). A cancel request
//! ([`Store::request_cancel`]) is a flag the process running the task polls; that process then
//! cancels its token, which kills the agent's whole process tree.

use rusqlite::{OptionalExtension, params};
use swarm_core::{TaskId, TaskState, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Longest failure output kept on a task, in characters. The newest output is kept.
pub const MAX_TASK_OUTPUT_CHARS: usize = 8_000;

impl Store {
    /// Keep `text` as the task's last output, replacing any earlier one. Only the last
    /// [`MAX_TASK_OUTPUT_CHARS`] characters are stored; NUL characters become spaces.
    pub fn set_task_output(&self, task: TaskId, text: &str) -> Result<(), StoreError> {
        let text = tail(text, MAX_TASK_OUTPUT_CHARS);
        let n = self.conn.execute(
            "UPDATE tasks SET last_output = ?1 WHERE id = ?2",
            params![text, id_to_sql(task)?],
        )?;
        if n == 0 {
            return Err(StoreError::TaskNotFound(task));
        }
        Ok(())
    }

    /// The task's last kept output, if any.
    pub fn task_output(&self, task: TaskId) -> Result<Option<String>, StoreError> {
        let row: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT last_output FROM tasks WHERE id = ?1",
                [id_to_sql(task)?],
                |r| r.get(0),
            )
            .optional()?;
        row.ok_or(StoreError::TaskNotFound(task))
    }

    /// Ask whoever is running `task` to stop it. Only a [`TaskState::Running`] task can be
    /// asked; returns `false` when a request was already pending.
    pub fn request_cancel(&self, task: TaskId) -> Result<bool, StoreError> {
        let record = self.task(task)?.ok_or(StoreError::TaskNotFound(task))?;
        if record.state() != &TaskState::Running {
            return Err(StoreError::InvalidValue(format!(
                "task {task} is {}, not running",
                record.state().name()
            )));
        }
        let n = self.conn.execute(
            "UPDATE tasks SET cancel_requested_at_ms = ?1
             WHERE id = ?2 AND state = 'running' AND cancel_requested_at_ms IS NULL",
            params![ms_to_sql(Timestamp::now().0), id_to_sql(task)?],
        )?;
        Ok(n == 1)
    }

    /// Whether a cancel has been requested for `task`.
    pub fn cancel_requested(&self, task: TaskId) -> Result<bool, StoreError> {
        let row: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT cancel_requested_at_ms FROM tasks WHERE id = ?1",
                [id_to_sql(task)?],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.ok_or(StoreError::TaskNotFound(task))?.is_some())
    }
}

/// The last `max` characters of `text`, NULs replaced, with a leading `…` when cut.
fn tail(text: &str, max: usize) -> String {
    let text = text.replace('\0', " ");
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let mut short = String::from("…");
    short.extend(text.chars().skip(count - max.saturating_sub(1)));
    short
}

fn id_to_sql(id: TaskId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::Corrupt(format!("task {id} is out of range")))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn output_is_capped_to_its_newest_part() {
        let store = Store::open_in_memory().unwrap();
        let task = store.add_task("t").unwrap();
        assert_eq!(store.task_output(task.id).unwrap(), None);
        let long = format!("{}END", "x".repeat(MAX_TASK_OUTPUT_CHARS * 2));
        store.set_task_output(task.id, &long).unwrap();
        let kept = store.task_output(task.id).unwrap().unwrap();
        assert_eq!(kept.chars().count(), MAX_TASK_OUTPUT_CHARS);
        assert!(kept.starts_with('…') && kept.ends_with("END"));
        store.set_task_output(task.id, "a\0b").unwrap();
        assert_eq!(store.task_output(task.id).unwrap().as_deref(), Some("a b"));
    }

    #[test]
    fn missing_tasks_are_reported() {
        let store = Store::open_in_memory().unwrap();
        assert!(matches!(
            store.set_task_output(TaskId(9), "x"),
            Err(StoreError::TaskNotFound(_))
        ));
        assert!(matches!(
            store.task_output(TaskId(9)),
            Err(StoreError::TaskNotFound(_))
        ));
        assert!(matches!(
            store.cancel_requested(TaskId(9)),
            Err(StoreError::TaskNotFound(_))
        ));
    }

    #[test]
    fn only_running_tasks_can_be_asked_to_stop() {
        let mut store = Store::open_in_memory().unwrap();
        let task = store.add_task("t").unwrap();
        assert!(store.request_cancel(task.id).is_err());
        assert!(!store.cancel_requested(task.id).unwrap());
        store.transition_task(task.id, TaskState::Running).unwrap();
        assert!(store.request_cancel(task.id).unwrap());
        assert!(!store.request_cancel(task.id).unwrap());
        assert!(store.cancel_requested(task.id).unwrap());
    }

    #[test]
    fn tail_keeps_short_text() {
        assert_eq!(tail("abc", 3), "abc");
        assert_eq!(tail("abcd", 3), "…cd");
    }
}
