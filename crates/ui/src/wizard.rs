//! First-run setup wizard: check tools, pick game repo & profile, add agents, log in,
//! choose the orchestrator.
//!
//! Every step can be skipped, nothing blocks the UI, and all side effects are sent as
//! [`swarm_engine::Command`]s.

use std::collections::HashMap;
use std::path::PathBuf;

use swarm_engine::{AgentRow, Command, DoctorReport, DoctorStatus, LOGIN_STATUS_CHECKING};

use crate::agents::{
    AgentsPanelState, format_agent_title, login_command, show_add_form_with_salt,
    status_is_logged_in,
};
use crate::run_bar::optional_path;

/// Ordered steps of the first-run wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    /// Step 1: check Git, Roblox tools, and agent CLIs (`Command::RunDoctor`).
    CheckTools,
    /// Step 2: choose the game repository folder and project profile (`Command::InspectRepo`).
    GameRepo,
    /// Step 3: add one or more agents (`Command::AddAgent`).
    AddAgents,
    /// Step 4: log each agent into its provider CLI (`Command::OpenLogin` / `Command::CheckLogin`).
    LogIn,
    /// Step 5: choose the orchestrator agent (`Command::SetOrchestrator`) and finish.
    Orchestrator,
}

impl WizardStep {
    /// All steps in display order.
    pub const ALL: [Self; 5] = [
        Self::CheckTools,
        Self::GameRepo,
        Self::AddAgents,
        Self::LogIn,
        Self::Orchestrator,
    ];

    /// Zero-based step index.
    pub fn index(self) -> usize {
        match self {
            Self::CheckTools => 0,
            Self::GameRepo => 1,
            Self::AddAgents => 2,
            Self::LogIn => 3,
            Self::Orchestrator => 4,
        }
    }

    /// Short title shown in the step indicator and header.
    pub fn title(self) -> &'static str {
        match self {
            Self::CheckTools => "1. Check tools",
            Self::GameRepo => "2. Game repo",
            Self::AddAgents => "3. Add agents",
            Self::LogIn => "4. Log in",
            Self::Orchestrator => "5. Orchestrator",
        }
    }

    /// Previous step, or `None` on the first step.
    pub fn prev(self) -> Option<Self> {
        match self {
            Self::CheckTools => None,
            Self::GameRepo => Some(Self::CheckTools),
            Self::AddAgents => Some(Self::GameRepo),
            Self::LogIn => Some(Self::AddAgents),
            Self::Orchestrator => Some(Self::LogIn),
        }
    }

    /// Next step, or `None` on the last step.
    pub fn next(self) -> Option<Self> {
        match self {
            Self::CheckTools => Some(Self::GameRepo),
            Self::GameRepo => Some(Self::AddAgents),
            Self::AddAgents => Some(Self::LogIn),
            Self::LogIn => Some(Self::Orchestrator),
            Self::Orchestrator => None,
        }
    }
}

/// Result of [`swarm_engine::Event::RepoInspected`] rendered in step 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInspectionView {
    /// Folder path that was inspected.
    pub path: PathBuf,
    /// Whether Git recognises it as a repository.
    pub is_git_repo: bool,
    /// Whether `default.project.json` was found.
    pub has_rojo_project: bool,
    /// Human-readable summary from the engine.
    pub message: String,
}

/// Mutable state machine for the first-run wizard.
#[derive(Debug, Clone)]
pub struct WizardState {
    /// Whether the wizard panel is currently shown instead of the board.
    pub open: bool,
    /// Whether the initial [`swarm_engine::Event::Setup`] has been received.
    pub setup_received: bool,
    /// Last `first_run_done` value reported by or saved to the engine.
    pub first_run_done: bool,
    /// Current step.
    pub step: WizardStep,
    /// Latest doctor report, if any.
    pub doctor_report: Option<DoctorReport>,
    /// Whether a doctor run is currently in flight.
    pub doctor_running: bool,
    /// Text field for the game repo path.
    pub repo: String,
    /// Whether a repo inspection is currently in flight.
    pub inspecting_repo: bool,
    /// Last repo inspection result.
    pub repo_inspection: Option<RepoInspectionView>,
    /// Profile names reported by [`swarm_engine::Event::Profiles`].
    pub available_profiles: Vec<String>,
    /// Selected project profile name (`None` = no project checks).
    pub selected_profile: Option<String>,
}

impl Default for WizardState {
    fn default() -> Self {
        Self {
            open: false,
            setup_received: false,
            first_run_done: false,
            step: WizardStep::CheckTools,
            doctor_report: None,
            doctor_running: false,
            repo: String::new(),
            inspecting_repo: false,
            repo_inspection: None,
            available_profiles: Vec::new(),
            selected_profile: None,
        }
    }
}

impl WizardState {
    /// Apply [`swarm_engine::Event::Setup`]. On the first setup event, opens the wizard if
    /// `first_run_done` is false or neither agents nor repo are configured, and returns any
    /// initial commands (such as [`Command::RunDoctor`]).
    pub fn apply_setup(
        &mut self,
        repo: Option<PathBuf>,
        profile: Option<String>,
        first_run_done: bool,
        agents_empty: bool,
    ) -> Vec<Command> {
        let is_first = !self.setup_received;
        self.setup_received = true;
        self.first_run_done = first_run_done;
        if let Some(ref path) = repo {
            self.repo = path.to_string_lossy().into_owned();
        }
        self.selected_profile = profile;

        if is_first && (!first_run_done || (agents_empty && repo.is_none())) {
            self.open = true;
            self.step = WizardStep::CheckTools;
            if self.doctor_report.is_none() && !self.doctor_running {
                return vec![self.request_doctor()];
            }
        }
        Vec::new()
    }

    /// Apply [`swarm_engine::Event::Profiles`].
    pub fn apply_profiles(&mut self, profiles: Vec<String>) {
        self.available_profiles = profiles;
    }

    /// Apply [`swarm_engine::Event::Doctor`].
    pub fn apply_doctor(&mut self, report: DoctorReport) {
        self.doctor_running = false;
        self.doctor_report = Some(report);
    }

    /// Apply [`swarm_engine::Event::RepoInspected`].
    pub fn apply_repo_inspected(
        &mut self,
        path: PathBuf,
        is_git_repo: bool,
        has_rojo_project: bool,
        message: String,
    ) {
        self.inspecting_repo = false;
        if has_rojo_project
            && self.selected_profile.is_none()
            && self.available_profiles.iter().any(|p| p == "roblox")
        {
            self.selected_profile = Some("roblox".into());
        }
        self.repo_inspection = Some(RepoInspectionView {
            path,
            is_git_repo,
            has_rojo_project,
            message,
        });
    }

    /// Reopen the wizard from the app menu/bar at step 1 and run doctor.
    pub fn reopen(&mut self) -> Vec<Command> {
        self.open = true;
        self.step = WizardStep::CheckTools;
        vec![self.request_doctor()]
    }

    /// Mark doctor as running and build [`Command::RunDoctor`].
    pub fn request_doctor(&mut self) -> Command {
        self.doctor_running = true;
        Command::RunDoctor {
            repo: optional_path(&self.repo),
        }
    }

    /// Build [`Command::InspectRepo`] if the repo text field is non-empty.
    pub fn request_inspect_repo(&mut self) -> Option<Command> {
        let path = optional_path(&self.repo)?;
        self.inspecting_repo = true;
        Some(Command::InspectRepo { path })
    }

    /// Move to the previous step, if any.
    pub fn back(&mut self) {
        if let Some(prev) = self.step.prev() {
            self.step = prev;
        }
    }

    /// Advance to the next step, or finish when on the last step.
    pub fn advance(&mut self) -> Vec<Command> {
        if let Some(next) = self.step.next() {
            self.step = next;
            Vec::new()
        } else {
            self.finish()
        }
    }

    /// Skip the current step (advances to next, or finishes on the last step).
    pub fn skip_step(&mut self) -> Vec<Command> {
        self.advance()
    }

    /// Skip the rest of the wizard, mark first run done, and return [`Command::SaveSetup`].
    pub fn skip_wizard(&mut self) -> Vec<Command> {
        self.finish()
    }

    /// Close the wizard, persist settings with `first_run_done = true`, and return the command.
    pub fn finish(&mut self) -> Vec<Command> {
        self.open = false;
        self.first_run_done = true;
        vec![Command::SaveSetup {
            repo: optional_path(&self.repo),
            profile: self.selected_profile.clone(),
            first_run_done: true,
        }]
    }

    /// Build [`Command::SetOrchestrator`] for the chosen agent (or `None` to clear).
    pub fn select_orchestrator(&self, id: Option<String>) -> Command {
        Command::SetOrchestrator { id }
    }
}

/// Short label for a [`DoctorStatus`] cell.
pub fn doctor_status_label(status: DoctorStatus) -> &'static str {
    match status {
        DoctorStatus::Ok => "OK",
        DoctorStatus::Warn => "Warn",
        DoctorStatus::Missing => "Missing",
        DoctorStatus::Fail => "Fail",
    }
}

/// Colour for a [`DoctorStatus`] cell.
pub fn doctor_status_color(status: DoctorStatus) -> egui::Color32 {
    match status {
        DoctorStatus::Ok => egui::Color32::from_rgb(80, 180, 100),
        DoctorStatus::Warn => egui::Color32::from_rgb(210, 170, 60),
        DoctorStatus::Missing => egui::Color32::from_rgb(220, 90, 90),
        DoctorStatus::Fail => egui::Color32::from_rgb(220, 80, 80),
    }
}

/// Agents whose last known login status is `"logged in"`.
pub fn logged_in_agents<'a>(
    agents: &'a [AgentRow],
    login_status: &HashMap<String, String>,
) -> Vec<&'a AgentRow> {
    agents
        .iter()
        .filter(|a| {
            login_status
                .get(&a.id)
                .is_some_and(|s| status_is_logged_in(s))
        })
        .collect()
}

/// Render the full-window first-run wizard panel. Returns commands to send to the engine.
pub fn show_wizard(
    ui: &mut egui::Ui,
    state: &mut WizardState,
    agents: &[AgentRow],
    agents_panel: &mut AgentsPanelState,
) -> Vec<Command> {
    let mut commands = Vec::new();
    egui::CentralPanel::default().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.heading("Project Swarm — Setup");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Skip setup").clicked() {
                    commands.extend(state.skip_wizard());
                }
            });
        });
        ui.separator();

        // Step breadcrumb bar (clickable so users can jump freely).
        ui.horizontal_wrapped(|ui| {
            for step in WizardStep::ALL {
                let selected = state.step == step;
                if ui.selectable_label(selected, step.title()).clicked() {
                    state.step = step;
                }
                if step.next().is_some() {
                    ui.weak("›");
                }
            }
        });
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("wizard-body")
            .auto_shrink([false, false])
            .show(ui, |ui| match state.step {
                WizardStep::CheckTools => show_step_doctor(ui, state, &mut commands),
                WizardStep::GameRepo => show_step_repo(ui, state, &mut commands),
                WizardStep::AddAgents => {
                    show_step_add_agents(ui, agents, agents_panel, &mut commands);
                }
                WizardStep::LogIn => show_step_login(ui, agents, agents_panel, &mut commands),
                WizardStep::Orchestrator => {
                    show_step_orchestrator(ui, state, agents, agents_panel, &mut commands);
                }
            });

        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(state.step.prev().is_some(), egui::Button::new("Back"))
                .clicked()
            {
                state.back();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if state.step.next().is_some() {
                    if ui.button("Next").clicked() {
                        commands.extend(state.advance());
                    }
                    if ui.button("Skip").clicked() {
                        commands.extend(state.skip_step());
                    }
                } else {
                    if ui.button("Finish").clicked() {
                        commands.extend(state.finish());
                    }
                    if ui.button("Skip").clicked() {
                        commands.extend(state.skip_step());
                    }
                }
            });
        });
    });
    commands
}

fn show_step_doctor(ui: &mut egui::Ui, state: &mut WizardState, commands: &mut Vec<Command>) {
    ui.heading("Check tools");
    ui.label(
        "Swarm uses Git (2.38+), optional Roblox tools (Rojo, selene, stylua), and the AI agent \
         CLIs you plan to use. Missing tools can be installed now or later.",
    );
    ui.add_space(6.0);

    ui.horizontal(|ui| {
        if ui
            .add_enabled(!state.doctor_running, egui::Button::new("Run again"))
            .clicked()
        {
            commands.push(state.request_doctor());
        }
        if state.doctor_running {
            ui.weak("Checking tools…");
        }
    });
    ui.add_space(8.0);

    let Some(report) = state.doctor_report.as_ref() else {
        if !state.doctor_running {
            ui.weak("Click Run again to check installed tools.");
        }
        return;
    };

    egui::Grid::new("wizard-doctor-grid")
        .striped(true)
        .spacing([16.0, 6.0])
        .show(ui, |ui| {
            ui.strong("Tool");
            ui.strong("Status");
            ui.strong("Version");
            ui.strong("Details");
            ui.strong("Install hint");
            ui.end_row();

            for item in &report.items {
                ui.label(&item.name);
                ui.colored_label(
                    doctor_status_color(item.status),
                    doctor_status_label(item.status),
                );
                ui.label(item.version.as_deref().unwrap_or("—"));
                ui.label(&item.detail);
                ui.add(
                    egui::Label::new(egui::RichText::new(&item.install_hint).monospace())
                        .selectable(true),
                );
                ui.end_row();
            }
        });
}

fn show_step_repo(ui: &mut egui::Ui, state: &mut WizardState, commands: &mut Vec<Command>) {
    ui.heading("Game repository & profile");
    ui.label("Enter the path to your Git game repository and choose a project profile.");
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.label("Repo path");
        ui.add(
            egui::TextEdit::singleline(&mut state.repo)
                .desired_width(420.0)
                .hint_text(r"C:\path\to\my-game"),
        );
        let can_check = !state.repo.trim().is_empty() && !state.inspecting_repo;
        if ui
            .add_enabled(can_check, egui::Button::new("Check"))
            .clicked()
            && let Some(cmd) = state.request_inspect_repo()
        {
            commands.push(cmd);
        }
    });

    if state.inspecting_repo {
        ui.weak("Inspecting folder…");
    } else if let Some(info) = state.repo_inspection.as_ref() {
        let color = if info.is_git_repo {
            egui::Color32::from_rgb(80, 180, 100)
        } else {
            egui::Color32::from_rgb(220, 90, 90)
        };
        ui.colored_label(color, &info.message);
        ui.weak(format!(
            "Checked {} — Git repo: {} · Rojo project: {}",
            info.path.display(),
            if info.is_git_repo { "yes" } else { "no" },
            if info.has_rojo_project { "yes" } else { "no" },
        ));
    }

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.label("Profile");
        let selected_text = state
            .selected_profile
            .as_deref()
            .unwrap_or("None (no project checks)");
        egui::ComboBox::from_id_salt("wizard-profile")
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.selected_profile,
                    None,
                    "None (no project checks)",
                );
                for profile in &state.available_profiles {
                    ui.selectable_value(
                        &mut state.selected_profile,
                        Some(profile.clone()),
                        profile.as_str(),
                    );
                }
            });
    });
    if state.available_profiles.is_empty() {
        ui.weak("No shipped profiles were found in the profiles/ folder.");
    }
}

fn show_step_add_agents(
    ui: &mut egui::Ui,
    agents: &[AgentRow],
    agents_panel: &mut AgentsPanelState,
    commands: &mut Vec<Command>,
) {
    ui.heading("Add agents");
    ui.label(
        "Each agent is one subscription login with its own isolated profile folder. Add as many \
         as you want.",
    );
    ui.add_space(8.0);

    show_add_form_with_salt(ui, agents_panel, "wizard-add-provider", commands);

    ui.add_space(12.0);
    ui.separator();
    ui.strong(format!("Configured agents ({})", agents.len()));
    if agents.is_empty() {
        ui.weak("No agents added yet.");
    } else {
        for agent in agents {
            ui.label(format_agent_title(agent));
        }
    }
}

fn show_step_login(
    ui: &mut egui::Ui,
    agents: &[AgentRow],
    agents_panel: &mut AgentsPanelState,
    commands: &mut Vec<Command>,
) {
    ui.heading("Log in");
    ui.label("Sign each agent into its provider CLI. Swarm never reads or stores tokens itself.");
    ui.add_space(8.0);

    if agents.is_empty() {
        ui.weak("No agents configured yet. Go Back to add one, or Skip this step.");
        return;
    }

    if ui.button("Check all").clicked() {
        for agent in agents {
            let checking = agents_panel
                .login_status
                .get(&agent.id)
                .is_some_and(|s| s == LOGIN_STATUS_CHECKING);
            if !checking {
                agents_panel.set_login_status(agent.id.clone(), LOGIN_STATUS_CHECKING.into());
                commands.push(Command::CheckLogin {
                    id: agent.id.clone(),
                });
            }
        }
    }
    ui.add_space(8.0);

    for agent in agents {
        let status = agents_panel
            .login_status
            .get(&agent.id)
            .cloned()
            .unwrap_or_else(|| "not checked".into());
        let checking = status == LOGIN_STATUS_CHECKING;
        let window_open = agents_panel.login_window_open.contains(&agent.id);
        let logged_in = status_is_logged_in(&status);

        ui.strong(format_agent_title(agent));
        ui.horizontal(|ui| {
            let status_color = if logged_in {
                egui::Color32::from_rgb(80, 180, 100)
            } else {
                egui::Color32::from_rgb(180, 180, 180)
            };
            ui.colored_label(status_color, format!("status: {status}"));
            if ui
                .add_enabled(!checking, egui::Button::new("Check"))
                .clicked()
            {
                agents_panel.set_login_status(agent.id.clone(), LOGIN_STATUS_CHECKING.into());
                commands.push(Command::CheckLogin {
                    id: agent.id.clone(),
                });
            }
            let login_label = if logged_in { "Log in again" } else { "Log in" };
            if ui
                .add_enabled(!window_open, egui::Button::new(login_label))
                .clicked()
            {
                commands.push(Command::OpenLogin {
                    id: agent.id.clone(),
                });
            }
        });
        if let Some(msg) = agents_panel.login_window_message.get(&agent.id) {
            ui.weak(format!("login window: {msg}"));
        }
        ui.add(
            egui::Label::new(egui::RichText::new(login_command(&agent.id)).monospace())
                .selectable(true),
        );
        ui.add_space(8.0);
    }
}

fn show_step_orchestrator(
    ui: &mut egui::Ui,
    state: &WizardState,
    agents: &[AgentRow],
    agents_panel: &mut AgentsPanelState,
    commands: &mut Vec<Command>,
) {
    ui.heading("Choose the orchestrator");
    ui.label(
        "The orchestrator triages tasks, plans multi-part work, and reviews finished diffs. Pick \
         one logged-in agent, or click Finish to leave it unset.",
    );
    ui.add_space(8.0);

    if agents.is_empty() {
        ui.weak("No agents configured yet. You can still click Finish and add agents later.");
        return;
    }

    let ready = logged_in_agents(agents, &agents_panel.login_status);
    if ready.is_empty() {
        ui.colored_label(
            egui::Color32::from_rgb(210, 170, 60),
            "No agents are confirmed logged in yet. Go Back to log in or click Check login below.",
        );
        ui.add_space(4.0);
    } else {
        ui.strong("Logged-in agents");
        for agent in &ready {
            ui.horizontal(|ui| {
                let label = format_agent_title(agent);
                if ui.selectable_label(agent.is_orchestrator, label).clicked()
                    && !agent.is_orchestrator
                {
                    commands.push(state.select_orchestrator(Some(agent.id.clone())));
                }
                if agent.is_orchestrator {
                    ui.colored_label(egui::Color32::from_rgb(80, 180, 100), "selected");
                }
            });
        }
        ui.add_space(8.0);
    }

    let others: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| !ready.iter().any(|r| r.id == a.id))
        .collect();
    if !others.is_empty() {
        ui.weak("Other agents (not confirmed logged in)");
        for agent in others {
            let status = agents_panel
                .login_status
                .get(&agent.id)
                .map_or_else(|| "not checked".to_owned(), String::clone);
            let checking = status == LOGIN_STATUS_CHECKING;
            ui.horizontal(|ui| {
                ui.weak(format!("{} — {status}", format_agent_title(agent)));
                if ui
                    .add_enabled(!checking, egui::Button::new("Check login"))
                    .clicked()
                {
                    agents_panel.set_login_status(agent.id.clone(), LOGIN_STATUS_CHECKING.into());
                    commands.push(Command::CheckLogin {
                        id: agent.id.clone(),
                    });
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

    use swarm_engine::DoctorItem;

    use super::*;

    fn sample_agent(id: &str, is_orchestrator: bool) -> AgentRow {
        AgentRow {
            id: id.into(),
            display_name: id.into(),
            provider: "claude".into(),
            is_orchestrator,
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

    #[test]
    fn auto_opens_when_first_run_not_done_and_requests_doctor() {
        let mut wizard = WizardState::default();
        let cmds = wizard.apply_setup(None, None, false, true);
        assert!(wizard.open);
        assert_eq!(wizard.step, WizardStep::CheckTools);
        assert!(wizard.doctor_running);
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Command::RunDoctor { repo: None }));
    }

    #[test]
    fn stays_closed_when_first_run_done_and_configured() {
        let mut wizard = WizardState::default();
        let cmds = wizard.apply_setup(
            Some(PathBuf::from(r"C:\game")),
            Some("roblox".into()),
            true,
            false,
        );
        assert!(!wizard.open);
        assert!(wizard.first_run_done);
        assert_eq!(wizard.repo, r"C:\game");
        assert_eq!(wizard.selected_profile.as_deref(), Some("roblox"));
        assert!(cmds.is_empty());
    }

    #[test]
    fn auto_opens_when_no_agents_and_no_repo_even_if_first_run_done() {
        let mut wizard = WizardState::default();
        let cmds = wizard.apply_setup(None, None, true, true);
        assert!(wizard.open);
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Command::RunDoctor { .. }));
    }

    #[test]
    fn step_transitions_back_next_and_skip() {
        let mut wizard = WizardState {
            open: true,
            ..WizardState::default()
        };
        assert_eq!(wizard.step, WizardStep::CheckTools);
        wizard.back();
        assert_eq!(wizard.step, WizardStep::CheckTools);

        assert!(wizard.advance().is_empty());
        assert_eq!(wizard.step, WizardStep::GameRepo);
        assert!(wizard.skip_step().is_empty());
        assert_eq!(wizard.step, WizardStep::AddAgents);
        assert!(wizard.advance().is_empty());
        assert_eq!(wizard.step, WizardStep::LogIn);
        assert!(wizard.advance().is_empty());
        assert_eq!(wizard.step, WizardStep::Orchestrator);

        wizard.back();
        assert_eq!(wizard.step, WizardStep::LogIn);
        assert!(wizard.advance().is_empty());
        assert_eq!(wizard.step, WizardStep::Orchestrator);

        // Next on the final step finishes and emits SaveSetup.
        let cmds = wizard.advance();
        assert!(!wizard.open);
        assert!(wizard.first_run_done);
        assert_eq!(cmds.len(), 1);
        assert!(matches!(
            cmds[0],
            Command::SaveSetup {
                repo: None,
                profile: None,
                first_run_done: true
            }
        ));
    }

    #[test]
    fn finish_and_skip_wizard_emit_save_setup() {
        let mut wizard = WizardState {
            open: true,
            repo: r"  C:\my-game  ".into(),
            selected_profile: Some("roblox".into()),
            ..WizardState::default()
        };
        let cmds = wizard.finish();
        assert!(!wizard.open);
        assert!(wizard.first_run_done);
        assert_eq!(cmds.len(), 1);
        let Command::SaveSetup {
            repo,
            profile,
            first_run_done,
        } = &cmds[0]
        else {
            panic!("expected SaveSetup");
        };
        assert_eq!(repo.as_ref(), Some(&PathBuf::from(r"C:\my-game")));
        assert_eq!(profile.as_deref(), Some("roblox"));
        assert!(*first_run_done);

        let cmds = wizard.reopen();
        assert!(wizard.open);
        assert_eq!(wizard.step, WizardStep::CheckTools);
        assert!(matches!(
            cmds.as_slice(),
            [Command::RunDoctor { repo: Some(p) }] if p == &PathBuf::from(r"C:\my-game")
        ));

        let cmds = wizard.skip_wizard();
        assert!(!wizard.open);
        assert!(matches!(
            cmds.as_slice(),
            [Command::SaveSetup {
                first_run_done: true,
                ..
            }]
        ));
    }

    #[test]
    fn inspect_repo_auto_selects_roblox_profile_and_orchestrator_command() {
        let mut wizard = WizardState::default();
        wizard.apply_profiles(vec!["roblox".into()]);
        assert!(wizard.request_inspect_repo().is_none());

        wizard.repo = r"C:\game".into();
        let cmd = wizard.request_inspect_repo().unwrap();
        assert!(wizard.inspecting_repo);
        assert!(matches!(
            cmd,
            Command::InspectRepo { path } if path.as_path() == std::path::Path::new(r"C:\game")
        ));

        wizard.apply_repo_inspected(
            PathBuf::from(r"C:\game"),
            true,
            true,
            "Git repository with Rojo project".into(),
        );
        assert!(!wizard.inspecting_repo);
        assert_eq!(wizard.selected_profile.as_deref(), Some("roblox"));

        let orch_cmd = wizard.select_orchestrator(Some("claude-1".into()));
        assert!(matches!(
            orch_cmd,
            Command::SetOrchestrator { id: Some(ref id) } if id == "claude-1"
        ));
    }

    #[test]
    fn doctor_and_logged_in_helpers_work() {
        let mut wizard = WizardState {
            doctor_running: true,
            ..WizardState::default()
        };
        wizard.apply_doctor(DoctorReport {
            items: vec![DoctorItem {
                name: "git".into(),
                status: DoctorStatus::Ok,
                version: Some("2.45.0".into()),
                detail: "Found on PATH.".into(),
                install_hint: "https://git-scm.com/downloads".into(),
            }],
        });
        assert!(!wizard.doctor_running);
        assert!(wizard.doctor_report.is_some());

        for (status, label) in [
            (DoctorStatus::Ok, "OK"),
            (DoctorStatus::Warn, "Warn"),
            (DoctorStatus::Missing, "Missing"),
            (DoctorStatus::Fail, "Fail"),
        ] {
            assert_eq!(doctor_status_label(status), label);
            let _ = doctor_status_color(status);
        }

        let agents = vec![sample_agent("a", true), sample_agent("b", false)];
        let mut login = HashMap::new();
        login.insert("a".into(), "logged in".into());
        login.insert("b".into(), "logged out".into());
        let ready = logged_in_agents(&agents, &login);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, "a");
    }
}
