//! Test helpers for Project Swarm: the `fake-agent` binary, temp repos and fixtures.
//!
//! [`FakeProvider`] drives `fake-agent` through the real [`swarm_providers::driver`], so engine
//! tests exercise the same code paths as real CLIs without any subscription.
#![forbid(unsafe_code)]

use std::ffi::OsString;

use swarm_core::{ProviderKind, SessionId, Timestamp};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;
use swarm_providers::{
    AgentEvent, EventParser, Invocation, LoginStatus, Provider, RunFile, RunRequest, RunStatus,
    Usage,
};

/// Name of the fake agent executable built by this crate.
pub const FAKE_AGENT_BIN: &str = "fake-agent";

/// Path of the built `fake-agent`, for tests in other packages (Cargo gives `CARGO_BIN_EXE_*`
/// only to this package's own tests). Binaries land in the profile folder (`target/debug`);
/// test executables sit a few folders below it (`deps/`, or `build/<pkg>/<hash>/out/` with
/// Cargo's newer build-dir layout), so look upward. `cargo test --workspace` builds it. `None`
/// if it has not been built.
pub fn fake_agent_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = format!("{FAKE_AGENT_BIN}{}", std::env::consts::EXE_SUFFIX);
    exe.ancestors()
        .skip(1)
        .take(6)
        .map(|dir| dir.join(&name))
        .find(|p| p.is_file())
}

/// A [`Provider`] for the `fake-agent` binary. `extra_args` script its behaviour per test
/// (e.g. `--rate-limit`, `--say hi`, `--sleep-ms 500`).
#[derive(Debug, Clone)]
pub struct FakeProvider {
    /// Path to the `fake-agent` executable.
    pub exe: String,
    /// Extra arguments for every run.
    pub extra_args: Vec<String>,
    /// Which provider kind to report (the fake stands in for any of them).
    pub kind: ProviderKind,
    /// Run files for every run (their placeholders go in `extra_args`).
    pub files: Vec<RunFile>,
}

impl FakeProvider {
    /// A fake provider for the given executable path.
    pub fn new(exe: impl Into<String>) -> Self {
        Self {
            exe: exe.into(),
            extra_args: Vec::new(),
            kind: ProviderKind::Claude,
            files: Vec::new(),
        }
    }

    /// Add scripted arguments.
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extra_args.extend(args.into_iter().map(Into::into));
        self
    }
}

impl Provider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn executable(&self) -> &str {
        &self.exe
    }

    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)> {
        vec![(
            "FAKE_AGENT_HOME".into(),
            profile.dir.clone().into_os_string(),
        )]
    }

    fn login_command(&self) -> Vec<OsString> {
        vec!["--login-interactive".into()]
    }

    fn login_check_command(&self) -> Vec<OsString> {
        // `extra_args` first so flags like `--sleep-ms` apply before `--login-status`.
        let mut args: Vec<OsString> = self.extra_args.iter().map(OsString::from).collect();
        args.push("--login-status".into());
        args
    }

    fn is_logged_in(&self, outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus {
        if !outcome.success() {
            return LoginStatus::Unknown {
                reason: format!("login check exited with {:?}", outcome.exit_code),
            };
        }
        let found = lines
            .iter()
            .filter(|l| l.stream == Stream::Stdout)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l.text).ok())
            .find_map(|v| v.get("logged_in").and_then(serde_json::Value::as_bool));
        match found {
            Some(true) => LoginStatus::LoggedIn,
            Some(false) => LoginStatus::LoggedOut,
            None => LoginStatus::Unknown {
                reason: "no login status in output".into(),
            },
        }
    }

    fn run(&self, request: &RunRequest) -> Invocation {
        let session = request
            .resume
            .as_ref()
            .map_or_else(|| "fake-session-1".to_owned(), |s| s.to_string());
        let mut args: Vec<OsString> = vec![
            "--prompt-stdin".into(),
            "--session".into(),
            session.into(),
            "--usage".into(),
            "120,30".into(),
        ];
        args.extend(
            swarm_providers::tier_args_for(self.kind, request.tier, None)
                .into_iter()
                .map(OsString::from),
        );
        args.extend(self.extra_args.iter().map(OsString::from));
        Invocation {
            args,
            stdin: StdinSource::Bytes(request.prompt.clone().into_bytes()),
            files: self.files.clone(),
        }
    }

    fn parser(&self, _request: &RunRequest) -> Box<dyn EventParser> {
        Box::new(FakeParser::default())
    }
}

/// Parses `fake-agent`'s JSON lines. Tolerates anything: unknown or broken lines become
/// [`AgentEvent::Unparsed`].
#[derive(Debug, Default)]
pub struct FakeParser {
    usage: Option<Usage>,
}

impl EventParser for FakeParser {
    fn line(&mut self, line: &OutputLine) -> Vec<AgentEvent> {
        if line.stream == Stream::Stderr {
            return vec![AgentEvent::Stderr {
                text: line.text.clone(),
            }];
        }
        let unparsed = || {
            vec![AgentEvent::Unparsed {
                text: line.text.clone(),
            }]
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return unparsed();
        };
        let str_field = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
        match str_field("type") {
            Some("start") => Vec::new(),
            Some("session") => str_field("id")
                .and_then(|id| SessionId::new(id).ok())
                .map(|session_id| vec![AgentEvent::SessionStarted { session_id }])
                .unwrap_or_else(unparsed),
            Some("text") => vec![AgentEvent::Text {
                text: str_field("text").unwrap_or_default().to_owned(),
            }],
            Some("file_write") => vec![AgentEvent::ToolUse {
                name: "write".into(),
                summary: str_field("path").unwrap_or_default().to_owned(),
            }],
            Some("usage") => {
                let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
                self.usage = Some(Usage {
                    input_tokens: n("input_tokens"),
                    output_tokens: n("output_tokens"),
                    ..Usage::default()
                });
                Vec::new()
            }
            Some("error") if str_field("kind") == Some("rate_limit") => {
                let reset_at = v
                    .get("reset_at_ms")
                    .and_then(serde_json::Value::as_u64)
                    .map(Timestamp)
                    .or_else(|| {
                        v.get("retry_after_s")
                            .and_then(serde_json::Value::as_u64)
                            .map(|s| {
                                Timestamp::now().saturating_add(std::time::Duration::from_secs(s))
                            })
                    });
                vec![AgentEvent::RateLimited { reset_at }]
            }
            Some("error") => vec![AgentEvent::Error {
                message: str_field("message").unwrap_or("error").to_owned(),
            }],
            Some("result") => {
                let is_error = v
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                vec![AgentEvent::Finished {
                    status: if is_error {
                        RunStatus::Failed {
                            reason: "the agent reported an error".into(),
                        }
                    } else {
                        RunStatus::Success
                    },
                    session_id: None,
                    usage: self.usage.clone(),
                    final_text: str_field("text").map(str::to_owned),
                    structured: v.get("structured").cloned(),
                }]
            }
            _ => unparsed(),
        }
    }

    fn finish(&mut self, _outcome: &ProcessOutcome) -> Vec<AgentEvent> {
        Vec::new()
    }
}
