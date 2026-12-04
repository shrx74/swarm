//! Per-run usage and exact per-agent totals.

use std::collections::BTreeMap;

use rusqlite::{Row, params};
use swarm_core::{AgentId, EffortTier, TaskId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Figures reported for one run. `None` means the provider did not report the figure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageRecord {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    /// Estimated cost in millionths of a US dollar.
    pub cost_usd_micros: Option<u64>,
}

/// One provider run and any usage figures it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub agent: AgentId,
    /// Unknown for runs recorded before effort tiers were introduced.
    pub tier: Option<EffortTier>,
    pub usage: UsageRecord,
}

/// Totals across an agent's recorded runs. Missing figures contribute zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentUsageTotals {
    /// Runs with at least one reported figure.
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// Estimated cost in millionths of a US dollar.
    pub cost_usd_micros: u64,
}

impl Store {
    /// Append figures for a run, skipping reports with no figures.
    pub fn record_usage(
        &self,
        task: TaskId,
        agent: &AgentId,
        usage: &UsageRecord,
    ) -> Result<(), StoreError> {
        if *usage == UsageRecord::default() {
            return Ok(());
        }
        self.record_run(task, agent, EffortTier::Standard, usage)
    }

    /// Append a provider run even when it reported no usage figures.
    pub fn record_run(
        &self,
        task: TaskId,
        agent: &AgentId,
        tier: EffortTier,
        usage: &UsageRecord,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO run_usage (task_id, agent_id, recorded_at_ms, input_tokens,
                                    output_tokens, cache_read_tokens, cost_usd_micros, effort_tier)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                to_sql("task id", task.0)?,
                agent.as_str(),
                ms_to_sql(Timestamp::now().0),
                usage
                    .input_tokens
                    .map(|v| to_sql("input tokens", v))
                    .transpose()?,
                usage
                    .output_tokens
                    .map(|v| to_sql("output tokens", v))
                    .transpose()?,
                usage
                    .cache_read_tokens
                    .map(|v| to_sql("cache read tokens", v))
                    .transpose()?,
                usage
                    .cost_usd_micros
                    .map(|v| to_sql("cost in USD micros", v))
                    .transpose()?,
                tier.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Provider runs for a task, oldest record first.
    pub fn runs_for_task(&self, task: TaskId) -> Result<Vec<RunRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cost_usd_micros, agent_id,
                    effort_tier FROM run_usage WHERE task_id = ?1 ORDER BY id",
        )?;
        let mut rows = stmt.query([to_sql("task id", task.0)?])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let agent = AgentId::new(row.get::<_, String>(4)?)
                .map_err(|_| StoreError::Corrupt("invalid agent id in run history".into()))?;
            let tier = row
                .get::<_, Option<String>>(5)?
                .map(|value| value.parse())
                .transpose()
                .map_err(|err| StoreError::Corrupt(format!("run of {task}: {err}")))?;
            records.push(RunRecord {
                agent,
                tier,
                usage: read_usage(row)?,
            });
        }
        Ok(records)
    }

    /// Figures for runs that reported usage, oldest run first.
    pub fn usage_for_task(&self, task: TaskId) -> Result<Vec<UsageRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cost_usd_micros
             FROM run_usage WHERE task_id = ?1
             AND coalesce(input_tokens, output_tokens, cache_read_tokens, cost_usd_micros) IS NOT NULL
             ORDER BY id",
        )?;
        Ok(stmt
            .query_map([to_sql("task id", task.0)?], read_usage)?
            .collect::<Result<_, _>>()?)
    }

    /// Totals for one agent, or zero if it has no recorded usage.
    pub fn agent_usage_totals(&self, agent: &AgentId) -> Result<AgentUsageTotals, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cost_usd_micros
             FROM run_usage WHERE agent_id = ?1",
        )?;
        let mut rows = stmt.query([agent.as_str()])?;
        let mut totals = AgentUsageTotals::default();
        while let Some(row) = rows.next()? {
            totals.add(read_usage(row)?)?;
        }
        Ok(totals)
    }

    /// Totals by agent id, including agents with no runs and historical agent ids.
    pub fn usage_totals_all(&self) -> Result<Vec<(AgentId, AgentUsageTotals)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cost_usd_micros, ids.agent_id
             FROM (SELECT id AS agent_id FROM agents UNION SELECT agent_id FROM run_usage) ids
             LEFT JOIN run_usage USING (agent_id)",
        )?;
        let mut rows = stmt.query([])?;
        let mut totals = BTreeMap::<_, AgentUsageTotals>::new();
        while let Some(row) = rows.next()? {
            let id = AgentId::new(row.get::<_, String>(4)?)
                .map_err(|_| StoreError::Corrupt("invalid agent id in usage totals".into()))?;
            totals.entry(id).or_default().add(read_usage(row)?)?;
        }
        Ok(totals.into_iter().collect())
    }
}

impl AgentUsageTotals {
    fn add(&mut self, usage: UsageRecord) -> Result<(), StoreError> {
        if usage == UsageRecord::default() {
            return Ok(());
        }
        // Accumulate as u64 so crossing SQLite's signed INTEGER limit stays exact.
        let sum = |total: u64, value: Option<u64>| {
            total.checked_add(value.unwrap_or_default()).ok_or_else(|| {
                StoreError::InvalidValue(
                    "agent usage total exceeds the unsigned 64-bit limit".into(),
                )
            })
        };
        self.runs = sum(self.runs, Some(1))?;
        self.input_tokens = sum(self.input_tokens, usage.input_tokens)?;
        self.output_tokens = sum(self.output_tokens, usage.output_tokens)?;
        self.cache_read_tokens = sum(self.cache_read_tokens, usage.cache_read_tokens)?;
        self.cost_usd_micros = sum(self.cost_usd_micros, usage.cost_usd_micros)?;
        Ok(())
    }
}

fn to_sql(field: &str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidValue(format!("{field} exceeds i64::MAX")))
}

fn read_usage(row: &Row<'_>) -> rusqlite::Result<UsageRecord> {
    let read = |column| {
        row.get::<_, Option<i64>>(column)?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
            })
            .transpose()
    };
    Ok(UsageRecord {
        input_tokens: read(0)?,
        output_tokens: read(1)?,
        cache_read_tokens: read(2)?,
        cost_usd_micros: read(3)?,
    })
}
