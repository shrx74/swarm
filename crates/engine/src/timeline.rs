//! Agent-lane timeline for the dashboard (M10.4).
//!
//! Built from the event log (`dispatch` / `retry` / `finished` / `rate_limit` / …) off the UI
//! thread. Idle gaps are simply missing bars.

use serde::{Deserialize, Serialize};
use swarm_core::{AgentId, TaskId, Timestamp};
use swarm_store::{EventRecord, Store, StoreError};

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

/// Build a timeline covering `[since, until]` from store events and active rate limits.
pub fn timeline_view(
    store: &Store,
    since: Timestamp,
    until: Timestamp,
) -> Result<TimelineView, StoreError> {
    let agents = store.agents()?;
    let events = store.events_between(since, until)?;
    let mut titles = task_titles(store)?;

    let mut lanes = Vec::with_capacity(agents.len());
    for agent in &agents {
        let agent_events: Vec<&EventRecord> = events
            .iter()
            .filter(|e| e.agent_id.as_ref() == Some(&agent.id))
            .collect();
        let mut bars = build_lane_bars(&agent_events, &mut titles, since, until);
        // Active limit with no closing event yet: extend / invent a RateLimited bar.
        if let Some(limit) = store.rate_limit(&agent.id, until)? {
            ensure_open_rate_limit_bar(&mut bars, since, until, limit.until);
        }
        bars.sort_by_key(|b| (b.start.0, b.end.0));
        lanes.push(TimelineLane {
            agent: agent.id.clone(),
            display_name: agent.display_name.clone(),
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

fn task_titles(store: &Store) -> Result<std::collections::BTreeMap<TaskId, String>, StoreError> {
    let mut map = std::collections::BTreeMap::new();
    for task in store.tasks()? {
        map.insert(task.id, task.prompt);
    }
    Ok(map)
}

fn title_for(
    titles: &mut std::collections::BTreeMap<TaskId, String>,
    task: Option<TaskId>,
) -> String {
    match task {
        Some(id) => titles
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("task {id}")),
        None => "rate limit".to_owned(),
    }
}

struct OpenRun {
    task: TaskId,
    start: Timestamp,
    kind: TimelineBarKind,
}

fn build_lane_bars(
    events: &[&EventRecord],
    titles: &mut std::collections::BTreeMap<TaskId, String>,
    since: Timestamp,
    until: Timestamp,
) -> Vec<TimelineBar> {
    let mut open: Vec<OpenRun> = Vec::new();
    let mut bars = Vec::new();
    let mut open_limit: Option<(Timestamp, Option<TaskId>, Timestamp)> = None;

    for event in events {
        match event.kind.as_str() {
            "dispatch" | "retry" => {
                let Some(task) = event.task_id else {
                    continue;
                };
                let kind = if event.kind == "retry" {
                    TimelineBarKind::Retry
                } else {
                    TimelineBarKind::Run
                };
                open.push(OpenRun {
                    task,
                    start: event.at.max(since),
                    kind,
                });
            }
            "finished" | "run_failed" | "hold" | "requeue" | "merge" | "discard" => {
                if let Some(task) = event.task_id {
                    close_run(
                        &mut open,
                        &mut bars,
                        titles,
                        task,
                        event.at.min(until).max(since),
                        outcome_of(event),
                    );
                }
            }
            "rate_limit" => {
                if let Some(task) = event.task_id {
                    // A finished event usually closed the run already; if not, close it here.
                    close_run(
                        &mut open,
                        &mut bars,
                        titles,
                        task,
                        event.at.min(until).max(since),
                        Some("rate_limited".into()),
                    );
                }
                let lift = parse_lifts_at(&event.message).unwrap_or(until);
                let end = lift.min(until).max(event.at);
                let start = event.at.max(since);
                if end > start {
                    bars.push(TimelineBar {
                        task: event.task_id,
                        title: title_for(titles, event.task_id),
                        start,
                        end,
                        kind: TimelineBarKind::RateLimited,
                        outcome: Some("rate_limited".into()),
                    });
                }
                open_limit = Some((start, event.task_id, lift));
            }
            "rate_limit_over" => {
                if let Some((start, task, _)) = open_limit.take() {
                    let end = event.at.min(until).max(start);
                    // Replace any synthetic open bar that extended past the over event by
                    // ensuring we already closed at `lift`; nothing else to do if we had an end.
                    let _ = (start, task, end);
                }
            }
            _ => {}
        }
    }

    // Runs still open at the end of the window.
    for run in open {
        let end = until.max(run.start);
        if end > run.start {
            bars.push(TimelineBar {
                task: Some(run.task),
                title: title_for(titles, Some(run.task)),
                start: run.start,
                end,
                kind: run.kind,
                outcome: None,
            });
        }
    }

    let _ = open_limit;
    bars
}

fn close_run(
    open: &mut Vec<OpenRun>,
    bars: &mut Vec<TimelineBar>,
    titles: &mut std::collections::BTreeMap<TaskId, String>,
    task: TaskId,
    end: Timestamp,
    outcome: Option<String>,
) {
    let pos = open.iter().rposition(|r| r.task == task);
    let Some(idx) = pos else {
        return;
    };
    let run = open.remove(idx);
    let end = end.max(run.start);
    if end > run.start {
        bars.push(TimelineBar {
            task: Some(run.task),
            title: title_for(titles, Some(run.task)),
            start: run.start,
            end,
            kind: run.kind,
            outcome,
        });
    }
}

fn ensure_open_rate_limit_bar(
    bars: &mut Vec<TimelineBar>,
    since: Timestamp,
    until: Timestamp,
    lifts_at: Timestamp,
) {
    let end = lifts_at.min(until);
    // Already have a RateLimited bar covering "now"?
    let covered = bars.iter().any(|b| {
        b.kind == TimelineBarKind::RateLimited && b.start.0 <= until.0 && b.end.0 >= until.0
    });
    if covered || end <= since {
        return;
    }
    // Prefer extending the latest RateLimited bar; otherwise invent one from `since`.
    if let Some(bar) = bars
        .iter_mut()
        .rev()
        .find(|b| b.kind == TimelineBarKind::RateLimited)
    {
        if bar.end < end {
            bar.end = end;
        }
        return;
    }
    bars.push(TimelineBar {
        task: None,
        title: "rate limit".into(),
        start: since,
        end,
        kind: TimelineBarKind::RateLimited,
        outcome: Some("rate_limited".into()),
    });
}

fn outcome_of(event: &EventRecord) -> Option<String> {
    let msg = event.message.trim();
    if msg.is_empty() {
        return Some(event.kind.clone());
    }
    // Prefer a short first token from finished messages ("ok: …", "failed: …").
    let head = msg.split([':', ' ', ',']).next()?;
    if head.is_empty() {
        Some(event.kind.clone())
    } else {
        Some(head.to_owned())
    }
}

/// Parse `lifts at 12345ms` from a rate_limit event message.
fn parse_lifts_at(message: &str) -> Option<Timestamp> {
    let marker = "lifts at ";
    let start = message.find(marker)? + marker.len();
    let rest = message.get(start..)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().map(Timestamp)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use swarm_core::{AgentId, ProviderKind};
    use swarm_store::{Backoff, NewAgent, Store};

    use super::*;

    fn store_with(id: &str) -> (Store, AgentId) {
        let store = Store::open_in_memory().unwrap();
        let id = AgentId::new(id).unwrap();
        store
            .add_agent(NewAgent::new(id.clone(), ProviderKind::Claude))
            .unwrap();
        (store, id)
    }

    #[test]
    fn empty_data_yields_empty_lanes() {
        let (store, _) = store_with("a");
        let view = timeline_view(&store, Timestamp(0), Timestamp(10_000)).unwrap();
        assert_eq!(view.lanes.len(), 1);
        assert!(view.lanes[0].bars.is_empty());
    }

    #[test]
    fn overlapping_runs_on_one_lane() {
        let (store, agent) = store_with("worker");
        let t1 = store.add_task("one").unwrap().id;
        let t2 = store.add_task("two").unwrap().id;
        store
            .add_event_at(
                "dispatch",
                Some(t1),
                Some(&agent),
                "start",
                Timestamp(1_000),
            )
            .unwrap();
        store
            .add_event_at(
                "dispatch",
                Some(t2),
                Some(&agent),
                "start",
                Timestamp(1_500),
            )
            .unwrap();
        store
            .add_event_at("finished", Some(t1), Some(&agent), "ok", Timestamp(3_000))
            .unwrap();
        store
            .add_event_at("finished", Some(t2), Some(&agent), "ok", Timestamp(4_000))
            .unwrap();
        let view = timeline_view(&store, Timestamp(0), Timestamp(5_000)).unwrap();
        let bars = &view.lanes[0].bars;
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].kind, TimelineBarKind::Run);
        assert_eq!(bars[0].task, Some(t1));
        assert_eq!(bars[0].start, Timestamp(1_000));
        assert_eq!(bars[0].end, Timestamp(3_000));
        assert_eq!(bars[1].task, Some(t2));
        assert_eq!(bars[1].start, Timestamp(1_500));
        assert_eq!(bars[1].end, Timestamp(4_000));
        // Overlap: first still running while second started.
        assert!(bars[0].start.0 < bars[1].start.0 && bars[1].start.0 < bars[0].end.0);
    }

    #[test]
    fn rate_limit_bar_uses_lifts_at() {
        let (store, agent) = store_with("limited");
        let t = store.add_task("hit limit").unwrap().id;
        store
            .add_event_at("dispatch", Some(t), Some(&agent), "start", Timestamp(100))
            .unwrap();
        store
            .add_event_at(
                "finished",
                Some(t),
                Some(&agent),
                "rate_limited",
                Timestamp(200),
            )
            .unwrap();
        store
            .add_event_at(
                "rate_limit",
                Some(t),
                Some(&agent),
                "limited hit its usage limit during worker run (#1 in a row), lifts at 800ms (provider reset time)",
                Timestamp(200),
            )
            .unwrap();
        let view = timeline_view(&store, Timestamp(0), Timestamp(1_000)).unwrap();
        let bars = &view.lanes[0].bars;
        assert!(
            bars.iter().any(|b| b.kind == TimelineBarKind::Run),
            "{bars:?}"
        );
        let limit = bars
            .iter()
            .find(|b| b.kind == TimelineBarKind::RateLimited)
            .expect("rate limit bar");
        assert_eq!(limit.start, Timestamp(200));
        assert_eq!(limit.end, Timestamp(800));
    }

    #[test]
    fn retry_bar_is_marked() {
        let (store, agent) = store_with("retry-agent");
        let t = store.add_task("retry me").unwrap().id;
        store
            .add_event_at("dispatch", Some(t), Some(&agent), "start", Timestamp(10))
            .unwrap();
        store
            .add_event_at("finished", Some(t), Some(&agent), "failed", Timestamp(50))
            .unwrap();
        store
            .add_event_at("retry", Some(t), Some(&agent), "attempt 2", Timestamp(60))
            .unwrap();
        store
            .add_event_at("finished", Some(t), Some(&agent), "ok", Timestamp(90))
            .unwrap();
        let view = timeline_view(&store, Timestamp(0), Timestamp(100)).unwrap();
        let bars = &view.lanes[0].bars;
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].kind, TimelineBarKind::Run);
        assert_eq!(bars[1].kind, TimelineBarKind::Retry);
        assert_eq!(bars[1].start, Timestamp(60));
        assert_eq!(bars[1].end, Timestamp(90));
    }

    #[test]
    fn active_rate_limit_without_event_still_shows() {
        let (store, agent) = store_with("still-limited");
        let now = Timestamp(5_000);
        store
            .record_rate_limit(
                &agent,
                Some(Timestamp(9_000)),
                Timestamp(4_000),
                Backoff::default(),
            )
            .unwrap();
        let view = timeline_view(&store, Timestamp(0), now).unwrap();
        let limit = view.lanes[0]
            .bars
            .iter()
            .find(|b| b.kind == TimelineBarKind::RateLimited)
            .expect("synthetic rate limit bar");
        assert_eq!(limit.end, Timestamp(5_000));
    }
}
