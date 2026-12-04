//! Event log panel and pure filtering helpers.

use swarm_core::TaskId;
use swarm_engine::EventRow;

use crate::truncate_chars;

/// Characters shown for an event message in the log.
pub const EVENT_MESSAGE_CHARS: usize = 120;

/// Keep events matching an optional kind and/or task filter. Newest-first order is preserved.
pub fn filter_events<'a>(
    events: &'a [EventRow],
    kind: Option<&str>,
    task_id: Option<TaskId>,
) -> Vec<&'a EventRow> {
    events
        .iter()
        .filter(|event| kind.is_none_or(|k| event.kind == k))
        .filter(|event| task_id.is_none_or(|id| event.task_id == Some(id)))
        .collect()
}

/// Distinct event kinds in snapshot order of first appearance (newest-first source).
pub fn event_kinds(events: &[EventRow]) -> Vec<String> {
    let mut kinds = Vec::new();
    for event in events {
        if !kinds.iter().any(|k| k == &event.kind) {
            kinds.push(event.kind.clone());
        }
    }
    kinds.sort();
    kinds
}

/// One-line summary for the log list.
pub fn format_event_line(event: &EventRow) -> String {
    let mut line = format!(
        "{}  {}",
        event.kind,
        truncate_chars(&event.message, EVENT_MESSAGE_CHARS)
    );
    if let Some(task) = event.task_id {
        line.push_str(&format!("  {task}"));
    }
    if let Some(agent) = &event.agent_id {
        line.push_str(&format!("  @{agent}"));
    }
    line
}

/// Draw the global event log with kind / selected-task filters and sticky top scroll.
pub fn show_event_log(
    ui: &mut egui::Ui,
    events: &[EventRow],
    kind_filter: &mut Option<String>,
    filter_selected_task: &mut bool,
    selected_task: Option<TaskId>,
    follow_top: &mut bool,
) {
    egui::Panel::right("event_log")
        .default_size(320.0)
        .show(ui, |ui| {
            ui.heading("Event log");
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("kind:");
                let mut label = kind_filter.as_deref().unwrap_or("all").to_owned();
                egui::ComboBox::from_id_salt("event-kind-filter")
                    .selected_text(&label)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(kind_filter.is_none(), "all").clicked() {
                            *kind_filter = None;
                            label = "all".into();
                        }
                        for kind in event_kinds(events) {
                            let selected = kind_filter.as_deref() == Some(kind.as_str());
                            if ui.selectable_label(selected, &kind).clicked() {
                                *kind_filter = Some(kind.clone());
                            }
                        }
                    });
            });

            ui.checkbox(filter_selected_task, "selected task only");
            if *filter_selected_task && selected_task.is_none() {
                ui.weak("Select a task on the board to filter.");
            }

            let task_filter = if *filter_selected_task {
                selected_task
            } else {
                None
            };
            let filtered = filter_events(events, kind_filter.as_deref(), task_filter);

            ui.separator();

            let mut scroll = egui::ScrollArea::vertical().id_salt("event-log-scroll");
            if *follow_top {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            let output = scroll.show(ui, |ui| {
                if filtered.is_empty() {
                    ui.weak("No events yet.");
                } else {
                    for event in &filtered {
                        ui.label(format_event_line(event));
                        ui.weak(format!("t={}  id={}", event.at_ms, event.id));
                        ui.add_space(6.0);
                    }
                }
            });

            let offset_y = output.state.clamped_offset().y;
            // Newest is at the top; leave follow mode once the user scrolls down.
            if offset_y > 8.0 {
                *follow_top = false;
            } else if offset_y <= 2.0 {
                *follow_top = true;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_lines_name_the_task_the_way_the_cli_does() {
        let event = EventRow {
            id: 1,
            at_ms: 0,
            kind: "dispatch".into(),
            task_id: Some(TaskId(7)),
            agent_id: Some("claude-1".into()),
            message: "started on claude-1".into(),
        };
        assert_eq!(
            format_event_line(&event),
            "dispatch  started on claude-1  t7  @claude-1"
        );
    }
}
