//! The `Provider` trait: what Swarm needs to know about one agent CLI.
//!
//! A provider does no I/O. It says how to invoke the CLI and how to read its output; the
//! [`driver`](crate::driver) runs the process through `platform::process`. That keeps every
//! adapter testable with recorded output and no subscriptions.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use swarm_core::{EffortTier, ProviderKind, SessionId, Timestamp};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, QuotaSnapshot, RunStatus, Usage};

/// What to run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRequest {
    /// Effort settings for this invocation.
    pub tier: EffortTier,
    /// Full, standalone instructions for the agent.
    pub prompt: String,
    /// The worktree the agent works in.
    pub worktree: PathBuf,
    /// Use read-only permissions where the provider supports them. Workers use `false`.
    pub read_only: bool,
    /// Continue this conversation instead of starting a new one (retries with feedback).
    pub resume: Option<SessionId>,
    /// Ask for a final answer matching this JSON schema (orchestrator plans and verdicts).
    pub output_schema: Option<serde_json::Value>,
    /// Wall-clock limit for the run.
    pub timeout: Duration,
}

/// How to invoke the CLI for one run: arguments after the resolved program, and stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// Arguments (the prompt should normally go on stdin, not here).
    pub args: Vec<OsString>,
    /// What the CLI reads on stdin.
    pub stdin: StdinSource,
    /// Files the CLI reads by path (e.g. a JSON schema). The driver writes each one to the
    /// agent's profile folder for the length of the run and puts its path in place of the
    /// argument equal to its placeholder.
    pub files: Vec<RunFile>,
}

impl Invocation {
    /// An invocation with no run files.
    pub fn new(args: Vec<OsString>, stdin: StdinSource) -> Self {
        Self {
            args,
            stdin,
            files: Vec::new(),
        }
    }
}

/// A file a run needs on disk, referenced from the arguments by a placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFile {
    /// The argument to replace with the file's path. Must occur exactly once.
    pub placeholder: String,
    /// File extension, without the dot (e.g. `json`).
    pub extension: String,
    /// What to write.
    pub contents: String,
}

/// Result of a login check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginStatus {
    /// The profile has a working login.
    LoggedIn,
    /// The profile has no login.
    LoggedOut,
    /// Could not tell (unexpected output, CLI error). The reason goes to the event log.
    Unknown {
        /// Why.
        reason: String,
    },
}

/// Turns one run's output lines into events. One parser per run; it may keep state.
pub trait EventParser: Send {
    /// Events for one output line (stdout or stderr). Must never panic on any input.
    fn line(&mut self, line: &OutputLine) -> Vec<AgentEvent>;

    /// Events once the process has ended. Should include the final
    /// [`AgentEvent::Finished`] if the output contained enough to build it; the driver supplies
    /// one otherwise.
    fn finish(&mut self, outcome: &ProcessOutcome) -> Vec<AgentEvent>;
}

/// Whether a provider's login can be kept apart per profile folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginIsolation {
    /// Each profile folder holds its own login (two accounts can run side by side).
    PerProfile,
    /// The login lives outside the profile (e.g. the OS credential store), shared by every
    /// profile of this provider for the OS user: only one agent of this provider makes sense.
    MachineWide,
}

/// One agent CLI.
pub trait Provider: Send + Sync {
    /// Which provider this is.
    fn kind(&self) -> ProviderKind;

    /// Name of the CLI to look up on `PATH` (e.g. `claude`, `codex`, `cursor-agent`).
    fn executable(&self) -> &str;

    /// Environment that points the CLI at the agent's profile folder, so each account keeps its
    /// own login (e.g. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `HOME` + `USERPROFILE`).
    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)>;

    /// Arguments that start the CLI's interactive login. Run in a terminal by the caller. Empty
    /// means "run the CLI with no arguments and sign in there".
    fn login_command(&self) -> Vec<OsString>;

    /// Whether [`profile_env`](Self::profile_env) really separates logins.
    fn login_isolation(&self) -> LoginIsolation {
        LoginIsolation::PerProfile
    }

    /// Arguments for a quick, non-interactive login check.
    fn login_check_command(&self) -> Vec<OsString>;

    /// Interpret the login check's result.
    fn is_logged_in(&self, outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus;

    /// Remaining quota from login-check output in permille (0 = used up, 1000 = untouched),
    /// or `None` when the provider does not report usable quota.
    fn headroom(&self, status_output: &[OutputLine]) -> Option<u16> {
        self.quota_snapshot(status_output)
            .map(|s| s.headroom_permille)
    }

    /// Full remaining-quota snapshot from login-check output, when the provider reports it.
    fn quota_snapshot(&self, _status_output: &[OutputLine]) -> Option<QuotaSnapshot> {
        None
    }

    /// How to invoke the CLI for `request` (new run or resume).
    fn run(&self, request: &RunRequest) -> Invocation;

    /// A fresh parser for one run's output (it may need to know what was requested, e.g.
    /// whether structured output is expected).
    fn parser(&self, request: &RunRequest) -> Box<dyn EventParser>;

    /// If `event` means "usage limit hit", when the limit resets (if known).
    fn detect_rate_limit(&self, event: &AgentEvent) -> Option<Option<Timestamp>> {
        match event {
            AgentEvent::RateLimited { reset_at }
            | AgentEvent::Finished {
                status: RunStatus::RateLimited { reset_at },
                ..
            } => Some(*reset_at),
            _ => None,
        }
    }

    /// Whether a headless run may use shell commands. When `false` (agy: any denied command
    /// ends the turn), worker prompts tell the agent to only read and edit files.
    fn allows_shell_commands(&self) -> bool {
        true
    }

    /// Usage reported in a run's final event.
    fn usage(&self, finished: &AgentEvent) -> Option<Usage> {
        match finished {
            AgentEvent::Finished { usage, .. } => usage.clone(),
            _ => None,
        }
    }
}

/// The schema as sent to a CLI's JSON-schema flag: a copy without the top-level `$schema`
/// keyword. schemars emits `"$schema": ".../draft/2020-12/schema"`, which Claude Code 2.1.336
/// rejects ("not a valid JSON Schema: no schema with key or ref"), failing every plan, review
/// and best-of selection. The keyword only names the dialect; dropping it changes nothing else.
pub fn cli_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut schema = schema.clone();
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
    }
    schema
}
