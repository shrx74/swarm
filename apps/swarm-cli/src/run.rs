//! `swarm-cli run`: work through the inbox with every logged-in agent until nothing is left.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use swarm_engine::{ProjectProfile, Runner, RunnerAgent, RunnerConfig};
use swarm_providers::LoginStatus;
use swarm_providers::driver::AgentContext;
use swarm_store::DB_FILE;
use tokio_util::sync::CancellationToken;

use crate::Cli;

/// Where and how `run` works.
#[derive(Debug, Clone)]
pub struct RunOptions<'a> {
    /// Main checkout of the game repo.
    pub repo: &'a Path,
    /// Branch merged into.
    pub target: &'a str,
    /// Project profile with the checks; `None` merges without checks.
    pub profile: Option<&'a Path>,
    /// Folder the worktrees live in.
    pub worktree_root: &'a Path,
    /// Deadline for one worker run.
    pub run_timeout: Duration,
    /// Deadline for one orchestrator question.
    pub orchestrator_timeout: Duration,
}

/// Run every queued task: triage, plan, run in parallel on the logged-in agents, merge.
/// Returns when nothing is queued, running or waiting to merge (or on `cancel`).
pub async fn run(
    cli: &mut Cli,
    opts: &RunOptions<'_>,
    cancel: CancellationToken,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let profile = match opts.profile {
        Some(path) => ProjectProfile::load(path)?,
        None => {
            writeln!(out, "No --profile given: merging without project checks.")?;
            ProjectProfile::without_checks("none")
        }
    };
    let mut agents = Vec::new();
    for record in cli.store.agents()? {
        let provider: Arc<dyn swarm_providers::Provider> =
            Arc::from(cli.provider(record.provider, record.model.as_deref()));
        let profile_dir = cli.app.ensure_profile(&record.id, record.provider)?;
        let context = match AgentContext::resolve(provider.as_ref(), profile_dir) {
            Ok(context) => context,
            Err(err) => {
                writeln!(out, "Skipping {}: {err}", record.id)?;
                continue;
            }
        };
        match crate::login::check(provider.as_ref(), &context).await {
            Ok(LoginStatus::LoggedIn) => {}
            Ok(LoginStatus::LoggedOut) => {
                writeln!(
                    out,
                    "Skipping {}: logged out (swarm-cli agent login {}).",
                    record.id, record.id
                )?;
                continue;
            }
            Ok(LoginStatus::Unknown { reason }) => {
                writeln!(out, "Skipping {}: login unknown ({reason}).", record.id)?;
                continue;
            }
            Err(err) => {
                writeln!(out, "Skipping {}: {err}", record.id)?;
                continue;
            }
        }
        agents.push(RunnerAgent {
            id: record.id.clone(),
            provider,
            context,
            concurrency_cap: record.concurrency_cap,
        });
    }
    anyhow::ensure!(
        !agents.is_empty(),
        "no logged-in agents; add one with `swarm-cli agent add` and log it in"
    );
    let orchestrator = cli
        .store
        .orchestrator()?
        .map(|a| a.id)
        .filter(|id| agents.iter().any(|a| &a.id == id));
    match &orchestrator {
        Some(id) => writeln!(out, "Orchestrator: {id}.")?,
        None => writeln!(
            out,
            "No logged-in orchestrator: every task is simple, `!plan` tasks fail."
        )?,
    }
    let names: Vec<String> = agents.iter().map(|a| a.id.to_string()).collect();
    writeln!(out, "Agents: {}.", names.join(", "))?;

    let cfg = RunnerConfig {
        db: cli.app.root().join(DB_FILE),
        repo: opts.repo.to_path_buf(),
        target: opts.target.to_owned(),
        worktree_root: opts.worktree_root.to_path_buf(),
        profile,
        run_timeout: opts.run_timeout,
        orchestrator_timeout: opts.orchestrator_timeout,
        rate_limit_backoff: swarm_engine::DEFAULT_RATE_LIMIT_BACKOFF,
        max_retries: swarm_engine::DEFAULT_MAX_RETRIES,
        simple_file_limit: swarm_engine::DEFAULT_SIMPLE_FILE_LIMIT,
        conflict_scan_every: swarm_engine::DEFAULT_CONFLICT_SCAN_EVERY,
    };
    let mut runner =
        Runner::new(cfg, agents, orchestrator, cancel).context("could not start the runner")?;
    runner.run_until_idle(&mut cli.store).await?;

    let tasks = cli.store.tasks()?;
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for task in &tasks {
        *counts.entry(task.state().name()).or_insert(0) += 1;
    }
    let summary: Vec<String> = counts.iter().map(|(k, v)| format!("{v} {k}")).collect();
    writeln!(out, "Done: {}.", summary.join(", "))?;
    for task in tasks
        .iter()
        .filter(|t| matches!(t.state().name(), "failed" | "held"))
    {
        writeln!(
            out,
            "  {} {}: {}",
            task.id,
            task.state().name(),
            task.state().reason().unwrap_or("")
        )?;
    }
    Ok(())
}
