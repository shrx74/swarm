//! Agent-lane timeline for the dashboard (M10.4).
//!
//! Built from provider attempts and persisted rate-limit intervals off the UI thread.

use serde::{Deserialize, Serialize};
use swarm_core::{AgentId, TaskId, Timestamp};
use swarm_store::{RunOutcome, Store, StoreError};

/// Default look-back when the UI opens the Timeline tab.
pub const DEFAULT_TIMELINE_HOURS: u64 = 6;
/// Milliseconds in one hour (for `since = now - hours`).
pub const HOUR_MS: u64 = 60 * 60 * 1000;

/// Full timeline payload for [`crate::Event::Timeline`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineView {
    /// One lane per registered agent (oldest agent first).
    pub lanes: Vec<TimelineLane>,
    /// Inclusive window start.
    pub from: Timestamp,
    /// Inclusive window end (usually "now" when built).
    pub to: Timestamp,
}

/// One agent's row on the timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineLane {
    /// Agent id.
    pub agent: AgentId,
    /// Display name.
    pub display_name: String,
    /// Bars in this window (may overlap when concurrency > 1).
    pub bars: Vec<TimelineBar>,
}

/// One coloured bar on a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineBar {
    /// Task the bar belongs to (None for agent-level rate-limit pauses without a task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    /// Short title (task prompt) for hover / click.
    pub title: String,
    /// Bar start (unix ms).
    pub start: Timestamp,
    /// Bar end (unix ms); open runs clamp to [`TimelineView::to`].
    pub end: Timestamp,
    /// What the bar represents.
    pub kind: TimelineBarKind,
    /// Outcome label when known (`ok`, `failed`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// Kind of timeline bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineBarKind {
    /// Ordinary worker run (`dispatch` → end).
    Run,
    /// Retry of a previous attempt (`retry` → end).
    Retry,
    /// Agent paused for a usage limit.
    RateLimited,
}

/// Build a timeline covering the inclusive window from typed history.
pub fn timeline_view(
    store: &Store,
    since: Timestamp,
    until: Timestamp,
) -> Result<TimelineView, StoreError> {
    let titles: std::collections::BTreeMap<_, _> = store
        .tasks()?
        .into_iter()
        .map(|task| (task.id, task.prompt))
        .collect();
    let mut lanes = Vec::new();
    for agent in store.agents()? {
        let mut bars = Vec::new();
        for run in store.attempts_between(&agent.id, since, until)? {
            let start = run.started_at.max(since);
            let end = run.ended_at.unwrap_or(until).min(until);
            if end < start {
                continue;
            }
            let outcome = run.ended_at.filter(|&at| at <= until).map(|_| {
                match run.outcome {
                    RunOutcome::Passed => "ok",
                    other => other.as_str(),
                }
                .to_owned()
            });
            bars.push(TimelineBar {
                task: Some(run.task),
                title: titles
                    .get(&run.task)
                    .cloned()
                    .unwrap_or_else(|| format!("task {}", run.task)),
                start,
                end,
                kind: if run.attempt == 1 {
                    TimelineBarKind::Run
                } else {
                    TimelineBarKind::Retry
                },
                outcome,
            });
        }
        for (start, end) in store.rate_limit_pauses(&agent.id, since, until)? {
            let start = start.max(since);
            let end = end.min(until);
            if end > start {
                bars.push(TimelineBar {
                    task: None,
                    title: "rate limit".into(),
                    start,
                    end,
                    kind: TimelineBarKind::RateLimited,
                    outcome: Some("rate_limited".into()),
                });
            }
        }
        bars.sort_by_key(|bar| (bar.start, bar.end));
        lanes.push(TimelineLane {
            agent: agent.id,
            display_name: agent.display_name,
            bars,
        });
    }
    Ok(TimelineView {
        lanes,
        from: since,
        to: until,
    })
}

/// Convenience: last `hours` ending at `until`.
pub fn timeline_view_hours(
    store: &Store,
    hours: u64,
    until: Timestamp,
) -> Result<TimelineView, StoreError> {
    let since = Timestamp(until.0.saturating_sub(hours.saturating_mul(HOUR_MS)));
    timeline_view(store, since, until)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use swarm_core::{EffortTier, ProviderKind};
    use swarm_store::{Backoff, NewAgent, RunRole};

    use super::*;

    #[test]
    fn timeline_clips_overlapping_attempts_and_keeps_expired_pauses() {
        let store = Store::open_in_memory().unwrap();
        let agent = AgentId::new("worker").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
            .unwrap();
        let task = store.add_task("first task").unwrap().id;
        let other = store.add_task("second task").unwrap().id;
        let start = |task, ms| {
            store
                .start_attempt(
                    task,
                    &agent,
                    RunRole::Worker,
                    EffortTier::Standard,
                    "any",
                    Timestamp(ms),
                )
                .unwrap()
        };
        let first = start(task, 10);
        let parallel = start(other, 30);
        store
            .finish_attempt(first, RunOutcome::RateLimited, Timestamp(40))
            .unwrap();
        store
            .record_rate_limit(
                &agent,
                Some(Timestamp(55)),
                Timestamp(40),
                Backoff::default(),
            )
            .unwrap();
        store.expire_rate_limits(Timestamp(60)).unwrap();
        store
            .finish_attempt(parallel, RunOutcome::Passed, Timestamp(65))
            .unwrap();
        start(task, 60);

        let view = timeline_view(&store, Timestamp(25), Timestamp(63)).unwrap();
        let bars = &view.lanes[0].bars;
        assert_eq!(bars.len(), 4);
        assert_eq!((bars[0].start, bars[0].end), (Timestamp(25), Timestamp(40)));
        assert_eq!(bars[0].outcome.as_deref(), Some("rate_limited"));
        assert_eq!(
            (bars[1].task, bars[1].end, &bars[1].outcome),
            (Some(other), Timestamp(63), &None)
        );
        assert_eq!(bars[2].kind, TimelineBarKind::RateLimited);
        assert_eq!((bars[2].start, bars[2].end), (Timestamp(40), Timestamp(55)));
        assert_eq!(
            (bars[3].task, bars[3].kind, &bars[3].outcome),
            (Some(task), TimelineBarKind::Retry, &None)
        );
    }
}
