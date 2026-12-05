//! egui views; the only crate allowed to depend on egui/eframe.
//!
//! Layer: L4. May depend only on lower layers (see `CLAUDE.md`).
//! The UI talks to the engine only through [`swarm_engine::EngineHandle`] — never opens the
//! store, never spawns processes, and never blocks on engine work.
#![forbid(unsafe_code)]

mod agents;
mod board;
mod diff;
mod events;
mod input;
mod live_map;
mod output;
mod run_bar;
mod timeline;
mod usage;
mod wizard;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use swarm_core::{TaskId, Timestamp};
use swarm_engine::{AgentRow, Command, EngineHandle, EngineService, Event, EventRow, TaskRow};

pub use agents::{
    ADD_CAP_MAX, ADD_CAP_MIN, AgentsPanelState, ValidAddAgent, format_agent_title, format_cost_usd,
    format_load_line, format_usage_line, login_command, status_is_logged_in, validate_add_form,
};
pub use board::{
    BOARD_STATES, BoardAction, CARD_PROMPT_CHARS, DISCARD_CONFIRM, PreviewButtonState,
    PreviewPanelState, RecoverButton, RecoverPanelState, group_tasks_by_state,
    preview_button_state, recover_buttons_for_state,
};
pub use diff::{
    DiffLineKind, DiffPanelState, classify_diff_line, diff_line_color, show_diff_panel,
};
pub use events::{EVENT_MESSAGE_CHARS, event_kinds, filter_events, format_event_line};
pub use live_map::{
    AGENT_HEIGHT, AGENT_WIDTH, AgentNode, AgentNodeState, CANVAS_PADDING, COL_GAP, COL_WIDTH,
    ColumnHeader, ConnectorEdge, DependencyEdge, LOCK_TAG_MAX_CHARS, LiveMapAction, LiveMapLayout,
    MAX_VISIBLE_LOCK_TAGS, Point, Rect, TASK_GAP, TASK_HEIGHT, TASK_HEIGHT_WITH_TAGS, TIER_GAP,
    TaskNode, TaskNodeState, UNASSIGNED_HEADER_HEIGHT, agent_state_color, agent_state_label,
    compute_layout, derive_agent_state, format_lock_tags, parse_task_state, shorten_glob,
    show_live_map_panel, task_state_color, task_state_label,
};
pub use output::{
    OutputPanelState, format_output_line, output_line_color, selected_output_agent,
    should_follow_bottom, visible_output_lines,
};
pub use run_bar::{RunBarState, optional_path, validate_start};
pub use swarm_engine::ProviderFactory;
pub use timeline::{
    HoveredBar, LANE_HEIGHT, TIMELINE_HOURS, TIMELINE_REFRESH, TimelinePanelState, bar_color,
    kind_label, show_timeline_panel, timeline_since, x_for_time,
};
pub use usage::{
    BUCKET_CHART_HEIGHT, COST_TITLE_CHARS, CentralTab, USAGE_REFRESH, UsagePanelState, format_tier,
    format_window_tokens, remaining_line, show_usage_panel,
};
pub use wizard::{
    RepoInspectionView, WizardState, WizardStep, doctor_status_color, doctor_status_label,
    logged_in_agents,
};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 4;

/// Errors from opening or running the desktop window.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    /// The background engine could not start.
    #[error("{0}")]
    Engine(#[from] swarm_engine::ServiceError),
    /// eframe could not create or run the window.
    #[error("window error: {0}")]
    Window(String),
}

/// Open the Swarm window. Engine work runs on a background thread; this returns when the window
/// closes (after a bounded engine shutdown).
pub fn run(
    data_dir: PathBuf,
    providers: ProviderFactory,
    startup_notices: Vec<String>,
) -> Result<(), UiError> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_title("Project Swarm"),
        ..Default::default()
    };

    eframe::run_native(
        "Project Swarm",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let waker = Box::new(move || ctx.request_repaint());
            match EngineService::start_with(
                data_dir,
                waker,
                providers,
                swarm_engine::EngineOptions {
                    check_updates: true,
                    ..Default::default()
                },
            ) {
                Ok(engine) => Ok(Box::new(SwarmApp::new(engine, startup_notices.clone()))
                    as Box<dyn eframe::App>),
                Err(e) => Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
            }
        }),
    )
    .map_err(|e| UiError::Window(e.to_string()))
}

/// Truncate to at most `max_chars` Unicode scalars, appending an ellipsis when cut.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

struct SwarmApp {
    engine: Option<EngineHandle>,
    agents: Vec<AgentRow>,
    tasks: Vec<TaskRow>,
    events: Vec<EventRow>,
    agent_output: BTreeMap<String, Vec<EventRow>>,
    task_input: String,
    last_error: Option<String>,
    startup_notices: Vec<String>,
    update_offer: Option<UpdateOffer>,
    /// Status line while an update download/install is in flight.
    update_status: Option<String>,
    /// Close the window after the MSI installer was launched.
    close_for_update: bool,
    focus_task_input: bool,
    selected_task: Option<TaskId>,
    event_kind_filter: Option<String>,
    event_filter_selected_task: bool,
    event_follow_top: bool,
    agents_panel: AgentsPanelState,
    run_bar: RunBarState,
    output_panel: OutputPanelState,
    diff_panel: DiffPanelState,
    recover_panel: RecoverPanelState,
    preview_panel: PreviewPanelState,
    central_tab: CentralTab,
    usage_panel: UsagePanelState,
    timeline_panel: TimelinePanelState,
    wizard: WizardState,
}

impl SwarmApp {
    fn new(engine: EngineHandle, startup_notices: Vec<String>) -> Self {
        Self {
            engine: Some(engine),
            agents: Vec::new(),
            tasks: Vec::new(),
            events: Vec::new(),
            agent_output: BTreeMap::new(),
            task_input: String::new(),
            last_error: None,
            startup_notices,
            update_offer: None,
            update_status: None,
            close_for_update: false,
            focus_task_input: true,
            selected_task: None,
            event_kind_filter: None,
            event_filter_selected_task: false,
            event_follow_top: true,
            agents_panel: AgentsPanelState::default(),
            run_bar: RunBarState::default(),
            output_panel: OutputPanelState::default(),
            diff_panel: DiffPanelState::default(),
            recover_panel: RecoverPanelState::default(),
            preview_panel: PreviewPanelState::default(),
            central_tab: CentralTab::Board,
            usage_panel: UsagePanelState::default(),
            timeline_panel: TimelinePanelState::default(),
            wizard: WizardState::default(),
        }
    }

    fn sync_wizard_to_run_bar(&mut self) {
        let repo = self.wizard.repo.trim();
        if !repo.is_empty() {
            self.run_bar.repo = repo.to_owned();
        }
        self.run_bar.profile = self.wizard.selected_profile.clone().unwrap_or_default();
    }

    fn drain_events(&mut self) {
        let mut pending = Vec::new();
        if let Some(engine) = self.engine.as_ref() {
            while let Some(event) = engine.try_recv() {
                pending.push(event);
            }
        }
        let mut saw_snapshot = false;
        for event in pending {
            match event {
                Event::Snapshot(snapshot) => {
                    self.agents = snapshot.agents;
                    self.tasks = snapshot.tasks;
                    self.events = snapshot.events;
                    self.agent_output = snapshot.agent_output;
                    self.agents_panel.prune_login_status(&self.agents);
                    self.output_panel.prune(&self.agents);
                    if let Some(id) = self.selected_task
                        && !self.tasks.iter().any(|t| t.id == id)
                    {
                        self.selected_task = None;
                        self.diff_panel.clear();
                        self.recover_panel.clear_confirm();
                    }
                    saw_snapshot = true;
                }
                Event::TaskQueued(_) => {}
                Event::LoginStatus { id, status } => {
                    self.agents_panel.set_login_status(id, status);
                }
                Event::LoginWindow { id, message } => {
                    self.agents_panel.set_login_window(id, message);
                }
                Event::RunnerState { running, message } => {
                    self.run_bar.set_runner_state(running, message);
                }
                Event::Diff { task, body } => {
                    self.diff_panel.apply_event(task, body);
                }
                Event::TaskAction { task, message } => {
                    self.recover_panel.apply_task_action(task, message);
                }
                Event::Preview {
                    task,
                    port,
                    message,
                } => {
                    self.preview_panel.apply_preview(task, port, message);
                }
                Event::PreviewAvailable { rojo } => {
                    self.preview_panel.apply_preview_available(rojo);
                }
                Event::Usage(dashboard) => {
                    self.usage_panel.apply(dashboard);
                }
                Event::Timeline(view) => {
                    self.timeline_panel.apply(view);
                }
                Event::Doctor(report) => {
                    self.wizard.apply_doctor(report);
                }
                Event::RepoInspected {
                    path,
                    is_git_repo,
                    has_rojo_project,
                    message,
                } => {
                    self.wizard
                        .apply_repo_inspected(path, is_git_repo, has_rojo_project, message);
                }
                Event::Setup {
                    repo,
                    profile,
                    first_run_done,
                } => {
                    if self.run_bar.repo.trim().is_empty()
                        && let Some(ref path) = repo
                    {
                        self.run_bar.repo = path.to_string_lossy().into_owned();
                    }
                    if self.run_bar.profile.trim().is_empty()
                        && let Some(ref name) = profile
                    {
                        self.run_bar.profile = name.clone();
                    }
                    let cmds = self.wizard.apply_setup(
                        repo,
                        profile,
                        first_run_done,
                        self.agents.is_empty(),
                    );
                    self.send_commands(cmds);
                }
                Event::Profiles(profiles) => {
                    self.wizard.apply_profiles(profiles);
                }
                Event::UpdateAvailable {
                    version,
                    url,
                    msi_url,
                    sha256_url,
                } => {
                    self.update_offer = Some(UpdateOffer {
                        version,
                        url,
                        msi_url,
                        sha256_url,
                    });
                }
                Event::UpdateStatus(message) => {
                    self.update_status = Some(message);
                }
                Event::UpdateInstallStarted => {
                    self.close_for_update = true;
                }
                Event::Error(message) => {
                    // Clear in-flight update status so the button re-enables after a failure.
                    self.update_status = None;
                    self.last_error = Some(message);
                }
            }
        }
        if saw_snapshot {
            self.refresh_dashboards_after_run();
        }
    }

    fn refresh_dashboards_after_run(&mut self) {
        let now = Instant::now();
        if self.central_tab == CentralTab::Usage
            && self.usage_panel.run_finished_since(&self.events)
            && self.usage_panel.should_refresh(now, true)
        {
            self.usage_panel.mark_requested(now);
            self.send_command(Command::RefreshUsage);
        }
        if self.central_tab == CentralTab::Timeline
            && self.timeline_panel.run_finished_since(&self.events)
            && self.timeline_panel.should_refresh(now, true)
        {
            self.timeline_panel.mark_requested(now);
            self.send_command(Command::RefreshTimeline {
                since: timeline_since(Timestamp::now()),
            });
        }
    }

    fn refresh_open_dashboard_tab(&mut self) {
        let now = Instant::now();
        match self.central_tab {
            CentralTab::Board | CentralTab::LiveMap => {}
            CentralTab::Usage => {
                if self.usage_panel.should_refresh(now, false) {
                    self.usage_panel.mark_requested(now);
                    self.send_command(Command::RefreshUsage);
                }
            }
            CentralTab::Timeline => {
                if self.timeline_panel.should_refresh(now, false) {
                    self.timeline_panel.mark_requested(now);
                    self.send_command(Command::RefreshTimeline {
                        since: timeline_since(Timestamp::now()),
                    });
                }
            }
        }
    }

    fn select_central_tab(&mut self, tab: CentralTab) {
        if self.central_tab == tab {
            return;
        }
        self.central_tab = tab;
        let now = Instant::now();
        match tab {
            CentralTab::Board | CentralTab::LiveMap => {}
            CentralTab::Usage => {
                self.usage_panel.mark_requested(now);
                self.send_command(Command::RefreshUsage);
            }
            CentralTab::Timeline => {
                self.timeline_panel.mark_requested(now);
                self.send_command(Command::RefreshTimeline {
                    since: timeline_since(Timestamp::now()),
                });
            }
        }
    }

    fn request_diff(&mut self, task: TaskId) {
        self.diff_panel.begin_load(task);
        self.send_command(Command::LoadDiff { task: task.0 });
    }

    fn handle_board_action(&mut self, action: BoardAction) {
        match action {
            BoardAction::Select(None) => {
                self.diff_panel.clear();
                self.recover_panel.clear_confirm();
            }
            BoardAction::Select(Some(task)) => {
                self.recover_panel.clear_confirm();
                self.request_diff(task);
            }
            BoardAction::LoadDiff(task) => {
                self.request_diff(task);
            }
            BoardAction::Requeue(task) => {
                self.send_command(Command::RequeueTask { task });
            }
            BoardAction::Accept(task) => {
                self.send_command(Command::AcceptTask { task });
            }
            BoardAction::Discard(task) => {
                self.send_command(Command::DiscardTask { task });
            }
            BoardAction::StartPreview(task) => {
                self.send_command(Command::StartPreview {
                    task,
                    rojo: String::new(),
                });
            }
            BoardAction::StopPreview(task) => {
                self.send_command(Command::StopPreview { task });
            }
        }
    }

    fn submit_task(&mut self) {
        let prompt = self.task_input.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        // Clear and keep focus before the engine answers — the inbox must never wait.
        self.task_input.clear();
        self.focus_task_input = true;
        if let Some(engine) = self.engine.as_ref()
            && let Err(e) = engine.send(Command::SubmitTask(prompt))
        {
            self.last_error = Some(e.to_string());
        }
    }

    fn send_commands(&mut self, commands: Vec<Command>) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        for command in commands {
            if let Err(e) = engine.send(command) {
                self.last_error = Some(e.to_string());
                break;
            }
        }
    }

    fn send_command(&mut self, command: Command) {
        self.send_commands(vec![command]);
    }

    fn shutdown_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
    }

    fn show_error_banner(&mut self, ui: &mut egui::Ui) {
        let Some(err) = self.last_error.clone() else {
            return;
        };
        egui::Panel::top("error_banner").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::from_rgb(200, 80, 80), &err);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        self.last_error = None;
                    }
                });
            });
        });
    }

    fn show_notice_banner(&mut self, ui: &mut egui::Ui) {
        if self.startup_notices.is_empty() {
            return;
        }
        egui::Panel::top("notice_banner").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for notice in &self.startup_notices {
                    ui.colored_label(egui::Color32::from_rgb(220, 190, 90), notice);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        self.startup_notices.clear();
                    }
                });
            });
        });
    }

    fn show_update_banner(&mut self, ui: &mut egui::Ui) {
        let Some(offer) = self.update_offer.clone() else {
            return;
        };
        let tasks_busy = self.tasks.iter().any(|t| {
            let s = t.state.as_str();
            s.eq_ignore_ascii_case("running") || s.eq_ignore_ascii_case("reviewing")
        });
        let update_busy = self.update_status.is_some();
        egui::Panel::top("update_banner").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(
                    egui::Color32::from_rgb(90, 170, 220),
                    format!("New version available: {}", offer.version),
                );
                if let Some(status) = self.update_status.as_deref() {
                    ui.label(status);
                }
                if cfg!(windows) {
                    let button = ui
                        .add_enabled(!tasks_busy && !update_busy, egui::Button::new("Update now"));
                    if tasks_busy {
                        button.on_hover_text(
                            "Finish or cancel running tasks before installing an update",
                        );
                    } else if update_busy {
                        button.on_hover_text("Update download already in progress");
                    } else if button.clicked() {
                        self.update_status = Some("Downloading update…".into());
                        self.send_command(Command::InstallUpdate {
                            version: offer.version.clone(),
                            url: offer.url.clone(),
                            msi_url: offer.msi_url.clone(),
                            sha256_url: offer.sha256_url.clone(),
                        });
                    }
                }
                if ui.button("Open release page").clicked() {
                    self.send_command(Command::OpenUrl {
                        url: offer.url.clone(),
                    });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        self.update_offer = None;
                        self.update_status = None;
                    }
                });
            });
        });
    }
}

/// Pending update shown in the banner (from [`Event::UpdateAvailable`]).
#[derive(Debug, Clone)]
struct UpdateOffer {
    version: String,
    url: String,
    msi_url: Option<String>,
    sha256_url: Option<String>,
}

impl eframe::App for SwarmApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        if self.close_for_update {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        if self.close_for_update {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.refresh_open_dashboard_tab();

        self.show_error_banner(ui);
        self.show_notice_banner(ui);
        self.show_update_banner(ui);

        if self.wizard.open {
            let commands =
                wizard::show_wizard(ui, &mut self.wizard, &self.agents, &mut self.agents_panel);
            if !self.wizard.open {
                self.sync_wizard_to_run_bar();
            }
            self.send_commands(commands);
            return;
        }

        if let Some(action) = run_bar::show_run_bar(ui, &mut self.run_bar) {
            match action {
                run_bar::RunBarAction::Command(command) => self.send_command(command),
                run_bar::RunBarAction::OpenWizard => {
                    let commands = self.wizard.reopen();
                    self.send_commands(commands);
                }
            }
        }
        let agent_commands = agents::show_agents(ui, &self.agents, &mut self.agents_panel);
        self.send_commands(agent_commands);
        events::show_event_log(
            ui,
            &self.events,
            &mut self.event_kind_filter,
            &mut self.event_filter_selected_task,
            self.selected_task,
            &mut self.event_follow_top,
        );
        if let Some(action) = board::show_detail_panel(
            ui,
            &self.tasks,
            &self.events,
            self.selected_task,
            &mut self.recover_panel,
            &self.preview_panel,
        ) {
            self.handle_board_action(action);
        }
        if let Some(command) = diff::show_diff_panel(ui, &mut self.diff_panel) {
            self.send_command(command);
        }
        output::show_output_panel(ui, &self.agents, &self.agent_output, &mut self.output_panel);

        egui::CentralPanel::default().show(ui, |ui| {
            if input::show_task_input(ui, &mut self.task_input, &mut self.focus_task_input) {
                self.submit_task();
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(self.central_tab == CentralTab::Board, "Board")
                    .clicked()
                {
                    self.select_central_tab(CentralTab::Board);
                }
                if ui
                    .selectable_label(self.central_tab == CentralTab::LiveMap, "Live Map")
                    .clicked()
                {
                    self.select_central_tab(CentralTab::LiveMap);
                }
                if ui
                    .selectable_label(self.central_tab == CentralTab::Usage, "Usage")
                    .clicked()
                {
                    self.select_central_tab(CentralTab::Usage);
                }
                if ui
                    .selectable_label(self.central_tab == CentralTab::Timeline, "Timeline")
                    .clicked()
                {
                    self.select_central_tab(CentralTab::Timeline);
                }
            });
            ui.separator();
            match self.central_tab {
                CentralTab::Board => {
                    if let Some(action) =
                        board::show_board(ui, &self.tasks, &mut self.selected_task)
                    {
                        self.handle_board_action(action);
                    }
                }
                CentralTab::LiveMap => {
                    if let Some(action) = show_live_map_panel(
                        ui,
                        &self.agents,
                        &self.tasks,
                        &self.events,
                        &self.agents_panel.login_status,
                        self.selected_task,
                    ) {
                        match action {
                            LiveMapAction::SelectTask { task, agent_id } => {
                                self.selected_task = Some(task);
                                self.handle_board_action(BoardAction::Select(Some(task)));
                                if let Some(agent_id) = agent_id {
                                    self.output_panel.selected_agent = Some(agent_id);
                                    self.output_panel.follow_bottom = true;
                                }
                            }
                            LiveMapAction::SelectAgent(agent_id) => {
                                self.output_panel.selected_agent = Some(agent_id);
                                self.output_panel.follow_bottom = true;
                            }
                        }
                    }
                }
                CentralTab::Usage => {
                    show_usage_panel(ui, &self.usage_panel);
                }
                CentralTab::Timeline => {
                    if let Some(task) = show_timeline_panel(ui, &mut self.timeline_panel) {
                        self.selected_task = Some(task);
                        self.handle_board_action(BoardAction::Select(Some(task)));
                    }
                }
            }
        });
    }
}

impl Drop for SwarmApp {
    fn drop(&mut self) {
        self.shutdown_engine();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]

    use swarm_core::TaskId;
    use swarm_engine::EventRow;

    use super::*;

    fn task(id: u64, state: &str, prompt: &str) -> TaskRow {
        TaskRow {
            id: TaskId(id),
            prompt: prompt.into(),
            state: state.into(),
            reason: None,
            agent_id: None,
            branch: None,
            has_worktree: false,
            parent_id: None,
            subtask_title: None,
            depends_on: Vec::new(),
            owns: Vec::new(),
            resources: Vec::new(),
        }
    }

    fn event(id: i64, kind: &str, task_id: Option<u64>) -> EventRow {
        EventRow {
            id,
            at_ms: id as u64 * 1_000,
            kind: kind.into(),
            task_id: task_id.map(TaskId),
            agent_id: None,
            message: format!("msg-{id}"),
        }
    }

    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 4);
    }

    #[test]
    fn group_tasks_by_state_keeps_all_board_columns() {
        let tasks = vec![
            task(2, "running", "b"),
            task(1, "queued", "a"),
            task(3, "queued", "c"),
            task(4, "failed", "d"),
        ];
        let groups = group_tasks_by_state(&tasks);
        let names: Vec<&str> = groups.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["queued", "running", "reviewing", "held", "failed", "merged"]
        );
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(groups[0].1[0].id, TaskId(1));
        assert_eq!(groups[1].1[0].id, TaskId(2));
        assert!(groups[2].1.is_empty());
        assert_eq!(groups[4].1[0].id, TaskId(4));
    }

    #[test]
    fn group_tasks_by_state_appends_unknown_states() {
        let groups = group_tasks_by_state(&[task(9, "weird", "x")]);
        assert_eq!(groups.last().map(|(n, _)| n.as_str()), Some("weird"));
        assert_eq!(groups.last().map(|(_, t)| t.len()), Some(1));
    }

    #[test]
    fn truncate_chars_cuts_on_unicode_scalars() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hello…");
        assert_eq!(truncate_chars("åäö", 2), "åä…");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn filter_events_by_kind_and_task() {
        let events = vec![
            event(3, "merge", Some(1)),
            event(2, "dispatch", Some(2)),
            event(1, "dispatch", Some(1)),
        ];
        let by_kind = filter_events(&events, Some("dispatch"), None);
        assert_eq!(by_kind.len(), 2);
        assert_eq!(by_kind[0].id, 2);

        let by_task = filter_events(&events, None, Some(TaskId(1)));
        assert_eq!(by_task.len(), 2);
        assert_eq!(by_task[0].id, 3);

        let both = filter_events(&events, Some("dispatch"), Some(TaskId(1)));
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].id, 1);
    }

    #[test]
    fn event_kinds_are_sorted_unique() {
        let events = vec![
            event(1, "merge", None),
            event(2, "dispatch", None),
            event(3, "merge", None),
        ];
        assert_eq!(event_kinds(&events), ["dispatch", "merge"]);
    }
}
