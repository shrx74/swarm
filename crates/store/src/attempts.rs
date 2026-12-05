use rusqlite::{Row, params};
use serde::Serialize;
use swarm_core::{AgentId, EffortTier, TaskId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::tasks::id_to_sql;
use crate::{Store, StoreError};

// Keep the database spelling and its decoder together.
macro_rules! run_enum {
    ($(#[$doc:meta])* $name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }

            fn decode(value: &str) -> Result<Self, StoreError> {
                match value {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(StoreError::Corrupt(format!("unknown {} {value:?}", stringify!($name)))),
                }
            }
        }
    };
}

run_enum! {
    /// Purpose of a provider call.
    RunRole { Worker => "worker", Triage => "triage", Plan => "plan", Review => "review" }
}

run_enum! {
    /// Outcome of a provider attempt, including verification for workers.
    RunOutcome {
        Running => "running",
        Passed => "passed",
        FailedChecks => "failed_checks",
        Rejected => "rejected",
        RunFailed => "run_failed",
        Held => "held",
        RateLimited => "rate_limited",
        Cancelled => "cancelled",
        TimedOut => "timed_out",
    }
}

/// Identifier for an individual provider attempt and its associated usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptId(pub i64);

/// A provider attempt, numbered within its task and role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunAttempt {
    pub id: AttemptId,
    pub task: TaskId,
    pub agent: AgentId,
    pub role: RunRole,
    pub tier: EffortTier,
    pub attempt: u32,
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub outcome: RunOutcome,
    pub task_type: String,
}

/// Provider attempts and tokens by tier. Pass rates use eligible worker attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TierUsage {
    pub tier: EffortTier,
    pub attempts: u64,
    pub worker_passed: u64,
    pub worker_total: u64,
    pub tokens: u64,
}

pub(crate) const SCORED_WORKERS: &str = "role = 'worker' AND outcome IN
    ('passed', 'failed_checks', 'rejected', 'run_failed', 'held', 'timed_out')";

const COLUMNS: &str =
    "id, task_id, agent_id, role, tier, attempt, started_at_ms, ended_at_ms, outcome, task_type";

impl Store {
    /// Open an attempt right before launching its provider.
    pub fn start_attempt(
        &self,
        task: TaskId,
        agent: &AgentId,
        role: RunRole,
        tier: EffortTier,
        task_type: &str,
        at: Timestamp,
    ) -> Result<AttemptId, StoreError> {
        let id = self.conn.query_row(
            "INSERT INTO run_attempts
                (task_id, agent_id, role, tier, attempt, started_at_ms, outcome, task_type)
             SELECT ?1, ?2, ?3, ?4, coalesce(max(attempt), 0) + 1, ?5, 'running', ?6
             FROM run_attempts WHERE task_id = ?1 AND role = ?3 RETURNING id",
            params![
                id_to_sql(task)?,
                agent.as_str(),
                role.as_str(),
                tier.as_str(),
                ms_to_sql(at.0),
                task_type
            ],
            |row| row.get(0),
        )?;
        Ok(AttemptId(id))
    }

    /// Finish an open attempt. Repeated notifications preserve its first terminal result.
    pub fn finish_attempt(
        &self,
        id: AttemptId,
        outcome: RunOutcome,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE run_attempts SET outcome = ?2, ended_at_ms = max(started_at_ms, ?3)
             WHERE id = ?1 AND outcome = 'running'",
            params![id.0, outcome.as_str(), ms_to_sql(at.0)],
        )?;
        Ok(())
    }

    /// Finish the current worker attempt at the verification gate. Legacy tasks may have no row.
    pub fn finish_worker_attempt(
        &self,
        task: TaskId,
        outcome: RunOutcome,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE run_attempts SET outcome = ?2, ended_at_ms = max(started_at_ms, ?3)
             WHERE outcome = 'running' AND id = (
                SELECT id FROM run_attempts WHERE task_id = ?1 AND role = 'worker'
                ORDER BY attempt DESC LIMIT 1
             )",
            params![
                id_to_sql(task)?,
                outcome.as_str(),
                ms_to_sql(Timestamp::now().0)
            ],
        )?;
        Ok(())
    }

    /// The latest worker outcome, if the task has a typed history.
    pub fn worker_outcome(&self, task: TaskId) -> Result<Option<RunOutcome>, StoreError> {
        use rusqlite::OptionalExtension;

        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT outcome FROM run_attempts WHERE task_id = ?1 AND role = 'worker'
             ORDER BY attempt DESC LIMIT 1",
                [id_to_sql(task)?],
                |row| row.get(0),
            )
            .optional()?;
        value.as_deref().map(RunOutcome::decode).transpose()
    }

    /// A new base can invalidate checks that previously passed.
    pub fn fail_rebased_attempt(&self, task: TaskId) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE run_attempts SET outcome = 'failed_checks'
             WHERE outcome = 'passed' AND id = (
                SELECT id FROM run_attempts WHERE task_id = ?1 AND role = 'worker'
                ORDER BY attempt DESC LIMIT 1
             )",
            [id_to_sql(task)?],
        )?;
        Ok(())
    }

    pub fn attempts_for_task(&self, task: TaskId) -> Result<Vec<RunAttempt>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM run_attempts
             WHERE task_id = ?1 OR task_id IN (
                 SELECT task_id FROM best_of_candidates WHERE group_id = ?1
             )
             ORDER BY id"
        ))?;
        let mut rows = stmt.query([id_to_sql(task)?])?;
        let mut attempts = Vec::new();
        while let Some(row) = rows.next()? {
            attempts.push(decode_attempt(row)?);
        }
        Ok(attempts)
    }

    /// Attempts overlapping the requested window, including open attempts.
    pub fn attempts_between(
        &self,
        agent: &AgentId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<Vec<RunAttempt>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM run_attempts
             WHERE agent_id = ?1 AND started_at_ms <= ?3
               AND (ended_at_ms IS NULL OR ended_at_ms >= ?2)
             ORDER BY started_at_ms, id"
        ))?;
        let mut rows = stmt.query(params![agent.as_str(), ms_to_sql(from.0), ms_to_sql(to.0)])?;
        let mut attempts = Vec::new();
        while let Some(row) = rows.next()? {
            attempts.push(decode_attempt(row)?);
        }
        Ok(attempts)
    }

    /// Summarize all typed attempts and their usage, with worker-only pass rates.
    pub fn usage_by_tier(&self) -> Result<Vec<TierUsage>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT count(*), coalesce(sum(role = 'worker' AND outcome = 'passed'), 0),
                    coalesce(sum({SCORED_WORKERS}), 0),
                    coalesce(sum(coalesce(input_tokens, 0)), 0),
                    coalesce(sum(coalesce(output_tokens, 0)), 0)
             FROM run_attempts LEFT JOIN run_usage ON run_usage.attempt_id = run_attempts.id
             WHERE tier = ?1"
        ))?;
        EffortTier::ALL
            .into_iter()
            .map(|tier| {
                Ok(stmt.query_row([tier.as_str()], |row| {
                    let input = unsigned(3, row.get(3)?)?;
                    let output = unsigned(4, row.get(4)?)?;
                    Ok(TierUsage {
                        tier,
                        attempts: unsigned(0, row.get(0)?)?,
                        worker_passed: unsigned(1, row.get(1)?)?,
                        worker_total: unsigned(2, row.get(2)?)?,
                        tokens: input.saturating_add(output),
                    })
                })?)
            })
            .collect()
    }
}

fn decode_attempt(row: &Row<'_>) -> Result<RunAttempt, StoreError> {
    let agent: String = row.get(2)?;
    let tier: String = row.get(4)?;
    Ok(RunAttempt {
        id: AttemptId(row.get(0)?),
        task: TaskId(unsigned(1, row.get(1)?)?),
        agent: AgentId::new(agent).map_err(|err| StoreError::Corrupt(err.to_string()))?,
        role: RunRole::decode(&row.get::<_, String>(3)?)?,
        tier: tier
            .parse::<EffortTier>()
            .map_err(|err| StoreError::Corrupt(err.to_string()))?,
        attempt: row.get(5)?,
        started_at: Timestamp(unsigned(6, row.get(6)?)?),
        ended_at: row
            .get::<_, Option<i64>>(7)?
            .map(|at| unsigned(7, at).map(Timestamp))
            .transpose()?,
        outcome: RunOutcome::decode(&row.get::<_, String>(8)?)?,
        task_type: row.get(9)?,
    })
}

fn unsigned(column: usize, value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
