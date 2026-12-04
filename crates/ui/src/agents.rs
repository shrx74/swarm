//! Agents side panel.

use swarm_engine::AgentRow;

/// Format estimated cost micros as a dollar string (same rounding as swarm-cli).
pub fn format_cost_usd(micros: u64) -> String {
    let units = micros / 100 + u64::from(micros % 100 >= 50);
    format!("${}.{:04}", units / 10_000, units % 10_000)
}

/// Draw the agents list with load and usage.
pub fn show_agents(ui: &mut egui::Ui, agents: &[AgentRow]) {
    egui::Panel::left("agents")
        .default_size(240.0)
        .show(ui, |ui| {
            ui.heading("Agents");
            ui.separator();
            if agents.is_empty() {
                ui.weak("No agents yet. Add them with swarm-cli.");
                return;
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                for agent in agents {
                    let orch = if agent.is_orchestrator {
                        "  [orch]"
                    } else {
                        ""
                    };
                    ui.label(format!("{} · {}{orch}", agent.id, agent.provider));
                    if agent.display_name != agent.id {
                        ui.weak(&agent.display_name);
                    }
                    ui.label(format!("busy {}/{}", agent.running, agent.concurrency_cap));
                    let tokens = agent.input_tokens.saturating_add(agent.output_tokens);
                    ui.weak(format!(
                        "{} runs · {} tok · {} (est.)",
                        agent.usage_runs,
                        tokens,
                        format_cost_usd(agent.cost_usd_micros)
                    ));
                    ui.add_space(8.0);
                }
            });
        });
}
