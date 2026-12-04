//! Read-only projections for the live board.

use std::collections::BTreeMap;

use swarm_core::{AgentId, ProviderKind, TaskId, Timestamp};

use crate::{AgentUsageTotals, EventRecord, Store, StoreError};

/// The tasks, agents, and recent events observed in one SQLite read transaction.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BoardSnapshot {
    /// All tasks, oldest submission first.
    pub tasks: Vec<BoardTask>,
    /// All currently registered agents.
    pub agents: Vec<BoardAgent>,
    /// Recent events across all tasks and agents, newest first.
    pub events: Vec<EventRecord>,
}

/// A task and its current or last recorded assignment.
#[derive(Debug, PartialEq, Eq)]
pub struct BoardTask {
    pub id: TaskId,
    pub state: String,
    pub reason: Option<String>,
    pub prompt: String,
    pub agent_id: Option<AgentId>,
    pub branch: Option<String>,
    pub updated_at: Timestamp,
}

/// An agent's capacity, active tasks, and historical usage.
#[derive(Debug, PartialEq, Eq)]
pub struct BoardAgent {
    pub id: AgentId,
    pub display_name: String,
    pub provider: ProviderKind,
    pub is_orchestrator: bool,
    pub concurrency_cap: u8,
    pub running: usize,
    pub usage: AgentUsageTotals,
}

impl Store {
    /// Read one consistent board frame. WAL lets other connections continue writing.
    pub fn board_snapshot(&self, recent_events: usize) -> Result<BoardSnapshot, StoreError> {
        // This connection is already owned by the store. Its read helpers join this transaction.
        let tx = self.conn.unchecked_transaction()?;
        let tasks = {
            let mut stmt = tx.prepare_cached(
                "SELECT t.id, t.state, t.reason, t.prompt, r.agent_id, r.branch, t.updated_at_ms
                 FROM tasks t LEFT JOIN task_runs r ON r.task_id = t.id ORDER BY t.id",
            )?;
            let mut rows = stmt.query([])?;
            let mut tasks = Vec::new();
            while let Some(row) = rows.next()? {
                let prompt: String = row.get(3)?;
                tasks.push(BoardTask {
                    id: TaskId(unsigned(row.get(0)?)?),
                    state: row.get(1)?,
                    reason: row.get(2)?,
                    prompt: prompt.split_whitespace().collect::<Vec<_>>().join(" "),
                    agent_id: agent_id(row.get(4)?)?,
                    branch: row.get(5)?,
                    updated_at: Timestamp(unsigned(row.get(6)?)?),
                });
            }
            tasks
        };

        let mut running = BTreeMap::new();
        for task in tasks.iter().filter(|task| task.state == "running") {
            if let Some(id) = &task.agent_id {
                *running.entry(id).or_insert(0) += 1;
            }
        }
        let mut usage: BTreeMap<_, _> = self.usage_totals_all()?.into_iter().collect();
        let agents = self
            .agents()?
            .into_iter()
            .map(|agent| BoardAgent {
                running: running.get(&agent.id).copied().unwrap_or_default(),
                usage: usage.remove(&agent.id).unwrap_or_default(),
                id: agent.id,
                display_name: agent.display_name,
                provider: agent.provider,
                is_orchestrator: agent.is_orchestrator,
                concurrency_cap: agent.concurrency_cap,
            })
            .collect();

        let events = {
            let mut stmt = tx.prepare_cached(
                "SELECT id, at_ms, kind, task_id, agent_id, message
                 FROM events ORDER BY id DESC LIMIT ?1",
            )?;
            let limit = i64::try_from(recent_events).unwrap_or(i64::MAX);
            let mut rows = stmt.query([limit])?;
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                events.push(EventRecord {
                    id: row.get(0)?,
                    at: Timestamp(unsigned(row.get(1)?)?),
                    kind: row.get(2)?,
                    task_id: row
                        .get::<_, Option<i64>>(3)?
                        .map(unsigned)
                        .transpose()?
                        .map(TaskId),
                    agent_id: agent_id(row.get(4)?)?,
                    message: row.get(5)?,
                });
            }
            events
        };
        tx.commit()?;
        Ok(BoardSnapshot {
            tasks,
            agents,
            events,
        })
    }
}

fn unsigned(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value)
        .map_err(|_| StoreError::Corrupt("negative task id or timestamp in board snapshot".into()))
}

fn agent_id(value: Option<String>) -> Result<Option<AgentId>, StoreError> {
    value
        .map(|id| AgentId::new(id).map_err(|err| StoreError::Corrupt(err.to_string())))
        .transpose()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use swarm_core::TaskState;

    use super::*;
    use crate::{NewAgent, TaskRun, UsageRecord};

    #[test]
    fn snapshot_includes_all_states_and_agents_but_only_recent_events() {
        let mut store = Store::open_in_memory().unwrap();
        let id = AgentId::new("worker").unwrap();
        let mut agent = NewAgent::new(id.clone(), ProviderKind::Codex);
        agent.display_name = "Worker One".into();
        agent.concurrency_cap = 2;
        store.add_agent(agent).unwrap();
        store.set_orchestrator(Some(&id)).unwrap();
        let idle = AgentId::new("idle").unwrap();
        store
            .add_agent(NewAgent::new(idle.clone(), ProviderKind::Claude))
            .unwrap();

        let queued = store.add_task("queued\r\nnext line").unwrap().id;
        let running = store.add_task("running").unwrap().id;
        let held = store.add_task("held").unwrap().id;
        for task in [running, held] {
            store.transition_task(task, TaskState::Running).unwrap();
            store
                .set_task_run(&TaskRun {
                    task,
                    agent: id.clone(),
                    branch: format!("swarm/{task}"),
                    worktree: std::env::temp_dir().join(task.to_string()),
                    session_id: None,
                })
                .unwrap();
        }
        store
            .transition_task(
                held,
                TaskState::Held {
                    reason: "ownership conflict".into(),
                },
            )
            .unwrap();
        store
            .record_usage(
                running,
                &id,
                &UsageRecord {
                    input_tokens: Some(10),
                    output_tokens: Some(20),
                    cache_read_tokens: Some(5),
                    cost_usd_micros: Some(1_234),
                },
            )
            .unwrap();
        store
            .add_event("submit", Some(queued), None, "old")
            .unwrap();
        let dispatch = store
            .add_event("dispatch", Some(running), Some(&id), "working")
            .unwrap();
        let latest = store.add_event("status", None, None, "global").unwrap();

        let board = store.board_snapshot(2).unwrap();
        assert_eq!(board.tasks.len(), 3);
        assert_eq!(board.tasks[0].state, "queued");
        assert_eq!(board.tasks[0].prompt, "queued next line");
        assert_eq!(board.tasks[0].agent_id, None);
        assert_eq!(board.tasks[0].branch, None);
        assert_eq!(board.tasks[1].state, "running");
        assert_eq!(board.tasks[1].agent_id.as_ref(), Some(&id));
        assert_eq!(board.tasks[1].branch, Some(format!("swarm/{running}")));
        assert_eq!(board.tasks[2].state, "held");
        assert_eq!(board.tasks[2].reason.as_deref(), Some("ownership conflict"));
        assert_eq!(board.tasks[2].agent_id.as_ref(), Some(&id));
        assert_eq!(board.agents.len(), 2);
        let worker = board.agents.iter().find(|agent| agent.id == id).unwrap();
        assert_eq!(worker.display_name, "Worker One");
        assert_eq!(worker.provider, ProviderKind::Codex);
        assert!(worker.is_orchestrator);
        assert_eq!((worker.running, worker.concurrency_cap), (1, 2));
        assert_eq!(worker.usage, store.agent_usage_totals(&id).unwrap());
        let idle = board.agents.iter().find(|agent| agent.id == idle).unwrap();
        assert_eq!(idle.running, 0);
        assert_eq!(idle.usage, AgentUsageTotals::default());
        assert_eq!(board.events.len(), 2);
        assert_eq!(board.events[0].id, latest.id);
        assert_eq!(board.events[0].task_id, None);
        assert_eq!(board.events[1].id, dispatch.id);
        assert_eq!(board.events[1].task_id, Some(running));
        assert!(store.board_snapshot(0).unwrap().events.is_empty());
    }

    #[test]
    fn repeated_snapshots_on_an_open_connection_see_committed_writes() {
        let path = std::env::temp_dir().join(format!("swarm board {}.db", std::process::id()));
        let reader = Store::open(&path).unwrap();
        let writer = Store::open(&path).unwrap();
        let tx = writer.conn.unchecked_transaction().unwrap();
        let task = writer.add_task("queued in another connection").unwrap();
        assert!(reader.board_snapshot(10).unwrap().tasks.is_empty());
        tx.commit().unwrap();
        let board = reader.board_snapshot(10).unwrap();
        assert_eq!(board.tasks.len(), 1);
        assert_eq!(board.tasks[0].id, task.id);
        drop((reader, writer));
        std::fs::remove_file(path).unwrap();
    }
}
