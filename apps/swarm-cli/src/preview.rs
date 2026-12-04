//! `swarm-cli task preview`: serve one task worktree to Roblox Studio.

use std::io::{ErrorKind, Write};

use anyhow::{Context as _, bail, ensure};
use swarm_core::TaskId;
use swarm_engine::preview::{DEFAULT_PROJECT_FILE, PortPool, PreviewServer};
use tokio_util::sync::CancellationToken;

use crate::Cli;

/// How to serve the task worktree.
#[derive(Debug, clap::Args)]
pub struct PreviewOptions {
    /// Rojo executable name or path.
    #[arg(long, default_value = "rojo", value_name = "PROGRAM")]
    pub rojo: String,
    /// Project file relative to the task worktree.
    #[arg(long, default_value = DEFAULT_PROJECT_FILE, value_name = "FILE")]
    pub project: String,
    /// Localhost port. Defaults to a free port from the preview pool.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    pub port: Option<u16>,
}

/// Serve the recorded worktree until cancelled or Rojo exits.
pub async fn run(
    cli: &Cli,
    id: TaskId,
    opts: &PreviewOptions,
    cancel: CancellationToken,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let run = cli
        .store
        .task_run(id)?
        .with_context(|| format!("task {id} has no worktree"))?;
    ensure!(
        run.worktree.is_dir(),
        "task {id} worktree folder is missing or inaccessible: {:?}",
        run.worktree
    );
    let mut ports = match opts.port {
        Some(port) => PortPool::new(port..=port),
        None => PortPool::default(),
    };
    let port = ports.allocate(id)?;
    let mut server = PreviewServer::start_project(&run.worktree, &opts.project, port, &opts.rojo)?;
    let project_path = server.project_path().map(std::path::Path::to_path_buf);

    let result = async {
        cli.store
            .add_event("preview", Some(id), None, &format!("serving on port {port}"))?;
        writeln!(
            out,
            "Serving {id} on localhost:{port} — in Studio, connect the Rojo plugin to this port. Ctrl+C stops."
        )?;
        out.flush()?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(()),
            () = server.wait() => {
                for line in server.recent_output() {
                    let line = line.replace(char::is_control, "�");
                    writeln!(out, "{line}")?;
                }
                bail!("Rojo preview for {id} exited on port {port}");
            }
        }
    }
    .await;

    server.stop().await;
    let cleanup = if let Some(path) = project_path {
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                Err(err).with_context(|| format!("could not remove preview file {path:?}"))
            }
            _ => Ok(()),
        }
    } else {
        Ok(())
    };
    let event = cli.store.add_event("preview", Some(id), None, "stopped");
    cleanup?;
    event?;
    result?;
    writeln!(out, "Stopped.")?;
    Ok(())
}
