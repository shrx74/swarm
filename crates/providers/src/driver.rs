//! Runs a [`Provider`] through `platform::process`.
//!
//! Guarantees for [`run`]: once the process has started, the event stream ends with exactly one
//! [`AgentEvent::Finished`], whatever the CLI printed (or failed to print). A timeout or cancel
//! always wins over what the CLI reported. If the process cannot be started, [`run`] returns an
//! error and sends no events.

use std::ffi::OsString;
use std::time::Duration;

use swarm_core::SessionId;
use swarm_platform::process::{
    self, EndReason, OutputLine, ProcessError, ProcessOutcome, ProcessSpec,
};
use swarm_platform::profiles::Profile;
use swarm_platform::program::{self, Launch, ResolveError};
use swarm_platform::prompt_file::PromptFile;
use swarm_platform::pty::{self, PtyError, PtyInput, PtySession, PtySpec};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::{AgentEvent, RunStatus, Usage};
use crate::provider::{Invocation, LoginStatus, Provider, RunRequest};

/// Errors that stop a run or check before it produces a result.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// The CLI could not be found or its launcher could not be understood.
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    /// The process could not be started or supervised.
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// The request itself is unusable (e.g. the worktree does not exist).
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The interactive login terminal could not be started.
    #[error(transparent)]
    Pty(#[from] PtyError),
    /// A file the run needs (e.g. a JSON schema) could not be written.
    #[error("could not write a run file: {0}")]
    RunFile(#[source] std::io::Error),
}

/// Everything needed to start one agent's CLI: its profile and the resolved program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentContext {
    /// The agent's profile folder.
    pub profile: Profile,
    /// How to start the CLI.
    pub launch: Launch,
}

impl AgentContext {
    /// Resolve the provider's CLI on `PATH` for this profile.
    pub fn resolve(provider: &dyn Provider, profile: Profile) -> Result<Self, ProviderError> {
        Ok(Self {
            launch: program::resolve(provider.executable())?,
            profile,
        })
    }
}

/// The end of a run, as also sent in the final [`AgentEvent::Finished`].
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    /// How it ended.
    pub status: RunStatus,
    /// Conversation id, if known (needed to resume).
    pub session_id: Option<SessionId>,
    /// Usage, if reported.
    pub usage: Option<Usage>,
    /// The agent's final message, if any.
    pub final_text: Option<String>,
    /// Structured output, if requested and returned.
    pub structured: Option<serde_json::Value>,
    /// What happened to the process.
    pub process: ProcessOutcome,
}

fn base_spec(
    provider: &dyn Provider,
    ctx: &AgentContext,
    args: Vec<OsString>,
    timeout: Duration,
) -> ProcessSpec {
    let mut spec = ProcessSpec::from_launch(ctx.launch.clone(), timeout).args(args);
    spec.env_set.extend(provider.profile_env(&ctx.profile));
    spec
}

/// Ask the CLI whether this profile is logged in.
pub async fn check_login(
    provider: &dyn Provider,
    ctx: &AgentContext,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<LoginStatus, ProviderError> {
    let (outcome, lines) = run_status_check(provider, ctx, timeout, cancel).await?;
    Ok(match outcome.end {
        EndReason::TimedOut => LoginStatus::Unknown {
            reason: "login check timed out".into(),
        },
        EndReason::Cancelled => LoginStatus::Unknown {
            reason: "login check cancelled".into(),
        },
        EndReason::Exited => provider.is_logged_in(&outcome, &lines),
    })
}

/// Read remaining quota in permille using the provider's login-status command.
/// Returns `None` when the command does not complete successfully or quota is unknown.
pub async fn check_headroom(
    provider: &dyn Provider,
    ctx: &AgentContext,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<u16>, ProviderError> {
    Ok(check_quota(provider, ctx, timeout, cancel)
        .await?
        .map(|q| q.headroom_permille))
}

/// Read a full remaining-quota snapshot using the provider's login-status command.
/// Returns `None` when the command fails or the provider does not report quota.
pub async fn check_quota(
    provider: &dyn Provider,
    ctx: &AgentContext,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<crate::QuotaSnapshot>, ProviderError> {
    let (outcome, lines) = run_status_check(provider, ctx, timeout, cancel).await?;
    Ok(if outcome.success() {
        provider.quota_snapshot(&lines)
    } else {
        None
    })
}

async fn run_status_check(
    provider: &dyn Provider,
    ctx: &AgentContext,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<(ProcessOutcome, Vec<OutputLine>), ProcessError> {
    let spec = base_spec(provider, ctx, provider.login_check_command(), timeout)
        .cwd(ctx.profile.dir.clone());
    process::run_collect(spec, cancel).await
}

/// A provider login running in a pseudo-terminal: show `output` in a terminal view, send the
/// person's keystrokes through `input`, then `session.wait(..)` and confirm with
/// [`check_login`].
#[derive(Debug)]
pub struct LoginSession {
    /// The running login (wait for it; dropping it kills the CLI).
    pub session: PtySession,
    /// Keystrokes and resizes.
    pub input: PtyInput,
    /// Raw terminal output (escape sequences included).
    pub output: mpsc::Receiver<Vec<u8>>,
}

/// Start the provider's interactive login for this agent's profile in a pseudo-terminal of
/// `rows` × `cols`. The profile environment is set and the profile folder is the working
/// directory, so the login lands in this profile only (unless the provider is
/// [`LoginIsolation::MachineWide`](crate::LoginIsolation::MachineWide)).
pub fn start_login(
    provider: &dyn Provider,
    ctx: &AgentContext,
    rows: u16,
    cols: u16,
) -> Result<LoginSession, ProviderError> {
    let mut spec = PtySpec::from_launch(ctx.launch.clone())
        .args(provider.login_command())
        .cwd(ctx.profile.dir.clone())
        .size(rows, cols);
    spec.env_set.extend(provider.profile_env(&ctx.profile));
    let (session, input, output) = pty::spawn(spec)?;
    Ok(LoginSession {
        session,
        input,
        output,
    })
}

/// Run one request, streaming events to `events`. A closed receiver is fine.
pub async fn run(
    provider: &dyn Provider,
    ctx: &AgentContext,
    request: RunRequest,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<RunSummary, ProviderError> {
    if !request.worktree.is_dir() {
        return Err(ProviderError::InvalidRequest(format!(
            "worktree {:?} does not exist",
            request.worktree
        )));
    }
    let mut invocation = provider.run(&request);
    // Kept alive until the process has ended; each file is deleted on drop.
    let _run_files = write_run_files(&ctx.profile, &mut invocation)?;
    let mut spec =
        base_spec(provider, ctx, invocation.args, request.timeout).cwd(request.worktree.clone());
    spec.stdin = invocation.stdin;

    let (line_tx, mut line_rx) = mpsc::channel::<OutputLine>(256);
    let process_task = tokio::spawn(process::run(spec, line_tx, cancel));

    let mut tracker = Tracker::new(events, request.resume.clone());
    let mut parser = provider.parser(&request);
    while let Some(line) = line_rx.recv().await {
        for event in parser.line(&line) {
            tracker.observe(event).await;
        }
    }

    let outcome = match process_task.await {
        Ok(result) => result?,
        Err(join) => {
            return Err(ProviderError::Process(ProcessError::Supervise {
                program: ctx.launch.program.clone(),
                source: std::io::Error::other(join.to_string()),
            }));
        }
    };
    for event in parser.finish(&outcome) {
        tracker.observe(event).await;
    }
    Ok(tracker.finish(outcome).await)
}

/// Folder inside a profile where run files live (never the worktree, so agents cannot commit
/// them).
pub const RUN_FILES_DIR: &str = "run-files";

fn write_run_files(
    profile: &Profile,
    invocation: &mut Invocation,
) -> Result<Vec<PromptFile>, ProviderError> {
    let dir = profile.dir.join(RUN_FILES_DIR);
    let mut written = Vec::with_capacity(invocation.files.len());
    for file in std::mem::take(&mut invocation.files) {
        let mut slots = invocation
            .args
            .iter_mut()
            .filter(|a| a.as_os_str() == file.placeholder.as_str());
        let (Some(slot), None) = (slots.next(), slots.next()) else {
            return Err(ProviderError::InvalidRequest(format!(
                "run file placeholder {:?} must appear exactly once in the arguments",
                file.placeholder
            )));
        };
        let guard = PromptFile::create_with_extension(&dir, &file.extension, &file.contents)
            .map_err(ProviderError::RunFile)?;
        *slot = guard.path().as_os_str().to_owned();
        written.push(guard);
    }
    Ok(written)
}

/// Forwards events, remembers what the final event needs, and holds back any `Finished` the
/// parser produced so exactly one goes out, last.
struct Tracker {
    events: mpsc::Sender<AgentEvent>,
    receiver_open: bool,
    session_id: Option<SessionId>,
    rate_limit: Option<Option<swarm_core::Timestamp>>,
    last_error: Option<String>,
    finished: Option<AgentEvent>,
}

impl Tracker {
    fn new(events: mpsc::Sender<AgentEvent>, resumed: Option<SessionId>) -> Self {
        Self {
            events,
            receiver_open: true,
            session_id: resumed,
            rate_limit: None,
            last_error: None,
            finished: None,
        }
    }

    async fn send(&mut self, event: AgentEvent) {
        if self.receiver_open && self.events.send(event).await.is_err() {
            self.receiver_open = false;
        }
    }

    async fn observe(&mut self, event: AgentEvent) {
        match &event {
            AgentEvent::Finished { .. } => {
                // Keep the latest; it is sent at the very end.
                self.finished = Some(event);
                return;
            }
            AgentEvent::SessionStarted { session_id } => {
                self.session_id = Some(session_id.clone());
            }
            AgentEvent::RateLimited { reset_at } => {
                self.rate_limit = Some(reset_at.or(self.rate_limit.flatten()));
            }
            AgentEvent::Error { message } => self.last_error = Some(message.clone()),
            _ => {}
        }
        self.send(event).await;
    }

    async fn finish(mut self, process: ProcessOutcome) -> RunSummary {
        let (mut status, session_id, usage, final_text, structured) = match self.finished.take() {
            Some(AgentEvent::Finished {
                status,
                session_id,
                usage,
                final_text,
                structured,
            }) => (status, session_id, usage, final_text, structured),
            _ => (self.fallback_status(&process), None, None, None, None),
        };
        // The process outcome is authoritative for timeouts and cancels.
        match process.end {
            EndReason::TimedOut => status = RunStatus::TimedOut,
            EndReason::Cancelled => status = RunStatus::Cancelled,
            EndReason::Exited => {
                if let Some(signaled_reset) = self.rate_limit {
                    match &mut status {
                        RunStatus::RateLimited { reset_at } => {
                            *reset_at = reset_at.or(signaled_reset);
                        }
                        RunStatus::Failed { .. } => {
                            status = RunStatus::RateLimited {
                                reset_at: signaled_reset,
                            };
                        }
                        _ => {}
                    }
                }
            }
        }
        let session_id = session_id.or_else(|| self.session_id.clone());
        let summary = RunSummary {
            status,
            session_id,
            usage,
            final_text,
            structured,
            process,
        };
        self.send(AgentEvent::Finished {
            status: summary.status.clone(),
            session_id: summary.session_id.clone(),
            usage: summary.usage.clone(),
            final_text: summary.final_text.clone(),
            structured: summary.structured.clone(),
        })
        .await;
        summary
    }

    fn fallback_status(&self, process: &ProcessOutcome) -> RunStatus {
        if let Some(reset_at) = self.rate_limit {
            return RunStatus::RateLimited { reset_at };
        }
        let reason = match (&self.last_error, process.exit_code) {
            (Some(msg), _) => msg.clone(),
            (None, Some(0)) => "the CLI exited without reporting a result".into(),
            (None, Some(code)) => format!("the CLI exited with code {code} without a result"),
            (None, None) => "the CLI was terminated without a result".into(),
        };
        RunStatus::Failed { reason }
    }
}
