//! Run bar: start/stop the inbox runner from the app.

use std::path::PathBuf;

use swarm_engine::Command;

/// Session-remembered fields and runner status for the run bar.
#[derive(Debug, Clone)]
pub struct RunBarState {
    /// Game repo path.
    pub repo: String,
    /// Target branch.
    pub target: String,
    /// Optional project profile path.
    pub profile: String,
    /// Optional worktree root.
    pub worktree_root: String,
    /// Whether the engine reports a runner as active.
    pub running: bool,
    /// Status text from [`swarm_engine::Event::RunnerState`].
    pub status: String,
}

impl Default for RunBarState {
    fn default() -> Self {
        Self {
            repo: String::new(),
            target: "main".into(),
            profile: String::new(),
            worktree_root: String::new(),
            running: false,
            status: "idle".into(),
        }
    }
}

impl RunBarState {
    /// Apply a runner-state event from the engine.
    pub fn set_runner_state(&mut self, running: bool, message: String) {
        self.running = running;
        self.status = message;
    }
}

/// Validate the run-bar form into a [`Command::StartRunner`], or an error string.
pub fn validate_start(state: &RunBarState) -> Result<Command, String> {
    let repo = state.repo.trim();
    if repo.is_empty() {
        return Err("repo path is required".into());
    }
    let target = state.target.trim();
    if target.is_empty() {
        return Err("target branch is required".into());
    }
    let profile = optional_path(&state.profile);
    let worktree_root = optional_path(&state.worktree_root);
    Ok(Command::StartRunner {
        repo: PathBuf::from(repo),
        target: target.to_owned(),
        profile,
        worktree_root,
    })
}

/// Trimmed path when non-empty, else `None`.
pub fn optional_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// User action from the top run bar.
pub(crate) enum RunBarAction {
    /// Send a runner command to the engine.
    Command(Command),
    /// Reopen the first-run setup wizard.
    OpenWizard,
}

/// Draw the run bar. Returns an action when Start, Stop, or Setup wizard is clicked.
pub(crate) fn show_run_bar(ui: &mut egui::Ui, state: &mut RunBarState) -> Option<RunBarAction> {
    let mut action = None;
    egui::Panel::top("run_bar").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.heading("Run");
            ui.separator();
            ui.label("repo");
            ui.add(
                egui::TextEdit::singleline(&mut state.repo)
                    .desired_width(220.0)
                    .hint_text(r"C:\game"),
            );
            ui.label("target");
            ui.add(
                egui::TextEdit::singleline(&mut state.target)
                    .desired_width(80.0)
                    .hint_text("main"),
            );
            ui.label("profile");
            ui.add(
                egui::TextEdit::singleline(&mut state.profile)
                    .desired_width(140.0)
                    .hint_text("optional"),
            );
            ui.label("worktrees");
            ui.add(
                egui::TextEdit::singleline(&mut state.worktree_root)
                    .desired_width(140.0)
                    .hint_text("optional"),
            );

            if state.running {
                if ui.button("Stop").clicked() {
                    action = Some(RunBarAction::Command(Command::StopRunner));
                }
            } else if ui.button("Start").clicked() {
                match validate_start(state) {
                    Ok(cmd) => action = Some(RunBarAction::Command(cmd)),
                    Err(err) => state.status = err,
                }
            }

            ui.separator();
            let status_color = if state.running {
                egui::Color32::from_rgb(80, 160, 100)
            } else {
                egui::Color32::from_rgb(160, 160, 160)
            };
            ui.colored_label(status_color, &state.status);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Setup wizard").clicked() {
                    action = Some(RunBarAction::OpenWizard);
                }
            });
        });
    });
    action
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn validate_start_requires_repo_and_target() {
        let mut state = RunBarState::default();
        assert!(validate_start(&state).unwrap_err().contains("repo"));
        state.repo = r"C:\game".into();
        state.target.clear();
        assert!(validate_start(&state).unwrap_err().contains("target"));
        state.target = "main".into();
        let Command::StartRunner {
            repo,
            target,
            profile,
            worktree_root,
        } = validate_start(&state).unwrap()
        else {
            panic!("expected StartRunner");
        };
        assert_eq!(repo, PathBuf::from(r"C:\game"));
        assert_eq!(target, "main");
        assert!(profile.is_none());
        assert!(worktree_root.is_none());
    }

    #[test]
    fn optional_path_trims_and_empty_is_none() {
        assert_eq!(optional_path("  "), None);
        assert_eq!(optional_path(""), None);
        assert_eq!(
            optional_path("  C:\\swarm-wt  "),
            Some(PathBuf::from(r"C:\swarm-wt"))
        );
    }

    #[test]
    fn set_runner_state_updates_fields() {
        let mut state = RunBarState::default();
        state.set_runner_state(true, "running".into());
        assert!(state.running);
        assert_eq!(state.status, "running");
        state.set_runner_state(false, "done".into());
        assert!(!state.running);
        assert_eq!(state.status, "done");
    }
}
