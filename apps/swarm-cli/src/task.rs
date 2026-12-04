//! `swarm-cli task submit | list | run`.
//!
//! Submit only writes a queued row and returns. It does not start an agent, so the inbox can
//! be filled as fast as the user can type. `run` dispatches the oldest queued task to one
//! logged-in agent.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use swarm_core::AgentId;
use swarm_engine::{IdleAgent, dispatch_one};
use swarm_git::Worktrees;
use swarm_providers::LoginStatus;
use swarm_providers::driver::AgentContext;
use swarm_store::TaskRecord;
use tokio_util::sync::CancellationToken;

use crate::Cli;

/// `task submit`. The prompt is stored as queued and nothing else happens.
pub fn submit(cli: &Cli, prompt: &str, out: &mut dyn Write) -> anyhow::Result<TaskRecord> {
    let record = cli.store.add_task(prompt)?;
    writeln!(out, "Queued {}.", record.id)?;
    Ok(record)
}

/// `task list`.
pub fn list(cli: &Cli, as_json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let tasks = cli.store.tasks()?;
    if as_json {
        let rows: Vec<_> = tasks
            .iter()
            .map(|task| {
                serde_json::json!({
                    "id": task.id.0,
                    "state": task.state().name(),
                    "prompt": task.prompt,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
        return Ok(());
    }
    if tasks.is_empty() {
        writeln!(
            out,
            "No tasks yet. Add one with: swarm-cli task submit <text>"
        )?;
        return Ok(());
    }
    for task in &tasks {
        writeln!(
            out,
            "{}  {:<10}  {}",
            task.id,
            task.state().name(),
            one_line(&task.prompt)
        )?;
    }
    Ok(())
}

/// `task run`: if `agent` is logged in, dispatch the oldest queued task in `repo`.
pub async fn run_one(
    cli: &mut Cli,
    agent_id: &AgentId,
    repo: &Path,
    worktree_root: &Path,
    timeout: Duration,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let record = cli
        .store
        .agent(agent_id)?
        .with_context(|| format!("no agent named {:?}", agent_id.as_str()))?;
    let provider = cli.provider(record.provider, record.model.as_deref());
    let profile = cli.app.ensure_profile(agent_id, record.provider)?;
    let context = AgentContext::resolve(provider.as_ref(), profile)?;
    match crate::login::check(provider.as_ref(), &context).await? {
        LoginStatus::LoggedIn => {}
        LoginStatus::LoggedOut => anyhow::bail!(
            "{} is logged out, so it is not idle. Run: swarm-cli agent login {}",
            agent_id.as_str(),
            agent_id.as_str()
        ),
        LoginStatus::Unknown { reason } => {
            anyhow::bail!(
                "could not tell whether {} is idle: {reason}",
                agent_id.as_str()
            );
        }
    }
    let worktrees = Worktrees::new(worktree_root)?;
    let Some(done) = dispatch_one(
        &mut cli.store,
        &IdleAgent {
            id: agent_id,
            provider: provider.as_ref(),
            context: &context,
        },
        &worktrees,
        repo,
        timeout,
        CancellationToken::new(),
    )
    .await?
    else {
        writeln!(out, "No queued tasks.")?;
        return Ok(());
    };
    match &done.worktree {
        Some(wt) => writeln!(
            out,
            "{} is {} on {} ({})",
            done.task,
            done.state.name(),
            done.agent,
            wt.path.display()
        )?,
        None => writeln!(out, "{} is {}.", done.task, done.state.name())?,
    }
    if done.state.is_finished() && !matches!(done.state, swarm_core::TaskState::Merged) {
        anyhow::bail!("task {} failed", done.task);
    }
    Ok(())
}

fn one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut short: String = flat.chars().take(80).collect();
    if flat.chars().count() > 80 {
        short.push('…');
    }
    short
}
