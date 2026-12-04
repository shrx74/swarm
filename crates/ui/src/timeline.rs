//! Timeline tab: one lane per agent, bars over time, idle gaps, rate-limit / retry marks.

use std::time::{Duration, Instant};

use swarm_core::{TaskId, Timestamp};
use swarm_engine::{TimelineBar, TimelineBarKind, TimelineView};

/// How often to refresh the timeline while the tab is open.
pub const TIMELINE_REFRESH: Duration = Duration::from_secs(10);
/// Default look-back window (matches engine default).
pub const TIMELINE_HOURS: u64 = swarm_engine::DEFAULT_TIMELINE_HOURS;
/// Lane row height.
pub const LANE_HEIGHT: f32 = 28.0;
/// Label column width for agent names.
pub const LANE_LABEL_WIDTH: f32 = 120.0;

/// Mutable state for the Timeline tab.
#[derive(Debug, Clone, Default)]
pub struct TimelinePanelState {
    /// Last timeline from the engine.
    pub view: Option<TimelineView>,
    /// When we last sent RefreshTimeline.
    pub last_request: Option<Instant>,
    /// Highest finished/rate_limit/retry event id when we last refreshed after a run.
    pub last_run_event_id: i64,
    /// Bar under the pointer (for tests / hover text).
    pub hovered: Option<HoveredBar>,
}

/// Hover details for a timeline bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredBar {
    /// Task id when the bar is tied to a task.
    pub task: Option<TaskId>,
    /// Title / prompt.
    pub title: String,
    /// Start ms.
    pub start_ms: u64,
    /// End ms.
    pub end_ms: u64,
    /// Kind label.
    pub kind: String,
}

impl TimelinePanelState {
    /// Apply a timeline event.
    pub fn apply(&mut self, view: TimelineView) {
        self.view = Some(view);
    }

    /// Whether to send RefreshTimeline.
    pub fn should_refresh(&self, now: Instant, force: bool) -> bool {
        if force {
            return true;
        }
        match self.last_request {
            None => true,
            Some(at) => now.duration_since(at) >= TIMELINE_REFRESH,
        }
    }

    /// Record that a refresh was requested.
    pub fn mark_requested(&mut self, now: Instant) {
        self.last_request = Some(now);
    }

    /// True when snapshot events include a newer run-related event.
    pub fn run_finished_since(&mut self, events: &[swarm_engine::EventRow]) -> bool {
        let newest = events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "finished" | "rate_limit" | "retry" | "dispatch"
                )
            })
            .map(|e| e.id)
            .max()
            .unwrap_or(0);
        if newest > self.last_run_event_id {
            self.last_run_event_id = newest;
            true
        } else {
            false
        }
    }
}

/// Window start for a refresh: `now - TIMELINE_HOURS`.
pub fn timeline_since(now: Timestamp) -> Timestamp {
    Timestamp(
        now.0
            .saturating_sub(TIMELINE_HOURS.saturating_mul(swarm_engine::HOUR_MS)),
    )
}

/// Colour for a bar kind.
pub fn bar_color(kind: TimelineBarKind) -> egui::Color32 {
    match kind {
        TimelineBarKind::Run => egui::Color32::from_rgb(70, 130, 200),
        TimelineBarKind::Retry => egui::Color32::from_rgb(160, 100, 200),
        TimelineBarKind::RateLimited => egui::Color32::from_rgb(200, 110, 50),
    }
}

/// Kind label for hover text.
pub fn kind_label(kind: TimelineBarKind) -> &'static str {
    match kind {
        TimelineBarKind::Run => "run",
        TimelineBarKind::Retry => "retry",
        TimelineBarKind::RateLimited => "rate-limited",
    }
}

/// Map a time to an x position inside `track`.
pub fn x_for_time(at: Timestamp, from: Timestamp, to: Timestamp, track: egui::Rect) -> f32 {
    let span = to.0.saturating_sub(from.0).max(1) as f32;
    let t = at.0.saturating_sub(from.0) as f32 / span;
    track.left() + t.clamp(0.0, 1.0) * track.width()
}

/// Draw the timeline. Returns a task id when the user clicks a bar (select on the board).
pub fn show_timeline_panel(ui: &mut egui::Ui, state: &mut TimelinePanelState) -> Option<TaskId> {
    ui.heading("Timeline");
    ui.label(format!(
        "Last {TIMELINE_HOURS}h · one lane per agent · idle is empty space · orange = rate limit · purple = retry"
    ));
    ui.separator();

    let Some(view) = state.view.clone() else {
        ui.label("Loading timeline…");
        return None;
    };

    let mut clicked = None;
    state.hovered = None;

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if view.lanes.is_empty() {
                ui.label("No agents yet.");
                return;
            }
            for lane in &view.lanes {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(LANE_LABEL_WIDTH, LANE_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(&lane.display_name);
                        },
                    );
                    let (track, response) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width().max(80.0), LANE_HEIGHT),
                        egui::Sense::click_and_drag(),
                    );
                    let painter = ui.painter_at(track);
                    painter.rect_filled(track, 2.0, egui::Color32::from_rgb(28, 28, 32));

                    for bar in &lane.bars {
                        if let Some(task) =
                            paint_bar(ui, &painter, track, &view, bar, &response, state)
                        {
                            clicked = Some(task);
                        }
                    }
                });
                ui.add_space(4.0);
            }
            if let Some(hover) = &state.hovered {
                ui.separator();
                ui.label(format!(
                    "{} · {} · {}–{} ms",
                    hover.kind, hover.title, hover.start_ms, hover.end_ms
                ));
                if let Some(task) = hover.task {
                    ui.label(format!("task {task} (click the bar to select)"));
                }
            }
        });

    clicked
}

fn paint_bar(
    ui: &egui::Ui,
    painter: &egui::Painter,
    track: egui::Rect,
    view: &TimelineView,
    bar: &TimelineBar,
    response: &egui::Response,
    state: &mut TimelinePanelState,
) -> Option<TaskId> {
    let left = x_for_time(bar.start, view.from, view.to, track);
    let right = x_for_time(bar.end, view.from, view.to, track).max(left + 2.0);
    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(left, track.top() + 4.0),
        egui::pos2(right, track.bottom() - 4.0),
    );
    painter.rect_filled(bar_rect, 2.0, bar_color(bar.kind));
    if bar.kind == TimelineBarKind::Retry {
        painter.line_segment(
            [
                egui::pos2(bar_rect.left() + 2.0, bar_rect.center().y),
                egui::pos2(bar_rect.right() - 2.0, bar_rect.center().y),
            ],
            egui::Stroke::new(1.0, egui::Color32::from_rgb(240, 240, 255)),
        );
    }

    let mut clicked = None;
    if let Some(pos) = response.hover_pos()
        && bar_rect.contains(pos)
    {
        state.hovered = Some(HoveredBar {
            task: bar.task,
            title: bar.title.clone(),
            start_ms: bar.start.0,
            end_ms: bar.end.0,
            kind: kind_label(bar.kind).to_owned(),
        });
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        response.clone().on_hover_text(format!(
            "{}\n{}\n{} → {}",
            kind_label(bar.kind),
            bar.title,
            bar.start,
            bar.end
        ));
        if response.clicked()
            && let Some(task) = bar.task
        {
            clicked = Some(task);
        }
    }
    clicked
}

#[cfg(test)]
mod tests {
    use swarm_core::AgentId;
    use swarm_engine::{TimelineBar, TimelineLane};

    use super::*;

    #[test]
    fn timeline_since_subtracts_hours() {
        let now = Timestamp(TIMELINE_HOURS * swarm_engine::HOUR_MS + 50);
        assert_eq!(timeline_since(now), Timestamp(50));
    }

    #[test]
    fn should_refresh_respects_interval() {
        let mut state = TimelinePanelState::default();
        let t0 = Instant::now();
        assert!(state.should_refresh(t0, false));
        state.mark_requested(t0);
        assert!(!state.should_refresh(t0 + Duration::from_secs(2), false));
        assert!(state.should_refresh(t0 + TIMELINE_REFRESH, true));
    }

    #[test]
    fn x_for_time_clamps_to_track() {
        let track = egui::Rect::from_min_size(egui::pos2(10.0, 0.0), egui::vec2(100.0, 20.0));
        let from = Timestamp(0);
        let to = Timestamp(100);
        assert!((x_for_time(Timestamp(0), from, to, track) - 10.0).abs() < f32::EPSILON);
        assert!((x_for_time(Timestamp(100), from, to, track) - 110.0).abs() < f32::EPSILON);
        assert!((x_for_time(Timestamp(50), from, to, track) - 60.0).abs() < f32::EPSILON);
    }

    #[test]
    fn bar_colors_differ_by_kind() {
        assert_ne!(
            bar_color(TimelineBarKind::Run),
            bar_color(TimelineBarKind::RateLimited)
        );
        assert_ne!(
            bar_color(TimelineBarKind::Run),
            bar_color(TimelineBarKind::Retry)
        );
    }

    #[test]
    fn apply_stores_view() {
        let mut state = TimelinePanelState::default();
        state.apply(TimelineView {
            lanes: vec![TimelineLane {
                agent: AgentId::new("a").unwrap(),
                display_name: "A".into(),
                bars: vec![TimelineBar {
                    task: Some(TaskId(1)),
                    title: "t".into(),
                    start: Timestamp(0),
                    end: Timestamp(1),
                    kind: TimelineBarKind::Run,
                    outcome: None,
                }],
            }],
            from: Timestamp(0),
            to: Timestamp(10),
        });
        assert_eq!(state.view.as_ref().unwrap().lanes.len(), 1);
    }
}
