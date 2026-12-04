//! Shared `git -C <repo> …` runner through `platform::process`.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use swarm_platform::process::{self, EndReason, OutputLine, ProcessOutcome, ProcessSpec, Stream};
use tokio_util::sync::CancellationToken;

use crate::GitError;

pub(crate) async fn git(repo: &Path, args: &[OsString]) -> Result<String, GitError> {
    let output = run_git(repo, args, false).await?;
    if !output.outcome.success() {
        return Err(output.command_error());
    }
    Ok(collect(&output.lines, Stream::Stdout))
}

pub(crate) struct GitOutput {
    command: String,
    pub(crate) outcome: ProcessOutcome,
    pub(crate) lines: Vec<OutputLine>,
}

impl GitOutput {
    pub(crate) fn command_error(&self) -> GitError {
        GitError::Command {
            command: self.command.clone(),
            code: (self.outcome.end == EndReason::Exited)
                .then_some(self.outcome.exit_code)
                .flatten(),
            stdout: collect(&self.lines, Stream::Stdout),
            stderr: collect(&self.lines, Stream::Stderr),
        }
    }
}

pub(crate) async fn run_git(
    repo: &Path,
    args: &[OsString],
    nul_delimited_stdout: bool,
) -> Result<GitOutput, GitError> {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(120))
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repo);
    spec.nul_delimited_stdout = nul_delimited_stdout;
    for arg in args {
        spec = spec.arg(arg);
    }
    let shown = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .map_err(|source| GitError::Process {
            command: shown.clone(),
            source,
        })?;
    Ok(GitOutput {
        command: shown,
        outcome,
        lines,
    })
}

pub(crate) fn collect(lines: &[OutputLine], stream: Stream) -> String {
    lines
        .iter()
        .filter(|line| line.stream == stream)
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
