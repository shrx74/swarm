//! Commands for recovering held or failed tasks.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context as _, ensure};
use swarm_core::TaskId;
use swarm_engine::{RecoverError, Recovered};
use swarm_git::Worktrees;

use crate::{Cli, task};

/// The task and repository for an attempt that will be removed.
#[derive(Debug, clap::Args)]
pub struct AttemptArgs {
    /// Task id, e.g. t7.
    #[arg(value_parser = task::parse_task_id)]
    pub id: TaskId,
    /// Main checkout of the game repository.
    #[arg(long, value_name = "PATH")]
    pub repo: PathBuf,
    /// Folder the worktrees live in (default: C:\swarm-wt, or /tmp/swarm-wt).
    #[arg(long, value_name = "PATH")]
    pub worktree_root: Option<PathBuf>,
}

/// An attempt to discard with explicit confirmation.
#[derive(Debug, clap::Args)]
pub struct DiscardArgs {
    #[command(flatten)]
    pub attempt: AttemptArgs,
    /// Confirm deletion of the worktree and branch (required).
    #[arg(long)]
    pub yes: bool,
}

impl AttemptArgs {
    fn paths(&self) -> anyhow::Result<(PathBuf, Worktrees)> {
        let repo = std::path::absolute(&self.repo)
            .with_context(|| format!("invalid repo {:?}", self.repo))?;
        let root = match &self.worktree_root {
            Some(path) => std::path::absolute(path)
                .with_context(|| format!("invalid worktree folder {path:?}"))?,
            None => swarm_git::default_root(),
        };
        Ok((repo, Worktrees::new(root)?))
    }
}

/// Remove the attempt and queue the task again, resubmitting it if it failed.
pub async fn requeue(cli: &mut Cli, args: &AttemptArgs, out: &mut dyn Write) -> anyhow::Result<()> {
    let (repo, worktrees) = args.paths()?;
    let result = swarm_engine::requeue(&mut cli.store, &worktrees, &repo, args.id).await;
    report(result, out)
}

/// Send the held result on to verification and merge.
pub fn accept(cli: &mut Cli, id: TaskId, out: &mut dyn Write) -> anyhow::Result<()> {
    report(swarm_engine::accept(&mut cli.store, id), out)
}

/// Remove the attempt and leave the task failed after explicit confirmation.
pub async fn discard(cli: &mut Cli, args: &DiscardArgs, out: &mut dyn Write) -> anyhow::Result<()> {
    ensure!(
        args.yes,
        "discarding a task deletes its worktree and branch; pass --yes to confirm"
    );
    let (repo, worktrees) = args.attempt.paths()?;
    let result = swarm_engine::discard(&mut cli.store, &worktrees, &repo, args.attempt.id).await;
    report(result, out)
}

fn report(result: Result<Recovered, RecoverError>, out: &mut dyn Write) -> anyhow::Result<()> {
    // Preserve the engine's user-facing message when main prints the error chain.
    match result.map_err(|err| anyhow::Error::msg(err.to_string()))? {
        Recovered::Requeued(id) => writeln!(out, "{id} is queued again.")?,
        Recovered::Resubmitted { from, new } => {
            writeln!(out, "{from} failed, so it was submitted again as {new}.")?;
        }
        Recovered::Accepted(id) => {
            writeln!(
                out,
                "{id} goes on to verification and merge (checks still run)."
            )?;
        }
        Recovered::Discarded(id) => writeln!(out, "{id} discarded: worktree and branch removed.")?,
    }
    Ok(())
}
