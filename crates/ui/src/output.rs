//! Per-agent live output panel.

use std::collections::HashMap;

use swarm_engine::{AgentRow, EventRow};

/// Mutable UI state for the output panel.
#[derive(Debug, Clone)]
pub struct OutputPanelState {
    /// Selected agent tab (`None` → first agent, if any).
    pub selected_agent: Option<String>,
    /// Auto-scroll to the bottom unless the user scrolled up.
    pub follow_bottom: bool,
    /// Clear-view: hide events with `id <=` this value, per agent.
    pub cleared_before: HashMap<String, i64>,
}

impl Default for OutputPanelState {
    fn default() -> Self {
        Self {
            selected_agent: None,
            follow_bottom: true,
            cleared_before: HashMap::new(),
        }
    }
}

impl OutputPanelState {
    /// Keep selection and clear markers aligned with the current agent list.
    pub fn prune(&mut self, agents: &[AgentRow]) {
        self.cleared_before
            .retain(|id, _| agents.iter().any(|a| a.id == *id));
        if let Some(selected) = self.selected_agent.as_ref()
            && !agents.iter().any(|a| a.id == *selected)
        {
            self.selected_agent = None;
        }
    }

    /// Record a clear-view for `agent` up through `last_id` (0 clears nothing useful).
    pub fn clear_view(&mut self, agent: &str, last_id: i64) {
        self.cleared_before.insert(agent.to_owned(), last_id);
    }
}

/// Resolve which agent tab should be active.
pub fn selected_output_agent<'a>(
    agents: &'a [AgentRow],
    selected: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(id) = selected
        && agents.iter().any(|a| a.id == id)
    {
        return Some(id);
    }
    agents.first().map(|a| a.id.as_str())
}

/// Lines visible after a Clear-view (newest last order preserved).
pub fn visible_output_lines(lines: &[EventRow], cleared_before: Option<i64>) -> &[EventRow] {
    let Some(before) = cleared_before else {
        return lines;
    };
    let start = lines
        .iter()
        .position(|e| e.id > before)
        .unwrap_or(lines.len());
    lines.get(start..).unwrap_or(&[])
}

/// Color for an output kind: tools dimmed, errors red, others default.
pub fn output_line_color(kind: &str) -> egui::Color32 {
    match kind {
        "tool" => egui::Color32::from_rgb(120, 120, 120),
        "error" => egui::Color32::from_rgb(220, 80, 80),
        "warning" => egui::Color32::from_rgb(200, 160, 60),
        "rate_limit" => egui::Color32::from_rgb(200, 120, 60),
        _ => egui::Color32::from_rgb(210, 210, 210),
    }
}

/// Whether the scroll area should stick to the bottom.
pub fn should_follow_bottom(follow: bool, offset_from_bottom: f32) -> bool {
    if offset_from_bottom > 24.0 {
        false
    } else if offset_from_bottom <= 4.0 {
        true
    } else {
        follow
    }
}

/// One monospace line for the output list.
pub fn format_output_line(event: &EventRow) -> String {
    format!("[{}] {}", event.kind, event.message)
}

/// Draw the per-agent output panel.
pub fn show_output_panel(
    ui: &mut egui::Ui,
    agents: &[AgentRow],
    agent_output: &std::collections::BTreeMap<String, Vec<EventRow>>,
    state: &mut OutputPanelState,
) {
    state.prune(agents);
    egui::Panel::bottom("agent_output")
        .default_size(180.0)
        .resizable(true)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Output");
                ui.separator();
                for agent in agents {
                    let selected = selected_output_agent(agents, state.selected_agent.as_deref())
                        == Some(agent.id.as_str());
                    if ui.selectable_label(selected, &agent.display_name).clicked() {
                        state.selected_agent = Some(agent.id.clone());
                        state.follow_bottom = true;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Clear view").clicked() {
                        let agent = selected_output_agent(agents, state.selected_agent.as_deref())
                            .map(str::to_owned);
                        if let Some(agent) = agent {
                            let last_id = agent_output
                                .get(&agent)
                                .and_then(|lines| lines.last())
                                .map(|e| e.id)
                                .unwrap_or(0);
                            state.clear_view(&agent, last_id);
                        }
                    }
                });
            });
            ui.separator();

            let Some(agent_id) = selected_output_agent(agents, state.selected_agent.as_deref())
            else {
                ui.weak("Add an agent to see live output.");
                return;
            };
            let lines = agent_output.get(agent_id).map(Vec::as_slice).unwrap_or(&[]);
            let cleared = state.cleared_before.get(agent_id).copied();
            let visible = visible_output_lines(lines, cleared);

            let scroll = egui::ScrollArea::vertical()
                .id_salt("agent-output-scroll")
                .stick_to_bottom(state.follow_bottom);
            let output = scroll.show(ui, |ui| {
                if visible.is_empty() {
                    ui.weak("No output yet.");
                } else {
                    ui.style_mut().override_font_id = Some(egui::FontId::monospace(13.0));
                    for event in visible {
                        ui.colored_label(output_line_color(&event.kind), format_output_line(event));
                    }
                }
            });

            let max_offset = (output.content_size.y - output.inner_rect.height()).max(0.0);
            let offset_from_bottom = (max_offset - output.state.clamped_offset().y).max(0.0);
            state.follow_bottom = should_follow_bottom(state.follow_bottom, offset_from_bottom);
        });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use swarm_core::TaskId;
    use swarm_engine::AgentRow;

    use super::*;

    fn agent(id: &str) -> AgentRow {
        AgentRow {
            id: id.into(),
            display_name: id.into(),
            provider: "claude".into(),
            is_orchestrator: false,
            running: 0,
            concurrency_cap: 1,
            usage_runs: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cost_usd_micros: 0,
            rate_limited_until_ms: None,
        }
    }

    fn line(id: i64, kind: &str, message: &str) -> EventRow {
        EventRow {
            id,
            at_ms: id as u64,
            kind: kind.into(),
            task_id: Some(TaskId(1)),
            agent_id: Some("a1".into()),
            message: message.into(),
        }
    }

    #[test]
    fn selected_output_agent_falls_back_to_first() {
        let agents = vec![agent("a1"), agent("a2")];
        assert_eq!(selected_output_agent(&agents, None), Some("a1"));
        assert_eq!(selected_output_agent(&agents, Some("a2")), Some("a2"));
        assert_eq!(selected_output_agent(&agents, Some("gone")), Some("a1"));
        assert_eq!(selected_output_agent(&[], Some("a1")), None);
    }

    #[test]
    fn visible_output_lines_respects_clear_view() {
        let lines = vec![
            line(1, "text", "one"),
            line(2, "tool", "two"),
            line(3, "error", "three"),
        ];
        assert_eq!(visible_output_lines(&lines, None).len(), 3);
        assert_eq!(visible_output_lines(&lines, Some(2)).len(), 1);
        assert_eq!(visible_output_lines(&lines, Some(2))[0].id, 3);
        assert!(visible_output_lines(&lines, Some(9)).is_empty());
    }

    #[test]
    fn output_line_color_marks_tools_and_errors() {
        assert_eq!(
            output_line_color("tool"),
            egui::Color32::from_rgb(120, 120, 120)
        );
        assert_eq!(
            output_line_color("error"),
            egui::Color32::from_rgb(220, 80, 80)
        );
        assert_ne!(output_line_color("text"), output_line_color("error"));
    }

    #[test]
    fn should_follow_bottom_leaves_when_scrolled_up() {
        assert!(!should_follow_bottom(true, 40.0));
        assert!(should_follow_bottom(false, 2.0));
        assert!(should_follow_bottom(true, 10.0));
    }

    #[test]
    fn clear_view_and_prune() {
        let mut state = OutputPanelState {
            selected_agent: Some("a1".into()),
            ..Default::default()
        };
        state.clear_view("a1", 5);
        state.clear_view("gone", 1);
        state.prune(&[agent("a1")]);
        assert!(state.cleared_before.contains_key("a1"));
        assert!(!state.cleared_before.contains_key("gone"));
        state.prune(&[]);
        assert!(state.selected_agent.is_none());
    }
}
