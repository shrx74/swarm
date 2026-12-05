use rusqlite::{OptionalExtension, TransactionBehavior, params};
use swarm_core::{TaskId, TaskState, Timestamp};

use crate::migrate::ms_to_sql;
use crate::tasks::{id_to_sql, task_id, transition};
use crate::{Store, StoreError};

/// A candidate uses the regular task/run lifecycle and has its own attempt history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BestCandidate {
    pub task: TaskId,
    pub group: TaskId,
    pub checks: Option<String>,
    pub checked_head: Option<String>,
    pub selected: bool,
}

const COLUMNS: &str = "task_id, group_id, checks, checked_head, selected";

impl Store {
    /// Open the entire group in one transaction so a second dispatcher cannot create another set.
    pub fn start_best_group(
        &mut self,
        group: TaskId,
        count: usize,
    ) -> Result<Vec<TaskId>, StoreError> {
        if !(2..=4).contains(&count) {
            return Err(StoreError::InvalidValue(
                "best-of needs 2 to 4 candidates".into(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transition(&tx, group, TaskState::Running)?;
        let group_sql = id_to_sql(group)?;
        let now = ms_to_sql(Timestamp::now().0);
        let mut candidates = Vec::with_capacity(count);
        for _ in 0..count {
            tx.execute(
                "INSERT INTO tasks (prompt, state, created_at_ms, updated_at_ms, effort_tier)
                 SELECT prompt, 'queued', ?2, ?2, effort_tier FROM tasks WHERE id = ?1",
                params![group_sql, now],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO best_of_candidates (task_id, group_id) VALUES (?1, ?2)",
                params![id, group_sql],
            )?;
            candidates.push(task_id(id)?);
        }
        tx.commit()?;
        Ok(candidates)
    }

    /// Groups that can still advance or need their locks restored.
    pub fn open_best_groups(&self) -> Result<Vec<TaskId>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.group_id FROM best_of_candidates c JOIN tasks t ON t.id = c.group_id
             WHERE t.state IN ('running', 'reviewing', 'held') ORDER BY c.group_id",
        )?;
        stmt.query_map([], |row| row.get(0))?
            .map(|row| task_id(row?))
            .collect()
    }

    /// Look up a candidate by the task ID used for its worktree and attempt history.
    pub fn best_candidate(&self, id: TaskId) -> Result<Option<BestCandidate>, StoreError> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM best_of_candidates WHERE task_id = ?1"),
                [id_to_sql(id)?],
                read_candidate,
            )
            .optional()?
            .transpose()
    }

    /// Whether a task has candidate worktrees managed by the best-of lifecycle.
    pub fn is_best_group(&self, group: TaskId) -> Result<bool, StoreError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM best_of_candidates WHERE group_id = ?1)",
            [id_to_sql(group)?],
            |row| row.get(0),
        )?)
    }

    /// All candidates for a group, in assignment order.
    pub fn best_candidates(&self, group: TaskId) -> Result<Vec<BestCandidate>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM best_of_candidates WHERE group_id = ?1 ORDER BY task_id"
        ))?;
        stmt.query_map([id_to_sql(group)?], read_candidate)?
            .map(|row| row?)
            .collect()
    }

    /// Keep the verification result at its checked commit for selection and merge.
    pub fn pass_best_candidate(
        &self,
        candidate: TaskId,
        checks: &str,
        head: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE best_of_candidates SET checks = ?2, checked_head = ?3 WHERE task_id = ?1",
            params![id_to_sql(candidate)?, checks, head],
        )?;
        Ok(())
    }

    /// Select a verified candidate exactly once, using its task ID.
    pub fn select_best_candidate(
        &mut self,
        group: TaskId,
        candidate: TaskId,
        manual: bool,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE best_of_candidates SET selected = 1
             WHERE task_id = ?1 AND group_id = ?2 AND checks IS NOT NULL
               AND (SELECT state FROM tasks WHERE id = ?1) = 'reviewing'
               AND (SELECT state FROM tasks WHERE id = ?2) = ?3
               AND NOT EXISTS (
                   SELECT 1 FROM best_of_candidates WHERE group_id = ?2 AND selected = 1
               )",
            params![
                id_to_sql(candidate)?,
                id_to_sql(group)?,
                if manual { "held" } else { "running" }
            ],
        )?;
        if n == 0 {
            return Err(StoreError::InvalidValue(format!(
                "{candidate} cannot be picked for {group}; choose an eligible candidate from the current selection"
            )));
        }
        transition(&tx, group, TaskState::Reviewing)?;
        tx.commit()?;
        Ok(())
    }
}

fn read_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<BestCandidate, StoreError>> {
    let id = row.get(0)?;
    let group = row.get(1)?;
    let checks = row.get(2)?;
    let checked_head = row.get(3)?;
    let selected = row.get(4)?;
    Ok((|| {
        Ok(BestCandidate {
            task: task_id(id)?,
            group: task_id(group)?,
            checks,
            checked_head,
            selected,
        })
    })())
}
