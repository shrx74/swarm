//! Codex CLI (`codex`).
//!
//! Verified against codex-cli 0.174.0 on 2026-12-04 (see `docs/providers.md` and the recorded
//! fixtures in `tests/fixtures/codex/`):
//!
//! - profile: `CODEX_HOME=<profile>` (must not be under `%TEMP%`; Codex warns there)
//! - login: `codex login` (browser) or `codex login --device-auth`; check: `codex login status`
//!   → "Logged in using ..." (exit 0) or "Not logged in" (exit 1)
//! - run: `codex --no-daemon exec --json --sandbox workspace-write -c approval_policy=never
//!   -C <worktree> -` with the prompt on stdin
//! - resume: `codex --no-daemon exec resume --json -c sandbox_mode=workspace-write
//!   -c approval_policy=never <id> -` (resume has no `--sandbox`/`-C`; the driver runs it in the
//!   worktree)
//! - plans: `--output-schema <file>`; the answer arrives as the last `agent_message` text
//! - JSONL: `thread.started` (thread id = session), `turn.started`, `item.started`/`item.completed`
//!   (`agent_message`, `command_execution`, `file_change`, `error` = warning, ...),
//!   `turn.completed` (usage), `turn.failed` (`error.message`), top-level `error`
//!
//! `approval_policy=never` matters: a profile whose config asks a human for approval would
//! otherwise have every request rejected by non-interactive `exec`.

use std::collections::HashSet;
use std::ffi::OsString;

use swarm_core::{ProviderKind, SessionId};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, RunStatus, Usage};
use crate::provider::{EventParser, Invocation, LoginStatus, Provider, RunFile, RunRequest};

/// Longest tool-use summary or error text passed on to the event log.
const MAX_SUMMARY: usize = 300;

/// Argument the driver replaces with the path of the written JSON schema.
pub const SCHEMA_PLACEHOLDER: &str = "{swarm:output-schema}";

/// Rewrite a JSON schema into the subset Codex's `--output-schema` (strict structured output)
/// accepts: every object lists all its properties as required and forbids extra ones, `oneOf`
/// becomes `anyOf`, `default` / `$schema` are dropped, and a `$ref` loses its sibling keywords
/// (strict mode rejects `$ref` next to `description`; seen live with codex-cli 0.174.0,
/// 2026-12-04). A property that was optional keeps
/// its type, so the model sends an empty list or `null` where it used to leave it out; Swarm's
/// plan parser accepts both.
pub fn strict_schema(schema: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match schema {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").filter(|r| r.is_string()) {
                let mut out = serde_json::Map::with_capacity(1);
                out.insert("$ref".to_owned(), reference.clone());
                return Value::Object(out);
            }
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                match key.as_str() {
                    "default" | "$schema" => {}
                    "oneOf" => {
                        out.insert("anyOf".to_owned(), strict_schema(value));
                    }
                    _ => {
                        out.insert(key.clone(), strict_schema(value));
                    }
                }
            }
            let keys: Option<Vec<Value>> = out
                .get("properties")
                .and_then(Value::as_object)
                .map(|props| props.keys().cloned().map(Value::String).collect());
            if let Some(keys) = keys {
                out.insert("required".to_owned(), Value::Array(keys));
                out.insert("additionalProperties".to_owned(), Value::Bool(false));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(strict_schema).collect()),
        other => other.clone(),
    }
}

/// The Codex CLI adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexProvider {
    /// Model name (`-m`); `None` uses the account default.
    pub model: Option<String>,
}

impl Provider for CodexProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn executable(&self) -> &str {
        "codex"
    }

    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)> {
        vec![("CODEX_HOME".into(), profile.dir.clone().into_os_string())]
    }

    fn login_command(&self) -> Vec<OsString> {
        vec!["login".into()]
    }

    fn login_check_command(&self) -> Vec<OsString> {
        vec!["login".into(), "status".into()]
    }

    fn is_logged_in(&self, outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus {
        // The text decides; the exit code only confirms. Either stream may carry it.
        let text = lines
            .iter()
            .map(|l| l.text.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains("not logged in") {
            LoginStatus::LoggedOut
        } else if text.contains("logged in") && outcome.success() {
            LoginStatus::LoggedIn
        } else {
            LoginStatus::Unknown {
                reason: format!(
                    "`codex login status` gave no login state (exit {:?})",
                    outcome.exit_code
                ),
            }
        }
    }

    fn run(&self, request: &RunRequest) -> Invocation {
        let mut args: Vec<OsString> = vec!["--no-daemon".into(), "exec".into()];
        match &request.resume {
            None => args.extend(
                [
                    "--json",
                    "--sandbox",
                    if request.read_only {
                        "read-only"
                    } else {
                        "workspace-write"
                    },
                    "-c",
                    "approval_policy=never",
                ]
                .map(OsString::from),
            ),
            Some(_) => args.extend(
                [
                    "resume",
                    "--json",
                    "-c",
                    if request.read_only {
                        "sandbox_mode=read-only"
                    } else {
                        "sandbox_mode=workspace-write"
                    },
                    "-c",
                    "approval_policy=never",
                ]
                .map(OsString::from),
            ),
        }
        if let Some(model) = self
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
        {
            args.push("-m".into());
            args.push(model.into());
        }
        args.extend(
            crate::tiers::tier_args_for(self.kind(), request.tier, self.model.as_deref())
                .into_iter()
                .map(OsString::from),
        );
        let mut files = Vec::new();
        if let Some(schema) = &request.output_schema {
            args.push("--output-schema".into());
            args.push(SCHEMA_PLACEHOLDER.into());
            files.push(RunFile {
                placeholder: SCHEMA_PLACEHOLDER.into(),
                extension: "json".into(),
                contents: strict_schema(schema).to_string(),
            });
        }
        match &request.resume {
            None => {
                args.push("-C".into());
                args.push(request.worktree.clone().into_os_string());
            }
            Some(session) => args.push(session.as_str().into()),
        }
        args.push("-".into());
        Invocation {
            args,
            stdin: StdinSource::Bytes(request.prompt.clone().into_bytes()),
            files,
        }
    }

    fn parser(&self, request: &RunRequest) -> Box<dyn EventParser> {
        Box::new(CodexParser::new(request.output_schema.is_some()))
    }
}

/// Parses `codex exec --json` lines.
#[derive(Debug, Default)]
pub struct CodexParser {
    expect_structured: bool,
    session_id: Option<SessionId>,
    last_message: Option<String>,
    /// Items already reported as tool uses (they appear as started and again as completed).
    seen_items: HashSet<String>,
    rate_limited: bool,
}

impl CodexParser {
    /// A parser; `expect_structured` makes a final message that is not JSON a failure.
    pub fn new(expect_structured: bool) -> Self {
        Self {
            expect_structured,
            ..Self::default()
        }
    }
}

impl EventParser for CodexParser {
    fn line(&mut self, line: &OutputLine) -> Vec<AgentEvent> {
        if line.stream == Stream::Stderr {
            return vec![AgentEvent::Stderr {
                text: line.text.clone(),
            }];
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return vec![AgentEvent::Unparsed {
                text: line.text.clone(),
            }];
        };
        match str_at(&v, "type") {
            Some("thread.started") => {
                let Some(id) = str_at(&v, "thread_id").and_then(|s| SessionId::new(s).ok()) else {
                    return Vec::new();
                };
                self.session_id = Some(id.clone());
                vec![AgentEvent::SessionStarted { session_id: id }]
            }
            Some("item.started") | Some("item.updated") => self.item(&v, false),
            Some("item.completed") => self.item(&v, true),
            Some("error") => self.error(str_at(&v, "message").unwrap_or("error")),
            Some("turn.completed") => vec![self.completed(&v)],
            Some("turn.failed") => {
                let message = v
                    .get("error")
                    .and_then(|e| str_at(e, "message"))
                    .unwrap_or("the turn failed");
                vec![self.failed(message)]
            }
            // turn.started, unknown future types: nothing to report.
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, _outcome: &ProcessOutcome) -> Vec<AgentEvent> {
        Vec::new()
    }
}

impl CodexParser {
    fn item(&mut self, v: &serde_json::Value, completed: bool) -> Vec<AgentEvent> {
        let Some(item) = v.get("item") else {
            return Vec::new();
        };
        match str_at(item, "type") {
            Some("agent_message") if completed => match str_at(item, "text") {
                Some(text) => {
                    self.last_message = Some(text.to_owned());
                    vec![AgentEvent::Text {
                        text: text.to_owned(),
                    }]
                }
                None => Vec::new(),
            },
            // Item errors are warnings (ignored config, transport fallback); the turn decides.
            Some("error") if completed => vec![AgentEvent::Warning {
                message: truncate(str_at(item, "message").unwrap_or("warning"), MAX_SUMMARY),
            }],
            Some(kind @ ("command_execution" | "file_change" | "mcp_tool_call" | "web_search")) => {
                let id = str_at(item, "id").unwrap_or_default();
                if !id.is_empty() && !self.seen_items.insert(id.to_owned()) {
                    return Vec::new();
                }
                vec![AgentEvent::ToolUse {
                    name: kind.to_owned(),
                    summary: truncate(&item_summary(kind, item), MAX_SUMMARY),
                }]
            }
            _ => Vec::new(),
        }
    }

    fn error(&mut self, message: &str) -> Vec<AgentEvent> {
        // "Reconnecting... n/5 (...)": the CLI retries on its own.
        if message.starts_with("Reconnecting") {
            return vec![AgentEvent::Warning {
                message: truncate(message, MAX_SUMMARY),
            }];
        }
        let mut events = vec![AgentEvent::Error {
            message: truncate(message, MAX_SUMMARY),
        }];
        if is_limit(message) && !self.rate_limited {
            self.rate_limited = true;
            events.push(AgentEvent::RateLimited { reset_at: None });
        }
        events
    }

    fn completed(&mut self, v: &serde_json::Value) -> AgentEvent {
        let mut structured = None;
        let status = if self.expect_structured {
            structured = self
                .last_message
                .as_deref()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok());
            if structured.is_some() {
                RunStatus::Success
            } else {
                RunStatus::Failed {
                    reason: "a JSON schema was requested but the final message is not JSON".into(),
                }
            }
        } else {
            RunStatus::Success
        };
        AgentEvent::Finished {
            status,
            session_id: self.session_id.clone(),
            usage: usage_of(v),
            final_text: self.last_message.clone(),
            structured,
        }
    }

    fn failed(&mut self, message: &str) -> AgentEvent {
        let status = if self.rate_limited || is_limit(message) {
            RunStatus::RateLimited { reset_at: None }
        } else if message.contains("401 Unauthorized") {
            RunStatus::Failed {
                reason: truncate(&format!("not logged in: {message}"), MAX_SUMMARY),
            }
        } else {
            RunStatus::Failed {
                reason: truncate(message, MAX_SUMMARY),
            }
        };
        AgentEvent::Finished {
            status,
            session_id: self.session_id.clone(),
            usage: None,
            final_text: self.last_message.clone(),
            structured: None,
        }
    }
}

/// Whether an error message means a usage or rate limit.
fn is_limit(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["usage limit", "rate limit", "429", "too many requests"]
        .iter()
        .any(|k| lower.contains(k))
}

fn item_summary(kind: &str, item: &serde_json::Value) -> String {
    match kind {
        "command_execution" => str_at(item, "command").unwrap_or_default().to_owned(),
        "file_change" => item
            .get("changes")
            .and_then(serde_json::Value::as_array)
            .map(|changes| {
                changes
                    .iter()
                    .filter_map(|c| str_at(c, "path"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        "mcp_tool_call" => str_at(item, "tool").unwrap_or_default().to_owned(),
        "web_search" => str_at(item, "query").unwrap_or_default().to_owned(),
        _ => String::new(),
    }
}

fn usage_of(v: &serde_json::Value) -> Option<Usage> {
    let u = v.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(serde_json::Value::as_u64);
    let usage = Usage {
        input_tokens: n("input_tokens"),
        output_tokens: n("output_tokens"),
        cache_read_tokens: n("cached_input_tokens"),
        // Codex reports no cost.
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
