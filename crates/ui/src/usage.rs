//! Usage dashboard tab: per-agent cards, token chart, cost table, near-limit warnings.

use std::time::{Duration, Instant};

use swarm_engine::{AgentUsageEntry, TaskCostRow, UsageDashboard};

use crate::agents::format_cost_usd;
use crate::truncate_chars;

/// How often to ask the engine for a fresh usage payload while this tab is open.
pub const USAGE_REFRESH: Duration = Duration::from_secs(10);
/// Prompt characters shown in the cost table title column.
pub const COST_TITLE_CHARS: usize = 48;
/// Height of the small tokens-over-time sparkline.
pub const BUCKET_CHART_HEIGHT: f32 = 48.0;

/// Which central tab is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CentralTab {
    /// Task board (default).
    #[default]
    Board,
    /// Live map of orchestrator, agents, tasks, dependencies, and locks.
    LiveMap,
    /// Usage dashboard.
    Usage,
    /// Agent-lane timeline.
    Timeline,
}

/// Mutable state for the Usage tab (refresh timing + last payload).
#[derive(Debug, Clone, Default)]
pub struct UsagePanelState {
    /// Last dashboard from [`swarm_engine::Event::Usage`].
    pub dashboard: Option<UsageDashboard>,
    /// When we last sent [`swarm_engine::Command::RefreshUsage`].
    pub last_request: Option<Instant>,
    /// Highest `finished`/`rate_limit`/`usage` event id seen when we last refreshed after a run.
    pub last_run_event_id: i64,
}

impl UsagePanelState {
    /// Apply a usage event from the engine.
    pub fn apply(&mut self, dashboard: UsageDashboard) {
        self.dashboard = Some(dashboard);
    }

    /// Whether we should send RefreshUsage now (tab open, throttle elapsed or forced).
    pub fn should_refresh(&self, now: Instant, force: bool) -> bool {
        if force {
            return true;
        }
        match self.last_request {
            None => true,
            Some(at) => now.duration_since(at) >= USAGE_REFRESH,
        }
    }

    /// Record that a refresh command was sent.
    pub fn mark_requested(&mut self, now: Instant) {
        self.last_request = Some(now);
    }

    /// True when the snapshot's events include a newer finished/rate_limit/usage than last time.
    pub fn run_finished_since(&mut self, events: &[swarm_engine::EventRow]) -> bool {
        let newest = events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "finished" | "rate_limit" | "usage" | "retry"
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

/// One-line remaining summary for a card (mirrors CLI wording).
pub fn remaining_line(entry: &AgentUsageEntry) -> String {
    entry.usage.remaining_line()
}

/// Format a window's tokens for a card row.
pub fn format_window_tokens(label: &str, total: u64) -> String {
    format!("{label} {total}")
}

/// Tier cell for the cost table (`-` when unset).
pub fn format_tier(tier: &Option<String>) -> String {
    match tier {
        Some(t) if !t.is_empty() => t.clone(),
        _ => "-".to_owned(),
    }
}

/// Draw the Usage tab contents. Returns true when the user did not interact (unused).
pub fn show_usage_panel(ui: &mut egui::Ui, state: &UsagePanelState) {
    ui.heading("Usage");
    ui.label(
        "Tokens, cost estimates, and remaining headroom per agent. Refreshes about every 10s.",
    );
    ui.separator();

    let Some(dashboard) = state.dashboard.as_ref() else {
        ui.label("Loading usage…");
        return;
    };

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for entry in &dashboard.agents {
                show_agent_card(ui, entry);
                ui.add_space(8.0);
            }

            ui.separator();
            ui.heading("Cost per task");
            show_cost_table(ui, &dashboard.recent_tasks);
        });
}

fn show_agent_card(ui: &mut egui::Ui, entry: &AgentUsageEntry) {
    let usage = &entry.usage;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.strong(format!(
                "{}  ({})",
                usage.display_name,
                usage.provider.as_str()
            ));
            if usage.display_name != usage.id.as_str() {
                ui.weak(usage.id.as_str());
            }
        });
        ui.label(format!(
            "tokens  {}  ·  {}  ·  {}",
            format_window_tokens("5h", usage.last_5h.total_tokens),
            format_window_tokens("24h", usage.last_24h.total_tokens),
            format_window_tokens("7d", usage.last_7d.total_tokens),
        ));
        ui.label(format!(
            "cost    5h {}  ·  24h {}  ·  7d {}  (estimate)",
            format_cost_usd(usage.last_5h.cost_usd_micros),
            format_cost_usd(usage.last_24h.cost_usd_micros),
            format_cost_usd(usage.last_7d.cost_usd_micros),
        ));
        ui.label(remaining_line(entry));
        if entry.near_limit {
            let reason = entry
                .near_limit_reason
                .as_deref()
                .unwrap_or("near limit → routing elsewhere");
            ui.colored_label(egui::Color32::from_rgb(200, 120, 40), reason);
        }
        draw_bucket_chart(ui, usage);
    });
}

fn show_cost_table(ui: &mut egui::Ui, rows: &[TaskCostRow]) {
    if rows.is_empty() {
        ui.label("No recorded task usage yet.");
        return;
    }
    egui::Grid::new("usage-cost-table")
        .striped(true)
        .num_columns(5)
        .show(ui, |ui| {
            ui.strong("task");
            ui.strong("title");
            ui.strong("tokens");
            ui.strong("cost");
            ui.strong("tier");
            ui.end_row();
            for row in rows {
                ui.label(format!("{}", row.task));
                ui.label(truncate_chars(&row.title, COST_TITLE_CHARS));
                ui.label(format!("{}", row.tokens));
                ui.label(format_cost_usd(row.cost_usd_micros));
                ui.label(format_tier(&row.tier));
                ui.end_row();
            }
        });
}

fn draw_bucket_chart(ui: &mut egui::Ui, usage: &swarm_engine::AgentUsageView) {
    let buckets = &usage.buckets_24h;
    if buckets.is_empty() {
        return;
    }
    let max = buckets
        .iter()
        .map(|b| b.total_tokens)
        .max()
        .unwrap_or(0)
        .max(1);
    let height = BUCKET_CHART_HEIGHT;
    let (rect, _response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(40.0), height),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(32, 32, 36));
    let n = buckets.len() as f32;
    let gap = 1.0;
    let bar_w = ((rect.width() - gap * (n - 1.0).max(0.0)) / n).max(1.0);
    for (i, bucket) in buckets.iter().enumerate() {
        let frac = bucket.total_tokens as f32 / max as f32;
        let h = (frac * (height - 4.0)).max(if bucket.total_tokens > 0 { 2.0 } else { 0.0 });
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar =
            egui::Rect::from_min_size(egui::pos2(x, rect.bottom() - 2.0 - h), egui::vec2(bar_w, h));
        painter.rect_filled(bar, 1.0, egui::Color32::from_rgb(90, 140, 220));
    }
    ui.label("tokens / hour (last 24h)");
}

#[cfg(test)]
mod tests {
    use swarm_core::{AgentId, ProviderKind, TaskId, Timestamp};
    use swarm_engine::{
        AgentUsageView, BudgetRemaining, ClaudeRemaining, RemainingStatus, WindowUsage,
    };
    // WindowUsage is re-exported from swarm_engine for UI tests.

    use super::*;

    fn entry(near: bool) -> AgentUsageEntry {
        AgentUsageEntry {
            usage: AgentUsageView {
                id: AgentId::new("a").unwrap(),
                display_name: "A".into(),
                provider: ProviderKind::Claude,
                last_5h: WindowUsage::default(),
                last_24h: WindowUsage::default(),
                last_7d: WindowUsage::default(),
                buckets_24h: Vec::new(),
                remaining: RemainingStatus::Claude {
                    status: ClaudeRemaining::Ok,
                },
            },
            near_limit: near,
            near_limit_reason: near.then(|| "near limit → routing elsewhere".into()),
        }
    }

    #[test]
    fn format_tier_dash_when_missing() {
        assert_eq!(format_tier(&None), "-");
        assert_eq!(format_tier(&Some(String::new())), "-");
        assert_eq!(format_tier(&Some("heavy".into())), "heavy");
    }

    #[test]
    fn should_refresh_respects_interval() {
        let mut state = UsagePanelState::default();
        let t0 = Instant::now();
        assert!(state.should_refresh(t0, false));
        state.mark_requested(t0);
        assert!(!state.should_refresh(t0 + Duration::from_secs(1), false));
        assert!(state.should_refresh(t0 + USAGE_REFRESH, false));
        assert!(state.should_refresh(t0, true));
    }

    #[test]
    fn run_finished_since_tracks_event_ids() {
        let mut state = UsagePanelState::default();
        let events = vec![swarm_engine::EventRow {
            id: 3,
            at_ms: 0,
            kind: "finished".into(),
            task_id: Some(TaskId(1)),
            agent_id: None,
            message: "ok".into(),
        }];
        assert!(state.run_finished_since(&events));
        assert!(!state.run_finished_since(&events));
        let events2 = vec![swarm_engine::EventRow {
            id: 4,
            at_ms: 1,
            kind: "rate_limit".into(),
            task_id: None,
            agent_id: None,
            message: "limited".into(),
        }];
        assert!(state.run_finished_since(&events2));
    }

    #[test]
    fn remaining_line_uses_engine_summary() {
        let mut e = entry(false);
        e.usage.remaining = RemainingStatus::Budget {
            window_5h: BudgetRemaining::NoBudgetSet,
            window_7d: BudgetRemaining::NoBudgetSet,
        };
        e.usage.provider = ProviderKind::Codex;
        assert_eq!(remaining_line(&e), "codex: no budget set");
        let _ = Timestamp(0);
    }
}
