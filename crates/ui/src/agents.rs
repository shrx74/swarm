//! Agents side panel: list, add, remove, orchestrator, login status.

use std::collections::{HashMap, HashSet};

use swarm_core::ProviderKind;
use swarm_engine::{AgentRow, Command, LOGIN_STATUS_CHECKING};

/// Concurrency caps the add form offers (store allows up to 16).
pub const ADD_CAP_MIN: u8 = 1;
/// Upper bound shown in the add form.
pub const ADD_CAP_MAX: u8 = 8;

/// Mutable UI state for the agents panel (forms, confirms, login cache).
#[derive(Debug, Clone)]
pub struct AgentsPanelState {
    /// Provider chosen in the add form.
    pub add_provider: ProviderKind,
    /// Id field.
    pub add_id: String,
    /// Display name field (optional).
    pub add_name: String,
    /// Concurrency cap (1–8).
    pub add_cap: u8,
    /// Optional model override.
    pub add_model: String,
    /// Orchestrator checkbox.
    pub add_orchestrator: bool,
    /// Inline validation message for the add form.
    pub add_error: Option<String>,
    /// Agent id waiting for remove confirmation, if any.
    pub confirm_remove: Option<String>,
    /// Last known login status per agent id.
    pub login_status: HashMap<String, String>,
    /// Agents whose interactive login console is currently open.
    pub login_window_open: HashSet<String>,
    /// Last [`swarm_engine::Event::LoginWindow`] message per agent.
    pub login_window_message: HashMap<String, String>,
}

impl Default for AgentsPanelState {
    fn default() -> Self {
        Self {
            add_provider: ProviderKind::Claude,
            add_id: String::new(),
            add_name: String::new(),
            add_cap: 1,
            add_model: String::new(),
            add_orchestrator: false,
            add_error: None,
            confirm_remove: None,
            login_status: HashMap::new(),
            login_window_open: HashSet::new(),
            login_window_message: HashMap::new(),
        }
    }
}

impl AgentsPanelState {
    /// Record a login-status event from the engine.
    pub fn set_login_status(&mut self, id: String, status: String) {
        self.login_status.insert(id, status);
    }

    /// Record a login-window lifecycle event from the engine.
    pub fn set_login_window(&mut self, id: String, message: String) {
        if message == "opened" {
            self.login_window_open.insert(id.clone());
        } else {
            self.login_window_open.remove(&id);
        }
        self.login_window_message.insert(id, message);
    }

    /// Drop cached status for agents that are no longer in the snapshot.
    pub fn prune_login_status(&mut self, agents: &[AgentRow]) {
        self.login_status
            .retain(|id, _| agents.iter().any(|a| a.id == *id));
        self.login_window_open
            .retain(|id| agents.iter().any(|a| a.id == *id));
        self.login_window_message
            .retain(|id, _| agents.iter().any(|a| a.id == *id));
        if let Some(pending) = self.confirm_remove.as_ref()
            && !agents.iter().any(|a| a.id == *pending)
        {
            self.confirm_remove = None;
        }
    }
}

/// Whether the cached status string means the agent is logged in.
pub fn status_is_logged_in(status: &str) -> bool {
    status == "logged in"
}

/// Validated fields ready to send as [`Command::AddAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidAddAgent {
    /// Agent id.
    pub id: String,
    /// Provider.
    pub provider: ProviderKind,
    /// Display name (may be empty → engine uses the id).
    pub display_name: String,
    /// Cap 1–8.
    pub concurrency_cap: u8,
    /// Model override.
    pub model: Option<String>,
    /// Orchestrator flag.
    pub orchestrator: bool,
}

/// Validate the add form. Returns a clear error string on failure.
pub fn validate_add_form(
    id: &str,
    display_name: &str,
    cap: u8,
    model: &str,
    provider: ProviderKind,
    orchestrator: bool,
) -> Result<ValidAddAgent, String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("id is required".into());
    }
    if let Err(e) = swarm_core::AgentId::new(id) {
        return Err(e.to_string());
    }
    if !(ADD_CAP_MIN..=ADD_CAP_MAX).contains(&cap) {
        return Err(format!(
            "concurrency cap must be {ADD_CAP_MIN}–{ADD_CAP_MAX}"
        ));
    }
    let name = display_name.trim();
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("display name must be at most 64 characters with no control characters".into());
    }
    let model = model.trim();
    let model = if model.is_empty() {
        None
    } else {
        let ok = model.len() <= 128
            && !model.starts_with('-')
            && model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:/[]=,".contains(c));
        if !ok {
            return Err(format!("model {model:?} is not a plain model name"));
        }
        Some(model.to_owned())
    };
    Ok(ValidAddAgent {
        id: id.to_owned(),
        provider,
        display_name: name.to_owned(),
        concurrency_cap: cap,
        model,
        orchestrator,
    })
}

/// CLI login command shown for copy-paste (login stays in swarm-cli for now).
pub fn login_command(agent_id: &str) -> String {
    format!("swarm-cli agent login {agent_id}")
}

/// Format estimated cost micros as a dollar string labelled for the UI (same rounding as CLI).
pub fn format_cost_usd(micros: u64) -> String {
    let units = micros / 100 + u64::from(micros % 100 >= 50);
    format!("${}.{:04}", units / 10_000, units % 10_000)
}

/// One-line usage summary: runs, tokens, estimated cost.
pub fn format_usage_line(agent: &AgentRow) -> String {
    let tokens = agent.input_tokens.saturating_add(agent.output_tokens);
    format!(
        "{} runs · {} tok · {} estimate",
        agent.usage_runs,
        tokens,
        format_cost_usd(agent.cost_usd_micros)
    )
}

/// Running load vs concurrency cap.
pub fn format_load_line(agent: &AgentRow) -> String {
    format!("busy {}/{}", agent.running, agent.concurrency_cap)
}

/// Title line for a row: name, provider, orchestrator star.
pub fn format_agent_title(agent: &AgentRow) -> String {
    let star = if agent.is_orchestrator { " ★" } else { "" };
    if agent.display_name == agent.id {
        format!("{} · {}{star}", agent.id, agent.provider)
    } else {
        format!(
            "{} ({}) · {}{star}",
            agent.display_name, agent.id, agent.provider
        )
    }
}

/// Draw the agents list, add form, and action buttons. Returns commands to send.
pub fn show_agents(
    ui: &mut egui::Ui,
    agents: &[AgentRow],
    state: &mut AgentsPanelState,
) -> Vec<Command> {
    let mut commands = Vec::new();
    egui::Panel::left("agents")
        .default_size(280.0)
        .show(ui, |ui| {
            ui.heading("Agents");
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("agents-list")
                .show(ui, |ui| {
                    if agents.is_empty() {
                        ui.weak("No agents yet. Add one below.");
                    }
                    for agent in agents {
                        show_agent_row(ui, agent, state, &mut commands);
                        ui.add_space(8.0);
                    }
                });
            ui.separator();
            show_add_form(ui, state, &mut commands);
        });
    commands
}

fn show_agent_row(
    ui: &mut egui::Ui,
    agent: &AgentRow,
    state: &mut AgentsPanelState,
    commands: &mut Vec<Command>,
) {
    ui.label(format_agent_title(agent));
    ui.label(format_load_line(agent));
    ui.weak(format_usage_line(agent));

    let status = state
        .login_status
        .get(&agent.id)
        .cloned()
        .unwrap_or_else(|| "not checked".into());
    let checking = status == LOGIN_STATUS_CHECKING;
    let window_open = state.login_window_open.contains(&agent.id);
    let logged_in = status_is_logged_in(&status);
    ui.horizontal(|ui| {
        ui.label(format!("login: {status}"));
        if ui
            .add_enabled(!checking, egui::Button::new("Check"))
            .clicked()
        {
            state.set_login_status(agent.id.clone(), LOGIN_STATUS_CHECKING.into());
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
    if let Some(msg) = state.login_window_message.get(&agent.id) {
        ui.weak(format!("login window: {msg}"));
    }
    ui.weak(login_command(&agent.id));

    ui.horizontal(|ui| {
        if !agent.is_orchestrator && ui.button("Make orchestrator").clicked() {
            commands.push(Command::SetOrchestrator {
                id: Some(agent.id.clone()),
            });
        }
        match state.confirm_remove.as_deref() {
            Some(pending) if pending == agent.id => {
                if ui.button("Confirm remove").clicked() {
                    commands.push(Command::RemoveAgent {
                        id: agent.id.clone(),
                    });
                    state.confirm_remove = None;
                }
                if ui.button("Cancel").clicked() {
                    state.confirm_remove = None;
                }
            }
            _ => {
                if ui.button("Remove").clicked() {
                    state.confirm_remove = Some(agent.id.clone());
                }
            }
        }
    });
}

fn show_add_form(ui: &mut egui::Ui, state: &mut AgentsPanelState, commands: &mut Vec<Command>) {
    ui.heading("Add agent");
    show_add_form_with_salt(ui, state, "add-provider", commands);
}

/// Reusable add-agent form shared by the agents panel and the first-run wizard.
pub(crate) fn show_add_form_with_salt(
    ui: &mut egui::Ui,
    state: &mut AgentsPanelState,
    combo_salt: &str,
    commands: &mut Vec<Command>,
) {
    egui::ComboBox::from_id_salt(combo_salt)
        .selected_text(state.add_provider.display_name())
        .show_ui(ui, |ui| {
            for kind in ProviderKind::ALL {
                ui.selectable_value(&mut state.add_provider, kind, kind.display_name());
            }
        });
    ui.horizontal(|ui| {
        ui.label("id");
        ui.text_edit_singleline(&mut state.add_id);
    });
    ui.horizontal(|ui| {
        ui.label("name");
        ui.text_edit_singleline(&mut state.add_name);
    });
    ui.horizontal(|ui| {
        ui.label("cap");
        ui.add(egui::Slider::new(
            &mut state.add_cap,
            ADD_CAP_MIN..=ADD_CAP_MAX,
        ));
    });
    ui.horizontal(|ui| {
        ui.label("model");
        ui.text_edit_singleline(&mut state.add_model);
    });
    ui.checkbox(&mut state.add_orchestrator, "orchestrator");

    if let Some(err) = &state.add_error {
        ui.colored_label(egui::Color32::from_rgb(200, 80, 80), err);
    }

    if ui.button("Add").clicked() {
        match validate_add_form(
            &state.add_id,
            &state.add_name,
            state.add_cap,
            &state.add_model,
            state.add_provider,
            state.add_orchestrator,
        ) {
            Ok(valid) => {
                state.add_error = None;
                state.add_id.clear();
                state.add_name.clear();
                state.add_model.clear();
                state.add_cap = 1;
                state.add_orchestrator = false;
                commands.push(Command::AddAgent {
                    id: valid.id,
                    provider: valid.provider,
                    display_name: valid.display_name,
                    concurrency_cap: valid.concurrency_cap,
                    model: valid.model,
                    orchestrator: valid.orchestrator,
                });
            }
            Err(msg) => state.add_error = Some(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn sample_agent(id: &str, orch: bool) -> AgentRow {
        AgentRow {
            id: id.into(),
            display_name: id.into(),
            provider: "claude".into(),
            is_orchestrator: orch,
            running: 1,
            concurrency_cap: 2,
            usage_runs: 3,
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cost_usd_micros: 12_350,
            rate_limited_until_ms: None,
        }
    }

    #[test]
    fn validate_add_form_accepts_plain_fields() {
        let v =
            validate_add_form("claude-1", "Main", 2, "sonnet", ProviderKind::Claude, true).unwrap();
        assert_eq!(
            v,
            ValidAddAgent {
                id: "claude-1".into(),
                provider: ProviderKind::Claude,
                display_name: "Main".into(),
                concurrency_cap: 2,
                model: Some("sonnet".into()),
                orchestrator: true,
            }
        );
    }

    #[test]
    fn validate_add_form_rejects_bad_id_and_cap() {
        assert!(validate_add_form("", "", 1, "", ProviderKind::Codex, false).is_err());
        assert!(validate_add_form("Bad!", "", 1, "", ProviderKind::Codex, false).is_err());
        assert!(validate_add_form("ok-1", "", 0, "", ProviderKind::Codex, false).is_err());
        assert!(validate_add_form("ok-1", "", 9, "", ProviderKind::Codex, false).is_err());
    }

    #[test]
    fn validate_add_form_trims_and_treats_blank_model_as_none() {
        let v =
            validate_add_form("  cursor-1  ", "  ", 1, "  ", ProviderKind::Cursor, false).unwrap();
        assert_eq!(v.id, "cursor-1");
        assert_eq!(v.display_name, "");
        assert_eq!(v.model, None);
    }

    #[test]
    fn login_command_matches_cli() {
        assert_eq!(login_command("claude-1"), "swarm-cli agent login claude-1");
    }

    #[test]
    fn format_helpers_include_estimate_and_star() {
        let agent = sample_agent("claude-1", true);
        assert!(format_agent_title(&agent).contains('★'));
        assert_eq!(format_load_line(&agent), "busy 1/2");
        let usage = format_usage_line(&agent);
        assert!(usage.contains("estimate"), "{usage}");
        assert!(usage.contains("$0.0124"), "{usage}");
    }

    #[test]
    fn prune_login_status_drops_removed_agents() {
        let mut state = AgentsPanelState::default();
        state.set_login_status("a".into(), "logged in".into());
        state.set_login_status("b".into(), "logged out".into());
        state.set_login_window("b".into(), "opened".into());
        state.confirm_remove = Some("b".into());
        state.prune_login_status(&[sample_agent("a", false)]);
        assert!(state.login_status.contains_key("a"));
        assert!(!state.login_status.contains_key("b"));
        assert!(!state.login_window_open.contains("b"));
        assert!(state.confirm_remove.is_none());
    }

    #[test]
    fn checking_status_matches_engine_constant() {
        assert_eq!(LOGIN_STATUS_CHECKING, "checking…");
        let mut state = AgentsPanelState::default();
        state.set_login_status("a".into(), LOGIN_STATUS_CHECKING.into());
        assert_eq!(
            state.login_status.get("a").map(String::as_str),
            Some(LOGIN_STATUS_CHECKING)
        );
    }

    #[test]
    fn login_window_tracks_open_and_closed() {
        let mut state = AgentsPanelState::default();
        state.set_login_window("a".into(), "opened".into());
        assert!(state.login_window_open.contains("a"));
        state.set_login_window("a".into(), "closed".into());
        assert!(!state.login_window_open.contains("a"));
        assert_eq!(
            state.login_window_message.get("a").map(String::as_str),
            Some("closed")
        );
        assert!(status_is_logged_in("logged in"));
        assert!(!status_is_logged_in("logged out"));
    }
}
