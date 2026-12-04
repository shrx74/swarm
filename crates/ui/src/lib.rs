//! egui views; the only crate allowed to depend on egui/eframe.
//!
//! Layer: L4. May depend only on lower layers (see `CLAUDE.md`).
//! The UI talks to the engine only through [`swarm_engine::EngineHandle`] — never opens the
//! store, never spawns processes, and never blocks on engine work.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use swarm_engine::{AgentRow, Command, EngineHandle, EngineService, Event, TaskRow};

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
pub fn run(data_dir: PathBuf) -> Result<(), UiError> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            .with_title("Project Swarm"),
        ..Default::default()
    };

    eframe::run_native(
        "Project Swarm",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let waker = Box::new(move || ctx.request_repaint());
            match EngineService::start(data_dir, waker) {
                Ok(engine) => Ok(Box::new(SwarmApp::new(engine)) as Box<dyn eframe::App>),
                Err(e) => Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
            }
        }),
    )
    .map_err(|e| UiError::Window(e.to_string()))
}

/// Board columns in display order.
const TASK_STATE_ORDER: &[&str] = &["queued", "running", "reviewing", "merged", "failed", "held"];

/// Group tasks by state name, preserving [`TASK_STATE_ORDER`] then any unknown states.
///
/// Pure helper — unit-tested without opening a window.
pub fn group_tasks_by_state(tasks: &[TaskRow]) -> Vec<(String, Vec<TaskRow>)> {
    let mut groups: Vec<(String, Vec<TaskRow>)> = TASK_STATE_ORDER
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

    groups.retain(|(_, bucket)| !bucket.is_empty());
    groups
}

struct SwarmApp {
    engine: Option<EngineHandle>,
    agents: Vec<AgentRow>,
    tasks: Vec<TaskRow>,
    task_input: String,
    last_error: Option<String>,
    focus_task_input: bool,
}

impl SwarmApp {
    fn new(engine: EngineHandle) -> Self {
        Self {
            engine: Some(engine),
            agents: Vec::new(),
            tasks: Vec::new(),
            task_input: String::new(),
            last_error: None,
            focus_task_input: true,
        }
    }

    fn drain_events(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        while let Some(event) = engine.try_recv() {
            match event {
                Event::Snapshot { agents, tasks } => {
                    self.agents = agents;
                    self.tasks = tasks;
                }
                Event::TaskQueued(_) => {}
                Event::Error(message) => {
                    self.last_error = Some(message);
                }
            }
        }
    }

    fn submit_task(&mut self) {
        let prompt = self.task_input.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        if let Some(engine) = self.engine.as_ref()
            && let Err(e) = engine.send(Command::SubmitTask(prompt))
        {
            self.last_error = Some(e.to_string());
        }
        self.task_input.clear();
        self.focus_task_input = true;
    }

    fn shutdown_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
    }
}

impl eframe::App for SwarmApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();

        egui::Panel::bottom("status").show(ui, |ui| match &self.last_error {
            Some(err) => {
                ui.colored_label(egui::Color32::from_rgb(200, 80, 80), err);
            }
            None => {
                ui.label("Ready");
            }
        });

        egui::Panel::left("agents")
            .default_size(220.0)
            .show(ui, |ui| {
                ui.heading("Agents");
                ui.separator();
                if self.agents.is_empty() {
                    ui.weak("No agents yet. Add them with swarm-cli.");
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for agent in &self.agents {
                            let orch = if agent.is_orchestrator {
                                "  [orch]"
                            } else {
                                ""
                            };
                            ui.label(format!("{} · {}{orch}", agent.id, agent.provider));
                            if agent.display_name != agent.id {
                                ui.weak(&agent.display_name);
                            }
                            ui.add_space(4.0);
                        }
                    });
                }
            });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Tasks");
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.task_input)
                    .hint_text("Type a task and press Enter…")
                    .desired_width(f32::INFINITY);
                let response = ui.add(edit);
                if self.focus_task_input {
                    response.request_focus();
                    self.focus_task_input = false;
                }
                let submitted =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if submitted {
                    self.submit_task();
                }
            });
            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                let groups = group_tasks_by_state(&self.tasks);
                if groups.is_empty() {
                    ui.weak("No tasks yet.");
                } else {
                    for (state, tasks) in groups {
                        ui.heading(state);
                        for task in tasks {
                            ui.label(format!("{} — {}", task.id, task.prompt));
                        }
                        ui.add_space(8.0);
                    }
                }
            });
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

    use super::*;

    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 4);
    }

    #[test]
    fn group_tasks_by_state_orders_known_states() {
        let tasks = vec![
            TaskRow {
                id: TaskId(2),
                prompt: "b".into(),
                state: "running".into(),
            },
            TaskRow {
                id: TaskId(1),
                prompt: "a".into(),
                state: "queued".into(),
            },
            TaskRow {
                id: TaskId(3),
                prompt: "c".into(),
                state: "queued".into(),
            },
            TaskRow {
                id: TaskId(4),
                prompt: "d".into(),
                state: "failed".into(),
            },
        ];
        let groups = group_tasks_by_state(&tasks);
        let names: Vec<&str> = groups.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["queued", "running", "failed"]);
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(groups[0].1[0].id, TaskId(1));
        assert_eq!(groups[1].1[0].id, TaskId(2));
    }
}
