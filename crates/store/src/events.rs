//! The append-only event log.

use rusqlite::{OptionalExtension, Row, params};
use swarm_core::{AgentId, TaskId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Longest event message stored, in characters. Longer text is cut.
pub const MAX_EVENT_MESSAGE_CHARS: usize = 2_000;

/// One row in the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRecord {
    /// Row id.
    pub id: i64,
    /// When it was written.
    pub at: Timestamp,
    /// Short kind (`dispatch`, `tool`, `finished`, ...).
    pub kind: String,
    /// Task it belongs to, if any.
    pub task_id: Option<TaskId>,
    /// Agent it belongs to, if any.
    pub agent_id: Option<AgentId>,
    /// What happened. Never contains a token Swarm extracted; it is still agent output, so
    /// callers must not add secrets of their own.
    pub message: String,
}

impl Store {
    /// Append an event. `kind` is a short lowercase word. A long message is cut.
    pub fn add_event(
        &self,
        kind: &str,
        task_id: Option<TaskId>,
        agent_id: Option<&AgentId>,
        message: &str,
    ) -> Result<EventRecord, StoreError> {
        self.add_event_at(kind, task_id, agent_id, message, Timestamp::now())
    }

    /// Append an event at an explicit time (timeline tests and backfills).
    pub fn add_event_at(
        &self,
        kind: &str,
        task_id: Option<TaskId>,
        agent_id: Option<&AgentId>,
        message: &str,
        at: Timestamp,
    ) -> Result<EventRecord, StoreError> {
        let kind = clean_kind(kind)?;
        let message = clip_message(message);
        let task_sql = match task_id {
            Some(id) => Some(id_to_sql(id)?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO events (at_ms, kind, task_id, agent_id, message)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                ms_to_sql(at.0),
                kind,
                task_sql,
                agent_id.map(AgentId::as_str),
                message
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.event(id)?
            .ok_or_else(|| StoreError::Corrupt(format!("event {id} disappeared after insert")))
    }

    /// Events for one task, oldest first.
    pub fn events_for_task(&self, task_id: TaskId) -> Result<Vec<EventRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at_ms, kind, task_id, agent_id, message
             FROM events WHERE task_id = ?1 ORDER BY id",
        )?;
        let raws = stmt
            .query_map([id_to_sql(task_id)?], read_event)?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter().map(RawEvent::into_record).collect()
    }

    /// Events with `at_ms` in `[since, until]` (inclusive), oldest first.
    pub fn events_between(
        &self,
        since: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<EventRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at_ms, kind, task_id, agent_id, message
             FROM events
             WHERE at_ms >= ?1 AND at_ms <= ?2
             ORDER BY at_ms, id",
        )?;
        let raws = stmt
            .query_map(params![ms_to_sql(since.0), ms_to_sql(until.0)], read_event)?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter().map(RawEvent::into_record).collect()
    }

    fn event(&self, id: i64) -> Result<Option<EventRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, at_ms, kind, task_id, agent_id, message FROM events WHERE id = ?1",
                [id],
                read_event,
            )
            .optional()?;
        row.map(RawEvent::into_record).transpose()
    }
}

struct RawEvent {
    id: i64,
    at_ms: i64,
    kind: String,
    task_id: Option<i64>,
    agent_id: Option<String>,
    message: String,
}

fn read_event(row: &Row<'_>) -> rusqlite::Result<RawEvent> {
    Ok(RawEvent {
        id: row.get(0)?,
        at_ms: row.get(1)?,
        kind: row.get(2)?,
        task_id: row.get(3)?,
        agent_id: row.get(4)?,
        message: row.get(5)?,
    })
}

impl RawEvent {
    fn into_record(self) -> Result<EventRecord, StoreError> {
        let task_id = match self.task_id {
            Some(id) => Some(task_id_of(id)?),
            None => None,
        };
        let agent_id = match self.agent_id {
            Some(id) => Some(
                AgentId::new(id.clone())
                    .map_err(|_| StoreError::Corrupt(format!("event {}: bad agent id", self.id)))?,
            ),
            None => None,
        };
        let at = u64::try_from(self.at_ms).map(Timestamp).map_err(|_| {
            StoreError::Corrupt(format!("event {}: timestamp is out of range", self.id))
        })?;
        Ok(EventRecord {
            id: self.id,
            at,
            kind: self.kind,
            task_id,
            agent_id,
            message: self.message,
        })
    }
}

fn clean_kind(kind: &str) -> Result<&str, StoreError> {
    let ok = (1..=32).contains(&kind.len())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && kind.starts_with(|c: char| c.is_ascii_lowercase());
    if ok {
        Ok(kind)
    } else {
        Err(StoreError::InvalidValue(format!(
            "event kind {kind:?} must be a short lowercase word"
        )))
    }
}

fn clip_message(message: &str) -> String {
    let message = message.replace('\0', " ");
    if message.chars().count() <= MAX_EVENT_MESSAGE_CHARS {
        return message;
    }
    let mut short: String = message
        .chars()
        .take(MAX_EVENT_MESSAGE_CHARS.saturating_sub(1))
        .collect();
    short.push('…');
    short
}

fn id_to_sql(id: TaskId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::Corrupt(format!("task {id} is out of range")))
}

fn task_id_of(id: i64) -> Result<TaskId, StoreError> {
    u64::try_from(id)
        .map(TaskId)
        .map_err(|_| StoreError::Corrupt(format!("task id {id} is out of range")))
}
