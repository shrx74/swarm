//! Task board: columns by state, cards, and the selected-task side panel.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use swarm_core::TaskId;
use swarm_engine::preview::previewable_state;
use swarm_engine::{EventRow, TaskRow};

use crate::events;
use crate::truncate_chars;

/// How long a "Really discard?" confirm stays active.
pub const DISCARD_CONFIRM: Duration = Duration::from_secs(4);

/// User action from the board that the app shell should handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardAction {
    /// Selection changed (or was cleared).
    Select(Option<TaskId>),
    /// Explicit Diff button for a task (also selects it).
    LoadDiff(TaskId),
    /// Requeue / resubmit a held or failed task.
    Requeue(TaskId),
    /// Accept a held result into verification.
    Accept(TaskId),
    /// Discard a held or failed attempt (worktree deleted).
    Discard(TaskId),
    /// Start Rojo preview for the selected task.
    StartPreview(TaskId),
    /// Stop Rojo preview for the selected task.
    StopPreview(TaskId),
}

/// How the Preview button should look for the selected task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewButtonState {
    /// Button label (`Preview` or `Stop preview (:34873)`).
    pub label: String,
    /// Whether the button can be clicked.
    pub enabled: bool,
    /// Tooltip when disabled (or extra hint while enabled).
    pub tooltip: Option<String>,
    /// Whether a preview is currently serving this task.
    pub running: bool,
}

/// Decide the Preview button label/enabled state for a task.
///
/// `profile_runs_rojo` comes from [`swarm_engine::Event::PreviewAvailable`]; until the engine
/// reports, pass `false` so the button stays disabled with the Rojo-profile tooltip.
pub fn preview_button_state(
    task: &TaskRow,
    profile_runs_rojo: bool,
    active_port: Option<u16>,
) -> PreviewButtonState {
    if let Some(port) = active_port {
        return PreviewButtonState {
            label: format!("Stop preview (:{port})"),
            enabled: true,
            tooltip: None,
            running: true,
        };
    }

    let mut reasons = Vec::new();
    if !previewable_state(&task.state) {
        reasons.push("preview needs a running, reviewing, or held task".to_owned());
    }
    if !task.has_worktree {
        reasons.push("task has no worktree".to_owned());
    }
    if !profile_runs_rojo {
        reasons.push("set a project profile that runs Rojo".to_owned());
    }

    if reasons.is_empty() {
        PreviewButtonState {
            label: "Preview".into(),
            enabled: true,
            tooltip: None,
            running: false,
        }
    } else {
        PreviewButtonState {
            label: "Preview".into(),
            enabled: false,
            tooltip: Some(reasons.join("; ")),
            running: false,
        }
    }
}

/// Tracks which tasks currently have a Rojo preview port, plus whether the profile runs Rojo.
#[derive(Debug, Clone, Default)]
pub struct PreviewPanelState {
    ports: BTreeMap<TaskId, u16>,
    /// Last preview failure/status message for the selected task.
    last_message: Option<(TaskId, String)>,
    /// From [`swarm_engine::Event::PreviewAvailable`]; `false` until the engine reports.
    profile_runs_rojo: bool,
}

impl PreviewPanelState {
    /// Apply a preview event from the engine.
    pub fn apply_preview(&mut self, task: TaskId, port: Option<u16>, message: String) {
        match port {
            Some(port) => {
                self.ports.insert(task, port);
            }
            None => {
                self.ports.remove(&task);
            }
        }
        self.last_message = Some((task, message));
    }

    /// Apply [`swarm_engine::Event::PreviewAvailable`].
    pub fn apply_preview_available(&mut self, rojo: bool) {
        self.profile_runs_rojo = rojo;
    }

    /// Whether the engine says the current project profile runs Rojo.
    pub fn profile_runs_rojo(&self) -> bool {
        self.profile_runs_rojo
    }

    /// Port for `task` if a preview is serving.
    pub fn port_for(&self, task: TaskId) -> Option<u16> {
        self.ports.get(&task).copied()
    }

    /// Message for `task`, if the last preview event was about it.
    pub fn message_for(&self, task: TaskId) -> Option<&str> {
        self.last_message
            .as_ref()
            .filter(|(id, _)| *id == task)
            .map(|(_, msg)| msg.as_str())
    }
}

/// Which recover button to show, and its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverButton {
    /// Requeue a held task.
    Requeue,
    /// Resubmit a failed task (same command as requeue; different label).
    SubmitAgain,
    /// Accept a held result.
    Accept,
    /// Discard the attempt.
    Discard,
}

impl RecoverButton {
    /// Label drawn on the button.
    pub fn label(self) -> &'static str {
        match self {
            Self::Requeue => "Requeue",
            Self::SubmitAgain => "Submit again",
            Self::Accept => "Accept",
            Self::Discard => "Discard",
        }
    }
}

/// Recover buttons that apply to a task state name (`held`, `failed`, …).
pub fn recover_buttons_for_state(state: &str) -> &'static [RecoverButton] {
    match state {
        "held" => &[
            RecoverButton::Requeue,
            RecoverButton::Accept,
            RecoverButton::Discard,
        ],
        "failed" => &[RecoverButton::SubmitAgain, RecoverButton::Discard],
        _ => &[],
    }
}

/// Mutable UI state for recover actions on the selected task.
#[derive(Debug, Clone, Default)]
pub struct RecoverPanelState {
    /// Task waiting for a second Discard click, and when the confirm started.
    confirm_discard: Option<(TaskId, Instant)>,
    /// Last [`swarm_engine::Event::TaskAction`] message, keyed by task.
    last_action: Option<(TaskId, String)>,
}

impl RecoverPanelState {
    /// Record a TaskAction event from the engine.
    pub fn apply_task_action(&mut self, task: TaskId, message: String) {
        if self
            .confirm_discard
            .as_ref()
            .is_some_and(|(id, _)| *id == task)
        {
            self.confirm_discard = None;
        }
        self.last_action = Some((task, message));
    }

    /// Message for `task`, if the last action was about it.
    pub fn message_for(&self, task: TaskId) -> Option<&str> {
        self.last_action
            .as_ref()
            .filter(|(id, _)| *id == task)
            .map(|(_, msg)| msg.as_str())
    }

    /// Clear pending discard confirm (e.g. when selection changes).
    pub fn clear_confirm(&mut self) {
        self.confirm_discard = None;
    }

    fn discard_confirm_active(&mut self, task: TaskId) -> bool {
        match self.confirm_discard {
            Some((id, at)) if id == task && at.elapsed() < DISCARD_CONFIRM => true,
            Some(_) => {
                self.confirm_discard = None;
                false
            }
            None => false,
        }
    }

    fn begin_discard_confirm(&mut self, task: TaskId) {
        self.confirm_discard = Some((task, Instant::now()));
    }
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
    let mut text = format!("{}  {prompt}", task.id);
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

/// Side panel: selected task details, recover buttons, and that task's events.
pub fn show_detail_panel(
    ui: &mut egui::Ui,
    tasks: &[TaskRow],
    events: &[EventRow],
    selected: Option<TaskId>,
    recover: &mut RecoverPanelState,
    preview: &PreviewPanelState,
) -> Option<BoardAction> {
    let id = selected?;
    let mut action = None;
    egui::Panel::right("task_detail")
        .default_size(280.0)
        .show(ui, |ui| {
            ui.heading("Task");
            ui.separator();
            match tasks.iter().find(|t| t.id == id) {
                Some(task) => {
                    ui.label(format!("id: {}", task.id));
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
                    if let Some(next) = show_preview_button(ui, task, preview) {
                        action = Some(next);
                    }
                    if let Some(next) = show_recover_buttons(ui, task, recover) {
                        action = Some(next);
                    }
                }
                None => {
                    ui.weak(format!("Task {} is gone.", id));
                    recover.clear_confirm();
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
    action
}

fn show_preview_button(
    ui: &mut egui::Ui,
    task: &TaskRow,
    preview: &PreviewPanelState,
) -> Option<BoardAction> {
    let state = preview_button_state(task, preview.profile_runs_rojo(), preview.port_for(task.id));
    ui.add_space(8.0);
    ui.heading("Preview");
    ui.separator();
    let mut action = None;
    let response = ui.add_enabled(state.enabled, egui::Button::new(&state.label));
    if let Some(tip) = &state.tooltip {
        response.clone().on_disabled_hover_text(tip);
    }
    if response.clicked() {
        action = Some(if state.running {
            BoardAction::StopPreview(task.id)
        } else {
            BoardAction::StartPreview(task.id)
        });
    }
    if let Some(msg) = preview.message_for(task.id) {
        let color = if msg == "stopped" || msg.starts_with("serving on port ") {
            egui::Color32::from_rgb(140, 140, 140)
        } else {
            egui::Color32::from_rgb(180, 180, 100)
        };
        ui.colored_label(color, msg);
    }
    action
}

fn show_recover_buttons(
    ui: &mut egui::Ui,
    task: &TaskRow,
    recover: &mut RecoverPanelState,
) -> Option<BoardAction> {
    let buttons = recover_buttons_for_state(&task.state);
    if buttons.is_empty() {
        recover.clear_confirm();
        return None;
    }

    ui.add_space(8.0);
    ui.heading("Recover");
    ui.separator();
    let mut action = None;
    ui.horizontal(|ui| {
        for button in buttons {
            match *button {
                RecoverButton::Discard => {
                    if recover.discard_confirm_active(task.id) {
                        if ui.button("Really discard?").clicked() {
                            recover.clear_confirm();
                            action = Some(BoardAction::Discard(task.id));
                        }
                    } else if ui.button(button.label()).clicked() {
                        recover.begin_discard_confirm(task.id);
                    }
                }
                RecoverButton::Requeue | RecoverButton::SubmitAgain => {
                    if ui.button(button.label()).clicked() {
                        action = Some(BoardAction::Requeue(task.id));
                    }
                }
                RecoverButton::Accept => {
                    if ui.button(button.label()).clicked() {
                        action = Some(BoardAction::Accept(task.id));
                    }
                }
            }
        }
    });
    if let Some(msg) = recover.message_for(task.id) {
        ui.colored_label(egui::Color32::from_rgb(180, 180, 100), msg);
    }
    action
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn task(state: &str, has_worktree: bool) -> TaskRow {
        TaskRow {
            id: TaskId(7),
            prompt: "preview me".into(),
            state: state.into(),
            reason: None,
            agent_id: None,
            branch: None,
            has_worktree,
            parent_id: None,
            subtask_title: None,
            depends_on: Vec::new(),
            owns: Vec::new(),
            resources: Vec::new(),
        }
    }

    #[test]
    fn recover_buttons_match_held_and_failed() {
        assert_eq!(
            recover_buttons_for_state("held"),
            &[
                RecoverButton::Requeue,
                RecoverButton::Accept,
                RecoverButton::Discard,
            ]
        );
        assert_eq!(
            recover_buttons_for_state("failed"),
            &[RecoverButton::SubmitAgain, RecoverButton::Discard]
        );
        assert!(recover_buttons_for_state("queued").is_empty());
        assert!(recover_buttons_for_state("running").is_empty());
        assert!(recover_buttons_for_state("reviewing").is_empty());
        assert!(recover_buttons_for_state("merged").is_empty());
        assert_eq!(RecoverButton::SubmitAgain.label(), "Submit again");
        assert_eq!(RecoverButton::Requeue.label(), "Requeue");
    }

    #[test]
    fn preview_button_disabled_without_worktree_or_rojo_profile() {
        let running = task("running", false);
        let state = preview_button_state(&running, false, None);
        assert!(!state.enabled);
        assert_eq!(state.label, "Preview");
        assert!(
            state
                .tooltip
                .as_deref()
                .is_some_and(|t| t.contains("worktree") && t.contains("Rojo")),
            "{:?}",
            state.tooltip
        );

        let queued = task("queued", true);
        let state = preview_button_state(&queued, false, None);
        assert!(!state.enabled);
        assert!(
            state
                .tooltip
                .as_deref()
                .is_some_and(|t| t.contains("running, reviewing, or held") && t.contains("Rojo")),
            "{:?}",
            state.tooltip
        );
    }

    #[test]
    fn preview_button_shows_stop_label_with_port() {
        let running = task("running", true);
        let state = preview_button_state(&running, false, Some(34873));
        assert!(state.enabled);
        assert!(state.running);
        assert_eq!(state.label, "Stop preview (:34873)");
    }

    #[test]
    fn preview_button_enabled_for_held_task_with_worktree_when_profile_runs_rojo() {
        let held = task("held", true);
        let state = preview_button_state(&held, true, None);
        assert!(state.enabled, "{:?}", state.tooltip);
        assert_eq!(state.label, "Preview");
        assert!(!state.running);
    }

    #[test]
    fn preview_button_disabled_until_engine_reports_rojo_profile() {
        let held = task("held", true);
        let state = preview_button_state(&held, false, None);
        assert!(!state.enabled);
        assert_eq!(
            state.tooltip.as_deref(),
            Some("set a project profile that runs Rojo")
        );
    }

    #[test]
    fn preview_panel_stores_preview_available() {
        let mut preview = PreviewPanelState::default();
        assert!(!preview.profile_runs_rojo());
        preview.apply_preview_available(true);
        assert!(preview.profile_runs_rojo());
        preview.apply_preview_available(false);
        assert!(!preview.profile_runs_rojo());
    }
}
