//! Check pass rates per agent and task type (M12.3).
//!
//! Computed on demand from the append-only `events` table and `tasks.spec_json`, so no extra
//! schema migration is needed.

use std::collections::BTreeMap;

use swarm_core::{AgentId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::plans::{SUBTASK_SPEC_VERSION, SubtaskSpec};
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
    /// Compute per-agent, per-task-type check pass rates from recorded run events at or after
    /// `since`.
    ///
    /// # Pass/fail signal
    ///
    /// Each worker attempt begins at a `dispatch` or `retry` event with an `agent_id` and runs
    /// until the next `dispatch`/`retry` on that task (or the end of its event log):
    ///
    /// - **Passed**: the attempt reached verification and logged `review` `"approved: ..."`
    ///   (runner path) or `checks` containing `"passed"` without `"failed"` (direct merge-queue
    ///   path), with no later check/review/hold failure in the same attempt (for example a
    ///   post-rebase check failure).
    /// - **Failed**: the attempt logged `review` `"rejected: ..."`, `checks` containing
    ///   `"failed"`, `run_failed`, `ownership`, `safety`, `hold`, `finished` starting with
    ///   `"failed:"` or `"timed out"`, `error` starting with `"check failed:"`, or was followed
    ///   by a `retry` event on the same task.
    /// - **Excluded** (counted in neither `passed` nor `total`): rate-limited runs (`finished`
    ///   `"rate limited"`, `retry_refund`, or `requeue` after a `rate_limit` on the same agent),
    ///   cancelled runs (`cancel`, `finished` `"cancelled"`), and in-progress runs that have not
    ///   reached an outcome yet.
    ///
    /// Task type comes from the subtask's `spec_json` `owns` via [`task_type_of`], or `"any"`
    /// for simple tasks.
    pub fn pass_rates(&self, since: Timestamp) -> Result<Vec<PassRate>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT e.task_id, e.at_ms, e.kind, e.agent_id, e.message, t.spec_json
             FROM events e
             JOIN tasks t ON t.id = e.task_id
             WHERE e.task_id IN (
                 SELECT DISTINCT task_id
                 FROM events
                 WHERE task_id IS NOT NULL
                   AND kind IN ('dispatch', 'retry')
                   AND at_ms >= ?1
             )
             AND e.kind IN (
                 'dispatch', 'retry', 'review', 'checks',
                 'run_failed', 'ownership', 'safety', 'hold',
                 'finished', 'error', 'cancel', 'rate_limit',
                 'requeue', 'retry_refund'
             )
             ORDER BY e.task_id, e.id",
        )?;
        let mut rows = stmt.query([ms_to_sql(since.0)])?;
        let mut totals: BTreeMap<(AgentId, String), (u32, u32)> = BTreeMap::new();
        let mut current_task: Option<(i64, String)> = None;
        let mut attempt: Option<Attempt> = None;

        while let Some(row) = rows.next()? {
            let task_id: i64 = row.get(0)?;
            let at_ms: i64 = row.get(1)?;
            let kind: String = row.get(2)?;
            let agent_raw: Option<String> = row.get(3)?;
            let message: String = row.get(4)?;
            let spec_json: Option<String> = row.get(5)?;

            let at = u64::try_from(at_ms)
                .map(Timestamp)
                .map_err(|_| StoreError::Corrupt(format!("event timestamp {at_ms} is negative")))?;
            let agent = agent_raw
                .map(|id| {
                    AgentId::new(id.clone()).map_err(|_| {
                        StoreError::Corrupt(format!("task {task_id}: bad agent id {id:?}"))
                    })
                })
                .transpose()?;

            if current_task.as_ref().map(|(id, _)| *id) != Some(task_id) {
                if let Some((_, ref task_type)) = current_task {
                    finish_attempt(&mut attempt, task_type, since, false, &mut totals);
                }
                let task_type = task_type_from_spec(task_id, spec_json.as_deref())?;
                current_task = Some((task_id, task_type));
            }

            match kind.as_str() {
                "dispatch" | "retry" => {
                    let is_retry = kind == "retry";
                    if let Some((_, ref task_type)) = current_task {
                        finish_attempt(&mut attempt, task_type, since, is_retry, &mut totals);
                    }
                    attempt = agent.map(|agent| Attempt::new(agent, at));
                }
                _ => {
                    if let Some(current) = attempt.as_mut() {
                        current.observe(&kind, agent.as_ref(), &message);
                    }
                }
            }
        }

        if let Some((_, ref task_type)) = current_task {
            finish_attempt(&mut attempt, task_type, since, false, &mut totals);
        }

        Ok(totals
            .into_iter()
            .map(|((agent, task_type), (passed, total))| PassRate {
                agent,
                task_type,
                passed,
                total,
            })
            .collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Pending,
    Passed,
    Failed,
    Excluded,
}

struct Attempt {
    agent: AgentId,
    started_at: Timestamp,
    outcome: Outcome,
    saw_agent_rate_limit: bool,
}

impl Attempt {
    fn new(agent: AgentId, started_at: Timestamp) -> Self {
        Self {
            agent,
            started_at,
            outcome: Outcome::Pending,
            saw_agent_rate_limit: false,
        }
    }

    fn observe(&mut self, kind: &str, agent: Option<&AgentId>, message: &str) {
        if self.outcome == Outcome::Excluded {
            return;
        }
        match kind {
            "cancel" | "retry_refund" => {
                if self.outcome == Outcome::Pending {
                    self.outcome = Outcome::Excluded;
                }
            }
            "rate_limit" if agent == Some(&self.agent) => {
                self.saw_agent_rate_limit = true;
            }
            "requeue" if self.saw_agent_rate_limit && self.outcome == Outcome::Pending => {
                self.outcome = Outcome::Excluded;
            }
            "finished" => {
                if message.starts_with("cancelled") || message.starts_with("rate limited") {
                    if self.outcome == Outcome::Pending {
                        self.outcome = Outcome::Excluded;
                    }
                } else if message.starts_with("failed:") || message.starts_with("timed out") {
                    self.outcome = Outcome::Failed;
                }
            }
            "review" => {
                if message.starts_with("approved:") {
                    if self.outcome == Outcome::Pending {
                        self.outcome = Outcome::Passed;
                    }
                } else if message.starts_with("rejected:") {
                    self.outcome = Outcome::Failed;
                }
            }
            "checks" => {
                if message.contains("failed") {
                    self.outcome = Outcome::Failed;
                } else if message.contains("passed") && self.outcome == Outcome::Pending {
                    self.outcome = Outcome::Passed;
                }
            }
            "run_failed" | "ownership" | "safety" | "hold" => {
                self.outcome = Outcome::Failed;
            }
            "error" if message.starts_with("check failed:") => {
                self.outcome = Outcome::Failed;
            }
            _ => {}
        }
    }
}

fn finish_attempt(
    slot: &mut Option<Attempt>,
    task_type: &str,
    since: Timestamp,
    followed_by_retry: bool,
    totals: &mut BTreeMap<(AgentId, String), (u32, u32)>,
) {
    let Some(attempt) = slot.take() else {
        return;
    };
    if attempt.started_at < since {
        return;
    }
    let passed = match attempt.outcome {
        Outcome::Excluded => return,
        Outcome::Passed if !followed_by_retry => true,
        Outcome::Passed | Outcome::Failed => false,
        Outcome::Pending if followed_by_retry => false,
        Outcome::Pending => return,
    };
    let entry = totals
        .entry((attempt.agent, task_type.to_owned()))
        .or_insert((0, 0));
    if passed {
        entry.0 = entry.0.saturating_add(1);
    }
    entry.1 = entry.1.saturating_add(1);
}

fn task_type_from_spec(task_id: i64, spec_json: Option<&str>) -> Result<String, StoreError> {
    let Some(json) = spec_json else {
        return Ok("any".to_owned());
    };
    let spec: SubtaskSpec = serde_json::from_str(json)
        .map_err(|e| StoreError::Corrupt(format!("subtask of t{task_id}: {e}")))?;
    if spec.version != SUBTASK_SPEC_VERSION {
        return Err(StoreError::Corrupt(format!(
            "subtask of t{task_id} has format version {}, this build reads {SUBTASK_SPEC_VERSION}",
            spec.version
        )));
    }
    Ok(task_type_of(&spec.owns))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use swarm_core::{ProviderKind, parse_plan};

    use super::*;
    use crate::NewAgent;

    fn owns(globs: &[&str]) -> Vec<String> {
        globs.iter().map(|g| (*g).to_owned()).collect()
    }

    #[test]
    fn task_type_of_extracts_first_two_non_glob_segments() {
        assert_eq!(task_type_of(&owns(&["src/server/Shop/**"])), "src/server");
        assert_eq!(task_type_of(&owns(&["src/client/**"])), "src/client");
        assert_eq!(task_type_of(&owns(&["**"])), "any");
        assert_eq!(task_type_of(&owns(&[])), "any");
        assert_eq!(task_type_of(&owns(&[""])), "any");
        assert_eq!(task_type_of(&owns(&["src/**"])), "src");
        assert_eq!(task_type_of(&owns(&["src/a.luau"])), "src/a.luau");
        assert_eq!(task_type_of(&owns(&["README.md"])), "README.md");
        assert_eq!(task_type_of(&owns(&["src/s?rver/Shop/**"])), "src");
        assert_eq!(task_type_of(&owns(&["src/[ab]/Shop/**"])), "src");
        assert_eq!(task_type_of(&owns(&["src/{a,b}/Shop/**"])), "src");
        assert_eq!(task_type_of(&owns(&["*.luau"])), "any");
        assert_eq!(
            task_type_of(&owns(&["src\\server\\Shop\\**"])),
            "src/server"
        );
        assert_eq!(task_type_of(&owns(&["./src/server/Shop/**"])), "src/server");
        assert_eq!(
            task_type_of(&owns(&["src/server/Shop/**", "src/client/**"])),
            "src/server"
        );
    }

    #[test]
    fn pass_rates_counts_passed_and_failed_attempts_by_agent_and_task_type() {
        let mut store = Store::open_in_memory().unwrap();
        let claude = AgentId::new("claude-1").unwrap();
        let codex = AgentId::new("codex-1").unwrap();
        store
            .add_agent(NewAgent::new(claude.clone(), ProviderKind::Claude))
            .unwrap();
        store
            .add_agent(NewAgent::new(codex.clone(), ProviderKind::Codex))
            .unwrap();

        let parent = store.add_task("shop feature").unwrap().id;
        let plan = parse_plan(
            r#"{"kind":"multi","subtasks":[
              {"id":"s1","title":"Shop server","prompt":"Server","owns":["src/server/Shop/**"],
               "acceptance":["ok"]},
              {"id":"s2","title":"Shop retry","prompt":"Server 2","owns":["src/server/Inv/**"],
               "acceptance":["ok"]},
              {"id":"s3","title":"Shop client","prompt":"Client","owns":["src/client/**"],
               "acceptance":["ok"]}
            ]}"#,
        )
        .unwrap();
        let subs = store.add_subtasks(parent, &plan).unwrap();
        let simple = store.add_task("quick fix").unwrap().id;

        // s1 (src/server) on claude: passes on first try -> 1/1.
        store
            .add_event(
                "dispatch",
                Some(subs[0]),
                Some(&claude),
                "started on claude-1",
            )
            .unwrap();
        store
            .add_event("review", Some(subs[0]), None, "approved: 2 check(s) passed")
            .unwrap();

        // s2 (src/server) on claude: fails review, retries, then passes -> +1 passed, +2 total.
        store
            .add_event(
                "dispatch",
                Some(subs[1]),
                Some(&claude),
                "started on claude-1",
            )
            .unwrap();
        store
            .add_event(
                "review",
                Some(subs[1]),
                None,
                "rejected: check failed: selene (exit 1); sending it back (retry 1 of 2)",
            )
            .unwrap();
        store
            .add_event(
                "retry",
                Some(subs[1]),
                Some(&claude),
                "attempt 2 on claude-1",
            )
            .unwrap();
        store
            .add_event("review", Some(subs[1]), None, "approved: 2 check(s) passed")
            .unwrap();

        // s3 (src/client) on codex: direct merge-queue checks pass -> 1/1.
        store
            .add_event(
                "dispatch",
                Some(subs[2]),
                Some(&codex),
                "started on codex-1",
            )
            .unwrap();
        store
            .add_event("checks", Some(subs[2]), Some(&codex), "2 check(s) passed")
            .unwrap();

        // simple ("any") on codex: fails ownership -> 0/1.
        store
            .add_event("dispatch", Some(simple), Some(&codex), "started on codex-1")
            .unwrap();
        store
            .add_event(
                "ownership",
                Some(simple),
                Some(&codex),
                "changed files outside owns",
            )
            .unwrap();

        let rates = store.pass_rates(Timestamp(0)).unwrap();
        assert_eq!(
            rates,
            vec![
                PassRate {
                    agent: claude,
                    task_type: "src/server".to_owned(),
                    passed: 2,
                    total: 3,
                },
                PassRate {
                    agent: codex.clone(),
                    task_type: "any".to_owned(),
                    passed: 0,
                    total: 1,
                },
                PassRate {
                    agent: codex,
                    task_type: "src/client".to_owned(),
                    passed: 1,
                    total: 1,
                },
            ]
        );
    }

    #[test]
    fn pass_rates_counts_rebased_check_failure_as_not_passed() {
        let store = Store::open_in_memory().unwrap();
        let agent = AgentId::new("claude-1").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Claude))
            .unwrap();
        let task = store.add_task("rebase failure").unwrap().id;

        store
            .add_event("dispatch", Some(task), Some(&agent), "started")
            .unwrap();
        store
            .add_event("review", Some(task), None, "approved: 2 check(s) passed")
            .unwrap();
        store
            .add_event(
                "checks",
                Some(task),
                Some(&agent),
                "checks failed after rebasing onto the latest main: selene",
            )
            .unwrap();
        store
            .add_event(
                "review",
                Some(task),
                None,
                "rejected: checks failed after rebasing; sending it back (retry 1 of 2)",
            )
            .unwrap();
        store
            .add_event("retry", Some(task), Some(&agent), "attempt 2")
            .unwrap();
        store
            .add_event("review", Some(task), None, "approved: 2 check(s) passed")
            .unwrap();

        assert_eq!(
            store.pass_rates(Timestamp(0)).unwrap(),
            vec![PassRate {
                agent,
                task_type: "any".to_owned(),
                passed: 1,
                total: 2,
            }]
        );
    }

    #[test]
    fn pass_rates_excludes_rate_limited_cancelled_and_in_progress_runs() {
        let store = Store::open_in_memory().unwrap();
        let a = AgentId::new("a").unwrap();
        let b = AgentId::new("b").unwrap();
        store
            .add_agent(NewAgent::new(a.clone(), ProviderKind::Claude))
            .unwrap();
        store
            .add_agent(NewAgent::new(b.clone(), ProviderKind::Codex))
            .unwrap();

        // Rate-limited on `a`, requeued, then passed on `b`.
        let limited = store.add_task("rate limited").unwrap().id;
        store
            .add_event("dispatch", Some(limited), Some(&a), "started on a")
            .unwrap();
        store
            .add_event("finished", Some(limited), Some(&a), "rate limited")
            .unwrap();
        store
            .add_event(
                "rate_limit",
                Some(limited),
                Some(&a),
                "a hit its usage limit",
            )
            .unwrap();
        store
            .add_event("requeue", Some(limited), Some(&a), "removed branch")
            .unwrap();
        store
            .add_event("dispatch", Some(limited), Some(&b), "started on b")
            .unwrap();
        store
            .add_event("review", Some(limited), None, "approved: 1 check(s) passed")
            .unwrap();

        // Cancelled on `a`.
        let cancelled = store.add_task("cancelled").unwrap().id;
        store
            .add_event("dispatch", Some(cancelled), Some(&a), "started on a")
            .unwrap();
        store
            .add_event("cancel", Some(cancelled), Some(&a), "cancel requested")
            .unwrap();
        store
            .add_event("finished", Some(cancelled), Some(&a), "cancelled")
            .unwrap();

        // Still running on `a`.
        let running = store.add_task("running").unwrap().id;
        store
            .add_event("dispatch", Some(running), Some(&a), "started on a")
            .unwrap();

        assert_eq!(
            store.pass_rates(Timestamp(0)).unwrap(),
            vec![PassRate {
                agent: b,
                task_type: "any".to_owned(),
                passed: 1,
                total: 1,
            }]
        );
    }

    #[test]
    fn pass_rates_respects_since_timestamp() {
        let store = Store::open_in_memory().unwrap();
        let agent = AgentId::new("claude-1").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Claude))
            .unwrap();
        let task = store.add_task("simple").unwrap().id;
        let dispatch = store
            .add_event("dispatch", Some(task), Some(&agent), "started")
            .unwrap();
        store
            .add_event("review", Some(task), None, "approved: 1 check(s) passed")
            .unwrap();

        assert_eq!(store.pass_rates(dispatch.at).unwrap().len(), 1);
        assert!(
            store
                .pass_rates(Timestamp(dispatch.at.0.saturating_add(1)))
                .unwrap()
                .is_empty()
        );
    }
}
