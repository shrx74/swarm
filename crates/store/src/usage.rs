//! Per-run usage, windowed totals, hourly buckets, and Antigravity quota snapshots.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsageTotals {
    /// Runs with at least one reported figure.
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// Estimated cost in millionths of a US dollar.
    pub cost_usd_micros: u64,
}

impl AgentUsageTotals {
    /// Input plus output tokens (cache reads are not added again).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Token and cost totals for one time window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd_micros: u64,
    pub runs: u64,
}

/// One chart bucket (typically one hour).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// Inclusive start of the bucket, unix milliseconds.
    pub start_ms: u64,
    /// Exclusive end of the bucket, unix milliseconds.
    pub end_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd_micros: u64,
    pub runs: u64,
}

/// One Antigravity quota bucket from `agy usage --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBucket {
    /// Provider bucket id when present (e.g. `pro-weekly`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Window label from agy (`weekly`, `5h`, ...).
    pub window: String,
    /// Remaining quota as a whole percent (0–100).
    pub remaining_percent: u8,
    /// When this bucket resets, if agy reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<Timestamp>,
}

/// Latest Antigravity quota snapshot persisted for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    /// When Swarm stored this snapshot.
    pub fetched_at: Timestamp,
    /// Tightest remaining fraction across buckets, in permille (0–1000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_permille: Option<u16>,
    /// Per-window buckets from `agy usage --json`.
    pub buckets: Vec<QuotaBucket>,
}

/// Aggregated tokens/cost for one task (dashboard cost table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskUsageSummary {
    /// Task id.
    pub task: TaskId,
    /// Prompt text (caller may truncate for display).
    pub prompt: String,
    /// Current task state name.
    pub state: String,
    /// Sum of input tokens across runs (missing figures count as 0).
    pub input_tokens: u64,
    /// Sum of output tokens across runs.
    pub output_tokens: u64,
    /// Sum of estimated cost micros across runs.
    pub cost_usd_micros: u64,
    /// Latest recorded effort tier, absent for historical usage without a tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

/// Length of the short usage window (5 hours).
pub const WINDOW_5H_MS: u64 = 5 * 60 * 60 * 1000;
/// Length of the day window (24 hours).
pub const WINDOW_24H_MS: u64 = 24 * 60 * 60 * 1000;
/// Length of the week window (7 days).
pub const WINDOW_7D_MS: u64 = 7 * WINDOW_24H_MS;
/// Bucket width for the 24-hour series (1 hour).
pub const BUCKET_1H_MS: u64 = 60 * 60 * 1000;

impl Store {
    /// Append figures for a run, skipping reports with no figures.
    pub fn record_usage(
        &self,
        task: TaskId,
        agent: &AgentId,
        usage: &UsageRecord,
    ) -> Result<(), StoreError> {
        self.record_usage_at(task, agent, usage, Timestamp::now())
    }

    /// Append figures for a run at an explicit time (tests and backfills).
    pub fn record_usage_at(
        &self,
        task: TaskId,
        agent: &AgentId,
        usage: &UsageRecord,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        if *usage == UsageRecord::default() {
            return Ok(());
        }
        self.record_run_at(task, agent, EffortTier::Standard, usage, at)
    }

    /// Append a provider run even when it reported no usage figures.
    pub fn record_run(
        &self,
        task: TaskId,
        agent: &AgentId,
        tier: EffortTier,
        usage: &UsageRecord,
    ) -> Result<(), StoreError> {
        self.record_run_at(task, agent, tier, usage, Timestamp::now())
    }

    /// [`Store::record_run`] at an explicit time (tests and backfills).
    pub fn record_run_at(
        &self,
        task: TaskId,
        agent: &AgentId,
        tier: EffortTier,
        usage: &UsageRecord,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.insert_run(task, agent, tier, usage, at, None)
    }

    /// Record usage for a specific provider attempt.
    pub fn record_attempt_usage(
        &self,
        attempt: crate::AttemptId,
        task: TaskId,
        agent: &AgentId,
        tier: EffortTier,
        usage: &UsageRecord,
    ) -> Result<(), StoreError> {
        self.insert_run(task, agent, tier, usage, Timestamp::now(), Some(attempt))
    }

    fn insert_run(
        &self,
        task: TaskId,
        agent: &AgentId,
        tier: EffortTier,
        usage: &UsageRecord,
        at: Timestamp,
        attempt: Option<crate::AttemptId>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO run_usage (task_id, agent_id, recorded_at_ms, input_tokens,
                                    output_tokens, cache_read_tokens, cost_usd_micros, effort_tier, attempt_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                to_sql("task id", task.0)?,
                agent.as_str(),
                ms_to_sql(at.0),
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
                attempt.map(|id| id.0),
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

    /// Sum of an agent's usage with `recorded_at_ms` in `[since, until]` (inclusive).
    pub fn agent_usage_window(
        &self,
        agent: &AgentId,
        since: Timestamp,
        until: Timestamp,
    ) -> Result<WindowUsage, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cost_usd_micros
             FROM run_usage
             WHERE agent_id = ?1 AND recorded_at_ms >= ?2 AND recorded_at_ms <= ?3",
        )?;
        let mut rows = stmt.query(params![
            agent.as_str(),
            ms_to_sql(since.0),
            ms_to_sql(until.0)
        ])?;
        let mut totals = AgentUsageTotals::default();
        while let Some(row) = rows.next()? {
            totals.add(read_usage(row)?)?;
        }
        Ok(WindowUsage {
            input_tokens: totals.input_tokens,
            output_tokens: totals.output_tokens,
            total_tokens: totals.total_tokens(),
            cost_usd_micros: totals.cost_usd_micros,
            runs: totals.runs,
        })
    }

    /// Fixed-width buckets covering `[since, until)`. A record exactly at `until` is counted in
    /// the last bucket. Empty buckets are included so charts have a continuous series.
    /// `bucket_ms` must be greater than zero.
    pub fn agent_usage_buckets(
        &self,
        agent: &AgentId,
        since: Timestamp,
        until: Timestamp,
        bucket_ms: u64,
    ) -> Result<Vec<UsageBucket>, StoreError> {
        if bucket_ms == 0 {
            return Err(StoreError::InvalidValue(
                "usage bucket width must be greater than zero".into(),
            ));
        }
        if until.0 <= since.0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT recorded_at_ms, input_tokens, output_tokens, cache_read_tokens, cost_usd_micros
             FROM run_usage
             WHERE agent_id = ?1 AND recorded_at_ms >= ?2 AND recorded_at_ms <= ?3
             ORDER BY recorded_at_ms",
        )?;
        let mut rows = stmt.query(params![
            agent.as_str(),
            ms_to_sql(since.0),
            ms_to_sql(until.0)
        ])?;

        let mut buckets = Vec::new();
        let mut start = since.0;
        while start < until.0 {
            let end = start.saturating_add(bucket_ms).min(until.0);
            buckets.push(UsageBucket {
                start_ms: start,
                end_ms: end,
                ..UsageBucket::default()
            });
            start = end;
        }
        let last = buckets.len().saturating_sub(1);

        while let Some(row) = rows.next()? {
            let at = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
            let usage = read_usage_from(row, 1)?;
            let index = if at >= until.0 {
                last
            } else {
                at.saturating_sub(since.0)
                    .checked_div(bucket_ms)
                    .and_then(|i| usize::try_from(i).ok())
                    .unwrap_or(last)
                    .min(last)
            };
            let Some(bucket) = buckets.get_mut(index) else {
                continue;
            };
            add_to_bucket(bucket, &usage)?;
        }
        Ok(buckets)
    }

    /// Persist the latest Antigravity quota snapshot for an agent.
    pub fn set_quota_snapshot(
        &self,
        agent: &AgentId,
        snapshot: &QuotaSnapshot,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(snapshot).map_err(|e| {
            StoreError::InvalidValue(format!("could not serialise quota snapshot: {e}"))
        })?;
        let n = self.conn.execute(
            "UPDATE agents SET quota_snapshot_json = ?1, quota_snapshot_at_ms = ?2,
                               updated_at_ms = ?2
             WHERE id = ?3",
            params![json, ms_to_sql(snapshot.fetched_at.0), agent.as_str()],
        )?;
        if n == 0 {
            return Err(StoreError::AgentNotFound(agent.as_str().to_owned()));
        }
        Ok(())
    }

    /// Most recent tasks that have at least one usage row, newest task id first.
    ///
    /// The tier is the latest known effort tier from the task's recorded runs.
    pub fn recent_task_usage(&self, limit: usize) -> Result<Vec<TaskUsageSummary>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.prompt, t.state,
                    COALESCE(SUM(u.input_tokens), 0),
                    COALESCE(SUM(u.output_tokens), 0),
                    COALESCE(SUM(u.cost_usd_micros), 0),
                    (SELECT coalesce(r.effort_tier, a.tier)
                     FROM run_usage r LEFT JOIN run_attempts a ON a.id = r.attempt_id
                     WHERE r.task_id = t.id AND coalesce(r.effort_tier, a.tier) IS NOT NULL
                     ORDER BY r.id DESC LIMIT 1)
             FROM tasks t
             INNER JOIN run_usage u ON u.task_id = t.id
             GROUP BY t.id
             ORDER BY t.id DESC
             LIMIT ?1",
        )?;
        let mut rows = stmt.query([limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let task_id = u64::try_from(row.get::<_, i64>(0)?).map_err(|_| {
                StoreError::Corrupt("task id in recent usage is out of range".into())
            })?;
            let input = unsigned_sum(row.get(3)?)?;
            let output = unsigned_sum(row.get(4)?)?;
            let cost = unsigned_sum(row.get(5)?)?;
            out.push(TaskUsageSummary {
                task: TaskId(task_id),
                prompt: row.get(1)?,
                state: row.get(2)?,
                input_tokens: input,
                output_tokens: output,
                cost_usd_micros: cost,
                tier: row.get(6)?,
            });
        }
        Ok(out)
    }

    /// The latest stored Antigravity quota snapshot, if any.
    pub fn quota_snapshot(&self, agent: &AgentId) -> Result<Option<QuotaSnapshot>, StoreError> {
        let row: Option<(Option<String>, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT quota_snapshot_json, quota_snapshot_at_ms FROM agents WHERE id = ?1",
                [agent.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((Some(json), Some(at))) = row else {
            return Ok(None);
        };
        if json.is_empty() {
            return Ok(None);
        }
        let mut snapshot: QuotaSnapshot = serde_json::from_str(&json).map_err(|e| {
            StoreError::Corrupt(format!(
                "agent {:?}: invalid quota snapshot: {e}",
                agent.as_str()
            ))
        })?;
        snapshot.fetched_at = Timestamp(u64::try_from(at).unwrap_or(0));
        Ok(Some(snapshot))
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

fn add_to_bucket(bucket: &mut UsageBucket, usage: &UsageRecord) -> Result<(), StoreError> {
    let mut totals = AgentUsageTotals {
        runs: bucket.runs,
        input_tokens: bucket.input_tokens,
        output_tokens: bucket.output_tokens,
        cache_read_tokens: 0,
        cost_usd_micros: bucket.cost_usd_micros,
    };
    totals.add(usage.clone())?;
    bucket.runs = totals.runs;
    bucket.input_tokens = totals.input_tokens;
    bucket.output_tokens = totals.output_tokens;
    bucket.total_tokens = totals.total_tokens();
    bucket.cost_usd_micros = totals.cost_usd_micros;
    Ok(())
}

fn to_sql(field: &str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidValue(format!("{field} exceeds i64::MAX")))
}

fn unsigned_sum(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value)
        .map_err(|_| StoreError::Corrupt("usage sum is negative or out of unsigned range".into()))
}

fn read_usage(row: &Row<'_>) -> rusqlite::Result<UsageRecord> {
    read_usage_from(row, 0)
}

fn read_usage_from(row: &Row<'_>, start: usize) -> rusqlite::Result<UsageRecord> {
    let read = |column: usize| {
        row.get::<_, Option<i64>>(column)?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
            })
            .transpose()
    };
    Ok(UsageRecord {
        input_tokens: read(start)?,
        output_tokens: read(start + 1)?,
        cache_read_tokens: read(start + 2)?,
        cost_usd_micros: read(start + 3)?,
    })
}
