//! Diff panel: virtualised monospace view of a task's branch diff.

use swarm_core::TaskId;
use swarm_engine::{Command, DiffBody};

/// Kind of one unified-diff line for colour / weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    /// File header (`diff --git`, `+++`, `---`, `index`, …).
    Header,
    /// Added line (`+…`, but not `+++`).
    Added,
    /// Removed line (`-…`, but not `---`).
    Removed,
    /// Hunk header (`@@ … @@`).
    Hunk,
    /// Context or other lines.
    Context,
}

/// Classify one line of a unified diff.
pub fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with("diff --git ")
        || line.starts_with("index ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("similarity index ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("copy from ")
        || line.starts_with("copy to ")
        || line.starts_with("Binary files ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
    {
        DiffLineKind::Header
    } else if line.starts_with("@@") {
        DiffLineKind::Hunk
    } else if line.starts_with('+') {
        DiffLineKind::Added
    } else if line.starts_with('-') {
        DiffLineKind::Removed
    } else {
        DiffLineKind::Context
    }
}

/// Colour for a classified diff line.
pub fn diff_line_color(kind: DiffLineKind) -> egui::Color32 {
    match kind {
        DiffLineKind::Header => egui::Color32::from_rgb(230, 230, 230),
        DiffLineKind::Added => egui::Color32::from_rgb(80, 180, 100),
        DiffLineKind::Removed => egui::Color32::from_rgb(220, 80, 80),
        DiffLineKind::Hunk => egui::Color32::from_rgb(120, 120, 120),
        DiffLineKind::Context => egui::Color32::from_rgb(190, 190, 190),
    }
}

/// Mutable UI state for the diff panel.
#[derive(Debug, Clone, Default)]
pub struct DiffPanelState {
    /// Task whose diff is shown (or being loaded).
    pub task: Option<TaskId>,
    /// Latest body from the engine, if any.
    pub body: Option<DiffBody>,
    /// Split lines for virtualised rendering (only when body is text).
    pub lines: Vec<String>,
    /// Waiting for [`swarm_engine::Event::Diff`] after a LoadDiff.
    pub loading: bool,
}

impl DiffPanelState {
    /// Clear selection and cached diff.
    pub fn clear(&mut self) {
        self.task = None;
        self.body = None;
        self.lines.clear();
        self.loading = false;
    }

    /// Mark that we asked the engine for `task`'s diff.
    pub fn begin_load(&mut self, task: TaskId) {
        self.task = Some(task);
        self.loading = true;
        // Keep the previous body until the new one arrives so the panel does not flash empty.
    }

    /// Apply a Diff event if it matches the pending/selected task.
    pub fn apply_event(&mut self, task: TaskId, body: DiffBody) {
        if self.task != Some(task) {
            return;
        }
        self.loading = false;
        self.lines.clear();
        if let DiffBody::Text(ref text) = body {
            self.lines = text.lines().map(str::to_owned).collect();
        }
        self.body = Some(body);
    }
}

/// Draw the Diff panel. Returns a [`Command::LoadDiff`] when Refresh is clicked.
pub fn show_diff_panel(ui: &mut egui::Ui, state: &mut DiffPanelState) -> Option<Command> {
    let mut refresh = None;
    egui::Panel::right("diff_panel")
        .default_size(360.0)
        .resizable(true)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Diff");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_refresh = state.task.is_some();
                    if ui
                        .add_enabled(can_refresh, egui::Button::new("Refresh"))
                        .clicked()
                        && let Some(task) = state.task
                    {
                        state.loading = true;
                        refresh = Some(Command::LoadDiff { task: task.0 });
                    }
                });
            });
            ui.separator();

            let Some(task) = state.task else {
                ui.weak("Select a task on the board to load its diff.");
                return;
            };

            ui.label(format!("task #{}", task.0));
            if state.loading {
                ui.weak("Loading…");
            }

            match state.body.as_ref() {
                None if state.loading => {}
                None => {
                    ui.weak("No diff loaded yet.");
                }
                Some(DiffBody::Unavailable(msg)) => {
                    ui.colored_label(egui::Color32::from_rgb(200, 140, 60), msg);
                }
                Some(DiffBody::Text(_)) => {
                    if state.lines.is_empty() {
                        ui.weak("(empty diff)");
                        return;
                    }
                    ui.style_mut().override_font_id = Some(egui::FontId::monospace(12.0));
                    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                    let total = state.lines.len();
                    egui::ScrollArea::both()
                        .id_salt("diff-scroll")
                        .auto_shrink([false, false])
                        .show_rows(ui, row_height, total, |ui, row_range| {
                            for row in row_range {
                                let Some(line) = state.lines.get(row) else {
                                    continue;
                                };
                                let kind = classify_diff_line(line);
                                let mut rich = egui::RichText::new(line.as_str())
                                    .monospace()
                                    .color(diff_line_color(kind));
                                if kind == DiffLineKind::Header {
                                    rich = rich.strong();
                                }
                                ui.label(rich);
                            }
                        });
                }
            }
        });
    refresh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_diff_line_kinds() {
        assert_eq!(
            classify_diff_line("diff --git a/x b/x"),
            DiffLineKind::Header
        );
        assert_eq!(
            classify_diff_line("index abc..def 100644"),
            DiffLineKind::Header
        );
        assert_eq!(classify_diff_line("--- a/x"), DiffLineKind::Header);
        assert_eq!(classify_diff_line("+++ b/x"), DiffLineKind::Header);
        assert_eq!(classify_diff_line("@@ -1,2 +1,3 @@ fn"), DiffLineKind::Hunk);
        assert_eq!(classify_diff_line("+added"), DiffLineKind::Added);
        assert_eq!(classify_diff_line("-removed"), DiffLineKind::Removed);
        assert_eq!(classify_diff_line(" context"), DiffLineKind::Context);
        assert_eq!(classify_diff_line(""), DiffLineKind::Context);
    }

    #[test]
    fn apply_event_ignores_other_tasks() {
        let mut state = DiffPanelState::default();
        state.begin_load(TaskId(1));
        state.apply_event(TaskId(2), DiffBody::Text("+x\n".into()));
        assert!(state.loading);
        assert!(state.body.is_none());
        state.apply_event(TaskId(1), DiffBody::Unavailable("gone".into()));
        assert!(!state.loading);
        assert_eq!(state.body, Some(DiffBody::Unavailable("gone".into())));
    }
}
