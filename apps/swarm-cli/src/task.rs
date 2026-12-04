//! `swarm-cli task submit | list | run | merge | cancel | conflicts`.
//!
//! Submit only writes a queued row and returns. It does not start an agent, so the inbox can
//! be filled as fast as the user can type. `run` dispatches the oldest queued task to one
//! logged-in agent. `cancel` stops a queued task, or asks the process running a task to kill
//! its agent (it polls the store and kills the whole process tree). `merge` puts a reviewed
//! task through the merge queue: rebase on the target, project checks, fast-forward.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use swarm_core::{AgentId, TaskId, TaskState};
use swarm_engine::{ConflictWatch, IdleAgent, MergeQueue, ProjectProfile, dispatch_one, scan};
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
                    "reason": task.state().reason(),
                    "last_output": cli.store.task_output(task.id).ok().flatten(),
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

/// `task conflicts`: preview active task branches and record the warnings.
pub async fn conflicts(
    cli: &Cli,
    repo: &Path,
    target: &str,
    as_json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let warnings = scan(&cli.store, repo, target).await?;
    ConflictWatch::new().record(&cli.store, &warnings)?;
    if as_json {
        writeln!(out, "{}", serde_json::to_string_pretty(&warnings)?)?;
    } else if warnings.is_empty() {
        writeln!(out, "no conflicts")?;
    } else {
        for warning in &warnings {
            writeln!(out, "{}", warning.describe(target))?;
        }
    }
    Ok(())
}

/// Parse a task id as printed (`t7`) or bare (`7`).
pub fn parse_task_id(text: &str) -> Result<TaskId, String> {
    let digits = text.strip_prefix('t').unwrap_or(text);
    digits
        .parse::<u64>()
        .map(TaskId)
        .map_err(|_| format!("{text:?} is not a task id (e.g. t7)"))
}

/// What `task cancel` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The task was queued; it is now failed and will never start.
    Dequeued,
    /// The task is running; its owner was asked to kill the agent.
    Requested,
    /// The task is running and a request was already pending.
    AlreadyRequested,
}

/// `task cancel`.
pub fn cancel(cli: &mut Cli, id: TaskId, out: &mut dyn Write) -> anyhow::Result<CancelOutcome> {
    let record = cli
        .store
        .task(id)?
        .with_context(|| format!("no task {id}"))?;
    let outcome = match record.state() {
        TaskState::Queued => {
            cli.store.transition_task(
                id,
                TaskState::Failed {
                    reason: "cancelled before it started".into(),
                },
            )?;
            cli.store
                .add_event("cancel", Some(id), None, "cancelled before it started")?;
            writeln!(out, "Cancelled {id}; it had not started.")?;
            CancelOutcome::Dequeued
        }
        TaskState::Running => {
            if cli.store.request_cancel(id)? {
                cli.store
                    .add_event("cancel", Some(id), None, "cancel requested")?;
                writeln!(
                    out,
                    "Asked {id} to stop. The process running it kills the agent within a second."
                )?;
                CancelOutcome::Requested
            } else {
                writeln!(out, "{id} has already been asked to stop.")?;
                CancelOutcome::AlreadyRequested
            }
        }
        other => anyhow::bail!("{id} is {}; there is nothing to cancel", other.name()),
    };
    Ok(outcome)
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
    let now = swarm_core::Timestamp::now();
    if let Some(limit) = cli.store.rate_limit(agent_id, now)? {
        anyhow::bail!(
            "{} hit its usage limit and is free again in {}s; give the task to another agent",
            agent_id.as_str(),
            limit.until.0.saturating_sub(now.0).div_ceil(1000)
        );
    }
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
    // Simple tasks have no plan yet: empty owns = any path except .git / lock files.
    let owns: &[String] = &[];
    let Some(done) = dispatch_one(
        &mut cli.store,
        &IdleAgent {
            id: agent_id,
            provider: provider.as_ref(),
            context: &context,
        },
        &worktrees,
        repo,
        owns,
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

/// Where and how `task merge` merges.
#[derive(Debug, Clone)]
pub struct MergeOptions<'a> {
    /// Main checkout of the game repo.
    pub repo: &'a Path,
    /// Branch to merge into.
    pub target: &'a str,
    /// Project profile with the checks to run; `None` runs no checks.
    pub profile: Option<&'a Path>,
    /// Folder the task worktrees live in.
    pub worktree_root: &'a Path,
}

/// `task merge`: rebase a reviewed task on the target, run the checks, fast-forward.
///
/// Fails (non-zero exit) unless the task ends merged; the reason is printed and kept on the task.
pub async fn merge(
    cli: &mut Cli,
    id: TaskId,
    opts: &MergeOptions<'_>,
    out: &mut dyn Write,
) -> anyhow::Result<TaskState> {
    let profile = match opts.profile {
        Some(path) => ProjectProfile::load(path)?,
        None => {
            writeln!(out, "No --profile given: merging without project checks.")?;
            ProjectProfile::without_checks("none")
        }
    };
    let queue = MergeQueue::new(opts.repo, opts.target)?;
    let worktrees = Worktrees::new(opts.worktree_root)?;
    let result = queue
        .merge(
            &mut cli.store,
            id,
            &profile,
            &worktrees,
            CancellationToken::new(),
        )
        .await?;
    match (&result.state, &result.head) {
        (TaskState::Merged, Some(head)) => writeln!(
            out,
            "{id} merged into {} at {}.",
            opts.target,
            head.get(..10).unwrap_or(head)
        )?,
        (state, _) => {
            writeln!(
                out,
                "{id} is {}: {}",
                state.name(),
                state.reason().unwrap_or("")
            )?;
            anyhow::bail!("task {id} was not merged");
        }
    }
    Ok(result.state)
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
