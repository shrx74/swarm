//! Cursor Agent CLI (`cursor-agent`, also `agent`).
//!
//! Verified against Cursor Agent 2026.12.02-8b70b6c on 2026-12-04 (see `docs/providers.md` and
//! the recorded fixtures in `tests/fixtures/cursor/`):
//!
//! - profile: `USERPROFILE` + `HOME` + `APPDATA` = the profile folder. The login lives under
//!   `%APPDATA%`; overriding only `HOME`/`USERPROFILE` still sees the machine's normal login.
//! - login: `cursor-agent login`; check: `cursor-agent status --format json` →
//!   `{"isAuthenticated": bool, ...}` (exit 0 either way)
//! - run: `cursor-agent -p --force --trust --output-format stream-json --workspace <worktree>`
//!   with the prompt on stdin. Stdin only reaches the CLI when it is started through its `node`
//!   entry, which `platform::program` does; the PowerShell launcher drops it.
//! - resume: `--resume <session_id>` (same session id comes back)
//! - no JSON-schema flag: when a schema is requested the prompt asks for JSON only, and the
//!   `result` text is parsed
//! - stream-json lines: `system/init`, `user`, `thinking` (deltas), `assistant`,
//!   `tool_call` (`started`/`completed`, `tool_call.<name>ToolCall{args,result}`), `result`
//!   (`usage` in camelCase, no cost)
//! - logged out: nothing on stdout, `Error: Authentication required...` on stderr, exit 1

use std::collections::HashSet;
use std::ffi::OsString;

use swarm_core::{ProviderKind, SessionId};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, RunStatus, Usage};
use crate::provider::{EventParser, Invocation, LoginStatus, Provider, RunRequest};

/// Longest tool-use summary or error text passed on to the event log.
const MAX_SUMMARY: usize = 300;

/// Appended to the prompt when a JSON schema is requested (Cursor has no schema flag).
pub const SCHEMA_INSTRUCTION: &str = "\n\nAnswer with only one JSON value that matches this JSON \
schema. No other text, no code fence.\nSchema: ";

/// The Cursor Agent adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorProvider {
    /// Model name (`--model`); `None` uses the account default ("Auto").
    pub model: Option<String>,
}

impl Provider for CursorProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    fn executable(&self) -> &str {
        "cursor-agent"
    }

    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)> {
        let home = profile.dir.clone().into_os_string();
        vec![
            ("USERPROFILE".into(), home.clone()),
            ("HOME".into(), home),
            (
                "APPDATA".into(),
                profile.dir.join("AppData").join("Roaming").into_os_string(),
            ),
        ]
    }

    fn login_command(&self) -> Vec<OsString> {
        vec!["login".into()]
    }

    fn login_check_command(&self) -> Vec<OsString> {
        vec!["status".into(), "--format".into(), "json".into()]
    }

    fn is_logged_in(&self, _outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus {
        // Pretty-printed JSON over several lines.
        let stdout: String = lines
            .iter()
            .filter(|l| l.stream == Stream::Stdout)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let authenticated = serde_json::from_str::<serde_json::Value>(&stdout)
            .ok()
            .and_then(|v| {
                v.get("isAuthenticated")
                    .and_then(serde_json::Value::as_bool)
            });
        match authenticated {
            Some(true) => LoginStatus::LoggedIn,
            Some(false) => LoginStatus::LoggedOut,
            None => LoginStatus::Unknown {
                reason: "`cursor-agent status --format json` did not report isAuthenticated".into(),
            },
        }
    }

    fn run(&self, request: &RunRequest) -> Invocation {
        let mut args: Vec<OsString> = [
            "-p",
            "--force",
            "--trust",
            "--output-format",
            "stream-json",
            "--workspace",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        args.push(request.worktree.clone().into_os_string());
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
            args.push("--resume".into());
            args.push(session.as_str().into());
        }
        let mut prompt = request.prompt.clone();
        if let Some(schema) = &request.output_schema {
            prompt.push_str(SCHEMA_INSTRUCTION);
            prompt.push_str(&crate::provider::cli_schema(schema).to_string());
        }
        Invocation::new(args, StdinSource::Bytes(prompt.into_bytes()))
    }

    fn parser(&self, request: &RunRequest) -> Box<dyn EventParser> {
        Box::new(CursorParser::new(request.output_schema.is_some()))
    }
}

/// Parses `cursor-agent -p --output-format stream-json` lines.
#[derive(Debug, Default)]
pub struct CursorParser {
    expect_structured: bool,
    /// Tool calls already reported (each appears as started and again as completed).
    seen_calls: HashSet<String>,
}

impl CursorParser {
    /// A parser; `expect_structured` makes a result that is not JSON a failure.
    pub fn new(expect_structured: bool) -> Self {
        Self {
            expect_structured,
            seen_calls: HashSet::new(),
        }
    }
}

impl EventParser for CursorParser {
    fn line(&mut self, line: &OutputLine) -> Vec<AgentEvent> {
        if line.stream == Stream::Stderr {
            let mut events = vec![AgentEvent::Stderr {
                text: line.text.clone(),
            }];
            // Fatal CLI errors (not logged in, headless disabled by an admin, ...) come only on
            // stderr, as "Error: ...".
            if let Some(message) = line.text.trim_start().strip_prefix("Error:") {
                events.push(AgentEvent::Error {
                    message: truncate(message.trim(), MAX_SUMMARY),
                });
                if is_limit(message) {
                    events.push(AgentEvent::RateLimited { reset_at: None });
                }
            }
            return events;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return vec![AgentEvent::Unparsed {
                text: line.text.clone(),
            }];
        };
        match (str_at(&v, "type"), str_at(&v, "subtype")) {
            (Some("system"), Some("init")) => str_at(&v, "session_id")
                .and_then(|s| SessionId::new(s).ok())
                .map(|session_id| vec![AgentEvent::SessionStarted { session_id }])
                .unwrap_or_default(),
            (Some("assistant"), _) => assistant_text(&v),
            (Some("tool_call"), subtype) => self.tool_call(&v, subtype == Some("completed")),
            (Some("result"), _) => vec![self.result(&v)],
            // user echo, thinking deltas, unknown future types: nothing to report.
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, _outcome: &ProcessOutcome) -> Vec<AgentEvent> {
        Vec::new()
    }
}

impl CursorParser {
    fn tool_call(&mut self, v: &serde_json::Value, completed: bool) -> Vec<AgentEvent> {
        let Some((key, call)) = v
            .get("tool_call")
            .and_then(serde_json::Value::as_object)
            .and_then(|o| o.iter().find(|(k, _)| k.ends_with("ToolCall")))
        else {
            return Vec::new();
        };
        let name = key.strip_suffix("ToolCall").unwrap_or(key).to_owned();
        let mut events = Vec::new();
        let id = str_at(v, "call_id").unwrap_or_default().to_owned();
        if id.is_empty() || self.seen_calls.insert(id) {
            let summary = call.get("args").map(args_summary).unwrap_or_default();
            events.push(AgentEvent::ToolUse {
                name: name.clone(),
                summary: truncate(&summary, MAX_SUMMARY),
            });
        }
        if completed {
            // `result` holds one key: `success`, or something else (error, rejected, ...).
            let outcome = call
                .get("result")
                .and_then(serde_json::Value::as_object)
                .and_then(|r| r.keys().next());
            if let Some(outcome) = outcome.filter(|k| k.as_str() != "success") {
                events.push(AgentEvent::Warning {
                    message: format!("{name}: {outcome}"),
                });
            }
        }
        events
    }

    fn result(&self, v: &serde_json::Value) -> AgentEvent {
        let is_error = v
            .get("is_error")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let text = str_at(v, "result").map(str::to_owned);
        let mut structured = None;
        let status = if is_error {
            let reason = text.as_deref().filter(|t| !t.is_empty()).map_or_else(
                || str_at(v, "subtype").unwrap_or("error").to_owned(),
                |t| truncate(t, MAX_SUMMARY),
            );
            if is_limit(&reason) {
                RunStatus::RateLimited { reset_at: None }
            } else {
                RunStatus::Failed { reason }
            }
        } else if self.expect_structured {
            structured = text.as_deref().and_then(parse_json_answer);
            if structured.is_some() {
                RunStatus::Success
            } else {
                RunStatus::Failed {
                    reason: "a JSON schema was requested but the result is not JSON".into(),
                }
            }
        } else {
            RunStatus::Success
        };
        AgentEvent::Finished {
            status,
            session_id: str_at(v, "session_id").and_then(|s| SessionId::new(s).ok()),
            usage: usage_of(v),
            final_text: text,
            structured,
        }
    }
}

fn assistant_text(v: &serde_json::Value) -> Vec<AgentEvent> {
    let Some(content) = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    content
        .iter()
        .filter(|item| str_at(item, "type") == Some("text"))
        .filter_map(|item| str_at(item, "text"))
        .map(|t| AgentEvent::Text { text: t.to_owned() })
        .collect()
}

/// The path, pattern or command a tool call acted on.
fn args_summary(args: &serde_json::Value) -> String {
    ["path", "command", "globPattern", "pattern", "url", "query"]
        .iter()
        .find_map(|k| str_at(args, k))
        .unwrap_or_default()
        .to_owned()
}

/// The answer as JSON: the whole text, or the inside of one surrounding code fence.
fn parse_json_answer(text: &str) -> Option<serde_json::Value> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str(trimmed) {
        return Some(v);
    }
    let inner = trimmed.strip_prefix("```")?.strip_suffix("```")?;
    let inner = inner.strip_prefix("json").unwrap_or(inner);
    serde_json::from_str(inner.trim()).ok()
}

/// Whether an error message means a usage or rate limit.
fn is_limit(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "usage limit",
        "rate limit",
        "429",
        "too many requests",
        "quota",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn usage_of(v: &serde_json::Value) -> Option<Usage> {
    let u = v.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(serde_json::Value::as_u64);
    let usage = Usage {
        input_tokens: n("inputTokens"),
        output_tokens: n("outputTokens"),
        cache_read_tokens: n("cacheReadTokens"),
        // Cursor reports no cost.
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
