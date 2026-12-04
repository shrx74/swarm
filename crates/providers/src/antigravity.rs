//! Antigravity CLI (`agy`), the Google provider (Gemini CLI no longer serves subscriptions).
//!
//! Verified against agy 1.5.24 on 2026-12-04 (see `docs/providers.md` and the recorded fixtures
//! in `tests/fixtures/antigravity/`):
//!
//! - login: no subcommand; run `agy` interactively once. The login is stored in the Windows
//!   Credential Manager (one fixed entry), so it is shared by every profile of the OS user:
//!   [`LoginIsolation::MachineWide`]. `USERPROFILE`/`HOME` still move conversations and state.
//! - check: `agy usage --json` → `{"status":"SUCCESS", ...quota...}`
//! - run: `agy --input-format stream-json --output-format stream-json --mode accept-edits
//!   --print-timeout <n>s` with one `{"event":"user","message":{...}}` line on stdin. `-p` only
//!   takes the prompt as an argument (`-p -` is the literal prompt "-"), so stdin needs the
//!   stream-json input format. The input must not start with a BOM.
//! - resume: `--conversation <id>`; plans: `--json-schema <file>` → `result.structured_output`
//! - output: `init{conversation_id}`, `step_update{step_index, state, step_type, text_delta,
//!   tool_name, tool_info}`, `result{status, response, error, structured_output, usage,
//!   denied_actions}`
//! - a tool that headless mode cannot approve is denied, the run still ends `SUCCESS` with exit 0
//!   (empty `response`, `denied_actions`, explanation on stderr): checked here, not by exit code.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

use swarm_core::{ProviderKind, SessionId};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, RunStatus, Usage};
use crate::provider::{
    EventParser, Invocation, LoginIsolation, LoginStatus, Provider, RunFile, RunRequest,
};

/// Longest tool-use summary or error text passed on to the event log.
const MAX_SUMMARY: usize = 300;

/// Argument the driver replaces with the path of the written JSON schema.
pub const SCHEMA_PLACEHOLDER: &str = "{swarm:json-schema}";

/// The Antigravity CLI adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AntigravityProvider {
    /// Model id (`--model`, see `agy models`); `None` uses the account default.
    pub model: Option<String>,
}

/// The stdin line that carries the prompt (`--input-format stream-json`).
pub fn stdin_message(prompt: &str) -> String {
    let message = serde_json::json!({
        "event": "user",
        "message": {"role": "user", "content": prompt},
    });
    format!("{message}\n")
}

impl Provider for AntigravityProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }

    /// Headless agy refuses every shell command, even with `--mode accept-edits`, and the
    /// refusal ends the turn with an empty answer (recorded in `docs/providers.md`).
    fn allows_shell_commands(&self) -> bool {
        false
    }

    fn executable(&self) -> &str {
        "agy"
    }

    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)> {
        // Moves conversations and CLI state; the login itself stays machine-wide.
        let home = profile.dir.clone().into_os_string();
        vec![("USERPROFILE".into(), home.clone()), ("HOME".into(), home)]
    }

    fn login_command(&self) -> Vec<OsString> {
        Vec::new()
    }

    fn login_isolation(&self) -> LoginIsolation {
        LoginIsolation::MachineWide
    }

    fn login_check_command(&self) -> Vec<OsString> {
        vec!["usage".into(), "--json".into()]
    }

    fn is_logged_in(&self, _outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus {
        let response = usage_response(lines);
        let found = response
            .as_ref()
            .and_then(|v| Some((str_at(v, "status")?, str_at(v, "error").unwrap_or_default())));
        match found {
            Some(("SUCCESS", _)) => LoginStatus::LoggedIn,
            Some((_, error)) if looks_logged_out(error) => LoginStatus::LoggedOut,
            Some((status, error)) => LoginStatus::Unknown {
                reason: truncate(&format!("`agy usage` said {status}: {error}"), MAX_SUMMARY),
            },
            None => {
                let stderr = lines
                    .iter()
                    .filter(|l| l.stream == Stream::Stderr)
                    .any(|l| looks_logged_out(&l.text));
                if stderr {
                    LoginStatus::LoggedOut
                } else {
                    LoginStatus::Unknown {
                        reason: "`agy usage --json` did not report a status".into(),
                    }
                }
            }
        }
    }

    fn headroom(&self, status_output: &[OutputLine]) -> Option<u16> {
        let response = usage_response(status_output)?;
        if str_at(&response, "status")? != "SUCCESS" {
            return None;
        }

        let groups = response
            .get("command")?
            .get("data")?
            .get("groups")?
            .as_array()?;
        let mut minimum = f64::INFINITY;
        for group in groups {
            let buckets = group.get("buckets")?.as_array()?;
            if buckets.is_empty() {
                return None;
            }
            for bucket in buckets {
                let fraction = bucket.get("remaining_fraction")?.as_f64()?;
                minimum = minimum.min(fraction);
            }
        }
        minimum
            .is_finite()
            .then(|| (minimum.clamp(0.0, 1.0) * 1000.0).floor() as u16)
    }

    fn run(&self, request: &RunRequest) -> Invocation {
        let mut args: Vec<OsString> = [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--mode",
            "accept-edits",
            "--print-timeout",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        // The driver's deadline is the authority; this lets agy stop cleanly at the same time.
        args.push(format!("{}s", request.timeout.as_secs().max(1)).into());
        if let Some(model) = self
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
        {
            args.push("--model".into());
            args.push(model.into());
        }
        args.extend(
            crate::tiers::tier_args_for(self.kind(), request.tier, self.model.as_deref())
                .into_iter()
                .map(OsString::from),
        );
        if let Some(session) = &request.resume {
            args.push("--conversation".into());
            args.push(session.as_str().into());
        }
        let mut files = Vec::new();
        if let Some(schema) = &request.output_schema {
            args.push("--json-schema".into());
            args.push(SCHEMA_PLACEHOLDER.into());
            files.push(RunFile {
                placeholder: SCHEMA_PLACEHOLDER.into(),
                extension: "json".into(),
                contents: schema.to_string(),
            });
        }
        Invocation {
            args,
            stdin: StdinSource::Bytes(stdin_message(&request.prompt).into_bytes()),
            files,
        }
    }

    fn parser(&self, request: &RunRequest) -> Box<dyn EventParser> {
        Box::new(AntigravityParser::new(request.output_schema.is_some()))
    }
}

/// Parses `agy --output-format stream-json` lines.
#[derive(Debug, Default)]
pub struct AntigravityParser {
    expect_structured: bool,
    /// Text deltas of agent responses not yet finished, by step index.
    pending_text: HashMap<u64, String>,
    /// Tool steps already reported.
    seen_tools: HashSet<u64>,
}

impl AntigravityParser {
    /// A parser; `expect_structured` makes a result without `structured_output` a failure.
    pub fn new(expect_structured: bool) -> Self {
        Self {
            expect_structured,
            ..Self::default()
        }
    }
}

impl EventParser for AntigravityParser {
    fn line(&mut self, line: &OutputLine) -> Vec<AgentEvent> {
        if line.stream == Stream::Stderr {
            let mut events = vec![AgentEvent::Stderr {
                text: line.text.clone(),
            }];
            let trimmed = line.text.trim_start();
            if let Some(message) = trimmed.strip_prefix("error:") {
                events.push(AgentEvent::Error {
                    message: truncate(message.trim(), MAX_SUMMARY),
                });
            } else if let Some(message) = trimmed.strip_prefix("jetski:") {
                events.push(AgentEvent::Warning {
                    message: truncate(message.trim(), MAX_SUMMARY),
                });
            }
            return events;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return vec![AgentEvent::Unparsed {
                text: line.text.clone(),
            }];
        };
        match str_at(&v, "event") {
            Some("init") => str_at(&v, "conversation_id")
                .and_then(|s| SessionId::new(s).ok())
                .map(|session_id| vec![AgentEvent::SessionStarted { session_id }])
                .unwrap_or_default(),
            Some("step_update") => v
                .get("step_update")
                .map(|s| self.step(s))
                .unwrap_or_default(),
            Some("result") => v.get("result").map(|r| self.result(r)).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, _outcome: &ProcessOutcome) -> Vec<AgentEvent> {
        Vec::new()
    }
}

impl AntigravityParser {
    fn step(&mut self, s: &serde_json::Value) -> Vec<AgentEvent> {
        let Some(index) = s.get("step_index").and_then(serde_json::Value::as_u64) else {
            return Vec::new();
        };
        let state = str_at(s, "state").unwrap_or_default();
        match str_at(s, "step_type") {
            Some("agent_response") => {
                let text = self.pending_text.entry(index).or_default();
                if let Some(delta) = str_at(s, "text_delta") {
                    text.push_str(delta);
                }
                if state == "ACTIVE" {
                    return Vec::new();
                }
                let text = self.pending_text.remove(&index).unwrap_or_default();
                let text = text.trim();
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![AgentEvent::Text {
                        text: text.to_owned(),
                    }]
                }
            }
            Some("tool") => {
                let name = str_at(s, "tool_name").unwrap_or("tool").to_owned();
                let mut events = Vec::new();
                if self.seen_tools.insert(index) {
                    let summary = s
                        .get("tool_info")
                        .and_then(|i| i.get("parameters"))
                        .map(parameters_summary)
                        .unwrap_or_default();
                    events.push(AgentEvent::ToolUse {
                        name: name.clone(),
                        summary: truncate(&summary, MAX_SUMMARY),
                    });
                }
                if state == "ERROR" {
                    let message = s
                        .get("tool_info")
                        .and_then(|i| i.get("error"))
                        .and_then(|e| str_at(e, "message"))
                        .unwrap_or("failed");
                    events.push(AgentEvent::Warning {
                        message: truncate(&format!("{name}: {message}"), MAX_SUMMARY),
                    });
                }
                events
            }
            _ => Vec::new(),
        }
    }

    fn result(&self, r: &serde_json::Value) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        let denied: Vec<String> = r
            .get("denied_actions")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|d| {
                        str_at(d, "display_name")
                            .or_else(|| str_at(d, "action"))
                            .unwrap_or("a tool")
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        for tool in &denied {
            events.push(AgentEvent::Error {
                message: format!("permission denied: {tool}"),
            });
        }

        let response = str_at(r, "response").map(str::to_owned);
        let structured = r.get("structured_output").filter(|s| !s.is_null()).cloned();
        let answered = response.as_deref().is_some_and(|t| !t.trim().is_empty());
        let status = match str_at(r, "status") {
            Some("SUCCESS") => {
                if self.expect_structured && structured.is_none() {
                    RunStatus::Failed {
                        reason: with_denials(
                            "a JSON schema was requested but the result has no structured_output",
                            &denied,
                        ),
                    }
                } else if !answered && structured.is_none() && !denied.is_empty() {
                    // agy reports SUCCESS (exit 0) when a denied tool left it with nothing.
                    RunStatus::Failed {
                        reason: with_denials("no answer", &denied),
                    }
                } else {
                    RunStatus::Success
                }
            }
            other => {
                let error = str_at(r, "error")
                    .filter(|e| !e.is_empty())
                    .unwrap_or(other.unwrap_or("no status"));
                if is_limit(error) {
                    RunStatus::RateLimited { reset_at: None }
                } else {
                    RunStatus::Failed {
                        reason: truncate(error, MAX_SUMMARY),
                    }
                }
            }
        };

        events.push(AgentEvent::Finished {
            status,
            session_id: str_at(r, "conversation_id").and_then(|s| SessionId::new(s).ok()),
            usage: usage_of(r),
            final_text: response.map(|t| t.trim_end().to_owned()),
            structured,
        });
        events
    }
}

fn with_denials(reason: &str, denied: &[String]) -> String {
    if denied.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason} (headless mode denied: {})", denied.join(", "))
    }
}

/// The path or command a tool step acted on.
fn parameters_summary(p: &serde_json::Value) -> String {
    [
        "Path",
        "CommandLine",
        "AbsolutePath",
        "TargetFile",
        "SearchPath",
        "Query",
        "Url",
    ]
    .iter()
    .find_map(|k| str_at(p, k))
    .unwrap_or_default()
    .to_owned()
}

fn usage_response(lines: &[OutputLine]) -> Option<serde_json::Value> {
    lines
        .iter()
        .filter(|l| l.stream == Stream::Stdout)
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l.text).ok())
        .find(|v| str_at(v, "status").is_some())
}

fn looks_logged_out(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not authenticated",
        "not logged in",
        "sign in",
        "unauthenticated",
        "auth error",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// Whether an error message means a usage or rate limit.
fn is_limit(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "usage limit",
        "rate limit",
        "quota",
        "429",
        "resource_exhausted",
        "too many requests",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn usage_of(r: &serde_json::Value) -> Option<Usage> {
    let u = r.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(serde_json::Value::as_u64);
    let usage = Usage {
        input_tokens: n("input_tokens"),
        output_tokens: n("output_tokens"),
        cache_read_tokens: n("cache_read_tokens"),
        // agy reports quota fractions (`agy usage`), not a cost.
        cost_usd_micros: None,
    };
    (!usage.is_empty()).then_some(usage)
}

fn str_at<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(serde_json::Value::as_str)
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s.get(..i).unwrap_or(s)),
        None => s.to_owned(),
    }
}
