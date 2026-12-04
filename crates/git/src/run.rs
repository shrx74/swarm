//! Shared `git -C <repo> …` runner through `platform::process`.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use swarm_platform::process::{self, OutputLine, ProcessSpec, Stream};
use tokio_util::sync::CancellationToken;

use crate::GitError;

pub(crate) async fn git(repo: &Path, args: &[OsString]) -> Result<String, GitError> {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(120))
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repo);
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
    let stdout = collect(&lines, Stream::Stdout);
    let stderr = collect(&lines, Stream::Stderr);
    if !outcome.success() {
        return Err(GitError::Command {
            command: shown,
            code: outcome.exit_code,
            stdout,
            stderr,
        });
    }
    Ok(stdout)
}

pub(crate) fn collect(lines: &[OutputLine], stream: Stream) -> String {
    lines
        .iter()
        .filter(|line| line.stream == stream)
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
