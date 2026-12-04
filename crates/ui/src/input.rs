//! Task inbox: Enter submits immediately; Shift+Enter inserts a newline.

/// Draw the multi-line task box. Returns `true` when the user submitted.
///
/// On submit the caller should clear `text` and set `focus` so the box stays ready.
/// Prefixes like `!quick` / `!plan` are left untouched — they are part of the prompt.
pub fn show_task_input(ui: &mut egui::Ui, text: &mut String, focus: &mut bool) -> bool {
    let mut submitted = false;

    ui.horizontal(|ui| {
        ui.label("Task");
    });

    let edit = egui::TextEdit::multiline(text)
        .hint_text("Type a task — Enter submits, Shift+Enter for a new line…")
        .desired_width(f32::INFINITY)
        .desired_rows(3)
        .return_key(Some(egui::KeyboardShortcut::new(
            egui::Modifiers::SHIFT,
            egui::Key::Enter,
        )));
    let response = ui.add(edit);

    if *focus {
        response.request_focus();
        *focus = false;
    }

    if response.has_focus() {
        let enter = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        if enter && !text.trim().is_empty() {
            submitted = true;
        }
    }

    ui.horizontal(|ui| {
        if ui.button("Submit").clicked() && !text.trim().is_empty() {
            submitted = true;
        }
        ui.weak("`!quick` / `!plan` skip triage when present.");
    });

    submitted
}
