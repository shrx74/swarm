//! Task board: columns by state, cards, and the selected-task side panel.

use swarm_core::TaskId;
use swarm_engine::{EventRow, TaskRow};

use crate::events;
use crate::truncate_chars;

/// User action from the board that the app shell should handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardAction {
    /// Selection changed (or was cleared).
    Select(Option<TaskId>),
    /// Explicit Diff button for a task (also selects it).
    LoadDiff(TaskId),
}

/// Board columns in display order.
pub const BOARD_STATES: &[&str] = &["queued", "running", "reviewing", "held", "failed", "merged"];

/// Characters shown on a board card prompt before an ellipsis.
pub const CARD_PROMPT_CHARS: usize = 80;

/// Group tasks by state name, preserving [`BOARD_STATES`] (including empty columns)
/// then any unknown states.
pub fn group_tasks_by_state(tasks: &[TaskRow]) -> Vec<(String, Vec<TaskRow>)> {
    let mut groups: Vec<(String, Vec<TaskRow>)> = BOARD_STATES
        .iter()
        .map(|name| ((*name).to_owned(), Vec::new()))
        .collect();

    for task in tasks {
        if let Some((_, bucket)) = groups.iter_mut().find(|(name, _)| name == &task.state) {
            bucket.push(task.clone());
        } else {
            groups.push((task.state.clone(), vec![task.clone()]));
        }
    }

    groups
}

/// Draw the horizontal board of state columns. Returns the last action this frame, if any.
pub fn show_board(
    ui: &mut egui::Ui,
    tasks: &[TaskRow],
    selected: &mut Option<TaskId>,
) -> Option<BoardAction> {
    let mut action = None;
    let groups = group_tasks_by_state(tasks);
    let n = groups.len().max(1);
    ui.columns(n, |cols| {
        for (col, (state, column_tasks)) in cols.iter_mut().zip(groups.iter()) {
            col.heading(format!("{state} ({})", column_tasks.len()));
            col.separator();
            egui::ScrollArea::vertical()
                .id_salt(format!("board-col-{state}"))
                .show(col, |ui| {
                    if column_tasks.is_empty() {
                        ui.weak("—");
                    }
                    for task in column_tasks {
                        if let Some(next) = show_card(ui, task, selected) {
                            action = Some(next);
                        }
                        ui.add_space(6.0);
                    }
                });
        }
    });
    action
}

fn show_card(
    ui: &mut egui::Ui,
    task: &TaskRow,
    selected: &mut Option<TaskId>,
) -> Option<BoardAction> {
    let is_selected = selected.as_ref() == Some(&task.id);
    let prompt = truncate_chars(&task.prompt, CARD_PROMPT_CHARS);
    let mut text = format!("#{}  {prompt}", task.id.0);
    if let Some(agent) = &task.agent_id {
        text.push_str(&format!("\n@{agent}"));
    }
    if matches!(task.state.as_str(), "held" | "failed")
        && let Some(reason) = &task.reason
    {
        text.push_str(&format!("\n{}", truncate_chars(reason, CARD_PROMPT_CHARS)));
    }

    let mut action = None;
    let response = ui.add_sized(
        [ui.available_width(), 0.0],
        egui::Button::selectable(is_selected, text).wrap(),
    );
    if response.clicked() {
        if is_selected {
            *selected = None;
            action = Some(BoardAction::Select(None));
        } else {
            *selected = Some(task.id);
            action = Some(BoardAction::Select(Some(task.id)));
        }
    }
    let diff_clicked = ui.horizontal(|ui| ui.small_button("Diff").clicked()).inner;
    if diff_clicked {
        *selected = Some(task.id);
        action = Some(BoardAction::LoadDiff(task.id));
    }
    action
}

/// Side panel: selected task details and that task's events.
pub fn show_detail_panel(
    ui: &mut egui::Ui,
    tasks: &[TaskRow],
    events: &[EventRow],
    selected: Option<TaskId>,
) {
    let Some(id) = selected else {
        return;
    };
    egui::Panel::right("task_detail")
        .default_size(280.0)
        .show(ui, |ui| {
            ui.heading("Task");
            ui.separator();
            match tasks.iter().find(|t| t.id == id) {
                Some(task) => {
                    ui.label(format!("id: {}", task.id.0));
                    ui.label(format!("state: {}", task.state));
                    if let Some(agent) = &task.agent_id {
                        ui.label(format!("agent: {agent}"));
                    }
                    if let Some(branch) = &task.branch {
                        ui.label(format!("branch: {branch}"));
                    }
                    if let Some(reason) = &task.reason {
                        ui.label(format!("reason: {reason}"));
                    }
                    ui.add_space(4.0);
                    ui.label("prompt:");
                    ui.label(&task.prompt);
                }
                None => {
                    ui.weak(format!("Task {} is gone.", id.0));
                }
            }
            ui.add_space(8.0);
            ui.heading("Events");
            ui.separator();
            let task_events = events::filter_events(events, None, Some(id));
            egui::ScrollArea::vertical().show(ui, |ui| {
                if task_events.is_empty() {
                    ui.weak("No events for this task.");
                } else {
                    for event in task_events {
                        ui.label(events::format_event_line(event));
                        ui.add_space(4.0);
                    }
                }
            });
        });
}
