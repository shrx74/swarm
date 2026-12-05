//! Check pass rates per agent and task type.

use rusqlite::params;
use swarm_core::{AgentId, Timestamp};

use crate::attempts::SCORED_WORKERS;
use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Check pass rate for one agent on one task type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassRate {
    /// Agent that ran the attempts.
    pub agent: AgentId,
    /// Task type derived from the subtask's `owns` globs, or `"any"` for simple tasks.
    pub task_type: String,
    /// Completed attempts that reached checks and passed.
    pub passed: u32,
    /// Total completed attempts (passed + failed; rate-limited and cancelled runs excluded).
    pub total: u32,
}

/// Classify a task by the first two non-glob path segments of its first `owns` glob.
///
/// Stops at the first segment containing a glob character (`*?[{`). Returns `"any"` when `owns`
/// is empty or the first segment itself is a glob (or empty).
pub fn task_type_of(owns: &[String]) -> String {
    let Some(first) = owns.first() else {
        return "any".to_owned();
    };
    let segments: Vec<&str> = first
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .take_while(|seg| !is_glob_segment(seg))
        .take(2)
        .collect();
    if segments.is_empty() {
        "any".to_owned()
    } else {
        segments.join("/")
    }
}

fn is_glob_segment(segment: &str) -> bool {
    segment.contains(['*', '?', '[', '{'])
}

impl Store {
    /// Compute per-agent, per-task-type worker pass rates for attempts starting since the cutoff.
    pub fn pass_rates(&self, since: Timestamp) -> Result<Vec<PassRate>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT agent_id, task_type, sum(outcome = 'passed'), count(*)
             FROM run_attempts WHERE started_at_ms >= ?1 AND {SCORED_WORKERS}
             GROUP BY agent_id, task_type ORDER BY agent_id, task_type"
        ))?;
        let mut rows = stmt.query(params![ms_to_sql(since.0)])?;
        let mut rates = Vec::new();
        while let Some(row) = rows.next()? {
            let agent: String = row.get(0)?;
            rates.push(PassRate {
                agent: AgentId::new(agent).map_err(|err| StoreError::Corrupt(err.to_string()))?,
                task_type: row.get(1)?,
                passed: row.get(2)?,
                total: row.get(3)?,
            });
        }
        Ok(rates)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{RunOutcome, RunRole, UsageRecord};
    use swarm_core::EffortTier;

    #[test]
    fn rates_use_only_scored_worker_attempts() {
        let store = Store::open_in_memory().unwrap();
        let agent = AgentId::new("worker").unwrap();
        let task = store.add_task("work").unwrap().id;
        for (i, outcome) in [
            RunOutcome::Passed,
            RunOutcome::FailedChecks,
            RunOutcome::Rejected,
            RunOutcome::RunFailed,
            RunOutcome::Held,
            RunOutcome::TimedOut,
            RunOutcome::RateLimited,
            RunOutcome::Cancelled,
            RunOutcome::Running,
        ]
        .into_iter()
        .enumerate()
        {
            let start = Timestamp(i as u64 + 1);
            let attempt = store
                .start_attempt(
                    task,
                    &agent,
                    RunRole::Worker,
                    EffortTier::Heavy,
                    "src/server",
                    start,
                )
                .unwrap();
            if outcome != RunOutcome::Running {
                store
                    .finish_attempt(attempt, outcome, Timestamp(10))
                    .unwrap();
            }
            if outcome == RunOutcome::Passed {
                store
                    .record_attempt_usage(
                        attempt,
                        task,
                        &agent,
                        EffortTier::Heavy,
                        &UsageRecord {
                            input_tokens: Some(40),
                            output_tokens: Some(2),
                            ..UsageRecord::default()
                        },
                    )
                    .unwrap();
            }
        }
        let review = store
            .start_attempt(
                task,
                &agent,
                RunRole::Review,
                EffortTier::Heavy,
                "src/server",
                Timestamp(2),
            )
            .unwrap();
        store
            .finish_attempt(review, RunOutcome::Passed, Timestamp(10))
            .unwrap();
        assert_eq!(
            store.pass_rates(Timestamp(1)).unwrap(),
            vec![PassRate {
                agent: agent.clone(),
                task_type: "src/server".into(),
                passed: 1,
                total: 6,
            }]
        );
        assert_eq!(
            store.pass_rates(Timestamp(2)).unwrap(),
            vec![PassRate {
                agent,
                task_type: "src/server".into(),
                passed: 0,
                total: 5,
            }]
        );
        assert_eq!(
            store
                .usage_by_tier()
                .unwrap()
                .into_iter()
                .find(|row| row.tier == EffortTier::Heavy),
            Some(crate::TierUsage {
                tier: EffortTier::Heavy,
                attempts: 10,
                worker_passed: 1,
                worker_total: 6,
                tokens: 42
            })
        );
    }

    #[test]
    fn task_type_uses_at_most_two_literal_segments() {
        assert_eq!(task_type_of(&[r"src\server\shop/**".into()]), "src/server");
        assert_eq!(task_type_of(&["src/**".into()]), "src");
        assert_eq!(task_type_of(&["**".into()]), "any");
        assert_eq!(task_type_of(&[]), "any");
    }
}
