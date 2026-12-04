//! Triage decisions and planned subtasks (migration 7).
//!
//! A multi task's plan is stored as child tasks of the task that was planned. Each child keeps
//! its subtask in `spec_json` (versioned), with the plan's subtask ids already turned into task
//! ids so the scheduler can check dependencies directly.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use swarm_core::{EffortTier, Plan, Subtask, TaskId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Version of [`SubtaskSpec`] as written to `spec_json`.
pub const SUBTASK_SPEC_VERSION: u32 = 1;

/// How a submitted task is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageKind {
    /// One worker, no plan.
    Simple,
    /// Planned into subtasks.
    Multi,
}

impl TriageKind {
    /// Stable name stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Multi => "multi",
        }
    }

    fn parse(text: &str) -> Result<Self, StoreError> {
        match text {
            "simple" => Ok(Self::Simple),
            "multi" => Ok(Self::Multi),
            other => Err(StoreError::Corrupt(format!("unknown triage {other:?}"))),
        }
    }
}

/// One planned subtask, as stored on its child task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtaskSpec {
    /// Format version ([`SUBTASK_SPEC_VERSION`]).
    pub version: u32,
    /// The task that was planned.
    pub parent: TaskId,
    /// The subtask's id inside the plan (`s1`).
    pub key: String,
    /// Short summary.
    pub title: String,
    /// Paths it may change.
    pub owns: Vec<String>,
    /// Paths it reads for context.
    pub reads: Vec<String>,
    /// Exclusive resources.
    pub resources: Vec<String>,
    /// Sibling tasks that must merge first.
    pub depends_on: Vec<TaskId>,
    /// Only this agent may run it.
    pub preferred_agent: Option<String>,
    /// What review checks.
    pub acceptance: Vec<String>,
}

impl Store {
    /// Record how `id` will be handled.
    pub fn set_task_triage(
        &self,
        id: TaskId,
        triage: TriageKind,
        tier: EffortTier,
    ) -> Result<(), StoreError> {
        let n = self.conn.execute(
            "UPDATE tasks SET triage = ?1, effort_tier = ?2, updated_at_ms = ?3 WHERE id = ?4",
            params![
                triage.as_str(),
                tier.as_str(),
                ms_to_sql(Timestamp::now().0),
                id_to_sql(id)?
            ],
        )?;
        if n == 0 {
            return Err(StoreError::TaskNotFound(id));
        }
        Ok(())
    }

    /// The effort selected for a task. Untriaged and legacy tasks default to Standard.
    pub fn task_tier(&self, id: TaskId) -> Result<EffortTier, StoreError> {
        Ok(self.selected_task_tier(id)?.unwrap_or_default())
    }

    /// The tier explicitly selected for this task, if there is one.
    pub fn selected_task_tier(&self, id: TaskId) -> Result<Option<EffortTier>, StoreError> {
        let tier: Option<String> = self
            .conn
            .query_row(
                "SELECT effort_tier FROM tasks WHERE id = ?1",
                [id_to_sql(id)?],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::TaskNotFound(id))?;
        tier.map(|tier| {
            tier.parse()
                .map_err(|err| StoreError::Corrupt(format!("task {id}: {err}")))
        })
        .transpose()
    }

    /// Store the effort for a previously triaged task or planned subtask from an older database.
    pub fn set_task_tier(&self, id: TaskId, tier: EffortTier) -> Result<(), StoreError> {
        let n = self.conn.execute(
            "UPDATE tasks SET effort_tier = ?1 WHERE id = ?2",
            params![tier.as_str(), id_to_sql(id)?],
        )?;
        if n == 0 {
            return Err(StoreError::TaskNotFound(id));
        }
        Ok(())
    }

    /// How `id` will be handled, if decided.
    pub fn task_triage(&self, id: TaskId) -> Result<Option<TriageKind>, StoreError> {
        let raw: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT triage FROM tasks WHERE id = ?1",
                [id_to_sql(id)?],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            None => Err(StoreError::TaskNotFound(id)),
            Some(None) => Ok(None),
            Some(Some(text)) => TriageKind::parse(&text).map(Some),
        }
    }

    /// The task `id` was planned from, if it is a subtask.
    pub fn task_parent(&self, id: TaskId) -> Result<Option<TaskId>, StoreError> {
        let raw: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT parent_id FROM tasks WHERE id = ?1",
                [id_to_sql(id)?],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            None => Err(StoreError::TaskNotFound(id)),
            Some(parent) => parent.map(task_id_of).transpose(),
        }
    }

    /// Subtasks of `parent`, in plan order.
    pub fn children(&self, parent: TaskId) -> Result<Vec<TaskId>, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id FROM tasks WHERE parent_id = ?1 ORDER BY id")?;
        let ids = stmt
            .query_map([id_to_sql(parent)?], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter().map(task_id_of).collect()
    }

    /// The stored subtask of `id`, if it is one.
    pub fn subtask_spec(&self, id: TaskId) -> Result<Option<SubtaskSpec>, StoreError> {
        let raw: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT spec_json FROM tasks WHERE id = ?1",
                [id_to_sql(id)?],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Err(StoreError::TaskNotFound(id));
        };
        let Some(json) = raw else {
            return Ok(None);
        };
        let spec: SubtaskSpec = serde_json::from_str(&json)
            .map_err(|e| StoreError::Corrupt(format!("subtask of {id}: {e}")))?;
        if spec.version != SUBTASK_SPEC_VERSION {
            return Err(StoreError::Corrupt(format!(
                "subtask of {id} has format version {}, this build reads {SUBTASK_SPEC_VERSION}",
                spec.version
            )));
        }
        Ok(Some(spec))
    }

    /// Store a validated plan for `parent` as queued child tasks, in one transaction, and
    /// return their ids in plan order. Plan subtask ids in `depends_on` become task ids.
    pub fn add_subtasks(&mut self, parent: TaskId, plan: &Plan) -> Result<Vec<TaskId>, StoreError> {
        let tier = self.task_tier(parent)?;
        self.add_subtasks_with_tiers(parent, plan, |_| tier)
    }

    /// Store a plan and each child's effort selection together.
    pub fn add_subtasks_with_tiers(
        &mut self,
        parent: TaskId,
        plan: &Plan,
        mut tier_for: impl FnMut(&Subtask) -> EffortTier,
    ) -> Result<Vec<TaskId>, StoreError> {
        let parent_sql = id_to_sql(parent)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row("SELECT id FROM tasks WHERE id = ?1", [parent_sql], |r| {
                r.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Err(StoreError::TaskNotFound(parent));
        }
        let already: i64 = tx.query_row(
            "SELECT count(*) FROM tasks WHERE parent_id = ?1",
            [parent_sql],
            |r| r.get(0),
        )?;
        if already > 0 {
            return Err(StoreError::Corrupt(format!(
                "{parent} already has subtasks"
            )));
        }
        let now = ms_to_sql(Timestamp::now().0);
        let mut ids: Vec<(String, TaskId)> = Vec::with_capacity(plan.subtasks.len());
        for sub in &plan.subtasks {
            let depends_on = sub
                .depends_on
                .iter()
                .map(|key| {
                    ids.iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, id)| *id)
                        .ok_or_else(|| {
                            StoreError::Corrupt(format!(
                                "subtask {} depends on {key}, which is not earlier in the plan",
                                sub.id
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let spec = SubtaskSpec {
                version: SUBTASK_SPEC_VERSION,
                parent,
                key: sub.id.clone(),
                title: sub.title.clone(),
                owns: sub.owns.clone(),
                reads: sub.reads.clone(),
                resources: sub.resources.clone(),
                depends_on,
                preferred_agent: sub.preferred_agent.clone(),
                acceptance: sub.acceptance.clone(),
            };
            let json =
                serde_json::to_string(&spec).map_err(|e| StoreError::Corrupt(e.to_string()))?;
            let prompt = sub.prompt.trim();
            if prompt.is_empty() {
                return Err(StoreError::Corrupt(format!(
                    "subtask {} has no prompt",
                    sub.id
                )));
            }
            tx.execute(
                "INSERT INTO tasks (prompt, state, reason, created_at_ms, updated_at_ms,
                                    parent_id, spec_json, effort_tier)
                 VALUES (?1, 'queued', NULL, ?2, ?2, ?3, ?4, ?5)",
                params![prompt, now, parent_sql, json, tier_for(sub).as_str()],
            )?;
            ids.push((sub.id.clone(), task_id_of(tx.last_insert_rowid())?));
        }
        tx.commit()?;
        Ok(ids.into_iter().map(|(_, id)| id).collect())
    }
}

fn id_to_sql(id: TaskId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::Corrupt(format!("task {id} is out of range")))
}

fn task_id_of(id: i64) -> Result<TaskId, StoreError> {
    u64::try_from(id)
        .map(TaskId)
        .map_err(|_| StoreError::Corrupt(format!("task id {id} is out of range")))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn plan() -> Plan {
        swarm_core::parse_plan(
            r#"{"kind":"multi","subtasks":[
              {"id":"types","title":"Types","prompt":"Add types","owns":["src/shared/T.luau"],
               "acceptance":["ok"]},
              {"id":"server","title":"Server","prompt":"Server side","owns":["src/server/**"],
               "resources":["studio"],"depends_on":["types"],"acceptance":["validated"]}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn triage_round_trips() {
        let store = Store::open_in_memory().unwrap();
        let t = store.add_task("shop").unwrap().id;
        assert_eq!(store.task_triage(t).unwrap(), None);
        store
            .set_task_triage(t, TriageKind::Multi, EffortTier::Light)
            .unwrap();
        assert_eq!(store.task_triage(t).unwrap(), Some(TriageKind::Multi));
        assert_eq!(store.task_tier(t).unwrap(), EffortTier::Light);
        assert!(matches!(
            store.set_task_triage(TaskId(99), TriageKind::Simple, EffortTier::Standard),
            Err(StoreError::TaskNotFound(_))
        ));
    }

    #[test]
    fn subtasks_are_children_with_task_id_dependencies() {
        let mut store = Store::open_in_memory().unwrap();
        let parent = store.add_task("shop").unwrap().id;
        let ids = store.add_subtasks(parent, &plan()).unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(store.children(parent).unwrap(), ids);
        assert_eq!(store.task_parent(ids[1]).unwrap(), Some(parent));
        assert_eq!(store.task_parent(parent).unwrap(), None);
        let spec = store.subtask_spec(ids[1]).unwrap().unwrap();
        assert_eq!(spec.key, "server");
        assert_eq!(spec.depends_on, [ids[0]]);
        assert_eq!(spec.resources, ["studio"]);
        assert_eq!(store.task(ids[1]).unwrap().unwrap().prompt, "Server side");
        assert_eq!(store.subtask_spec(parent).unwrap(), None);
        // A plan is stored once.
        assert!(store.add_subtasks(parent, &plan()).is_err());
        assert_eq!(store.children(parent).unwrap().len(), 2);
    }

    #[test]
    fn a_future_spec_version_is_refused() {
        let mut store = Store::open_in_memory().unwrap();
        let parent = store.add_task("shop").unwrap().id;
        let ids = store.add_subtasks(parent, &plan()).unwrap();
        store
            .conn
            .execute(
                "UPDATE tasks SET spec_json = replace(spec_json, '\"version\":1', '\"version\":9')",
                [],
            )
            .unwrap();
        assert!(matches!(
            store.subtask_spec(ids[0]),
            Err(StoreError::Corrupt(_))
        ));
    }
}
