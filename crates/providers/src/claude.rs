//! Claude Code (`claude`).
//!
//! Verified against Claude Code 2.1.336 on 2026-12-04 (see `docs/providers.md` and the recorded
//! fixtures in `tests/fixtures/claude/`):
//!
//! - profile: `CLAUDE_CONFIG_DIR=<profile>`
//! - login: `claude auth login`; check: `claude auth status --json` → `{"loggedIn": bool, ...}`
//!   (exit 0 when logged in, 1 when not; we read the field, not the exit code)
//! - run: `claude -p --output-format stream-json --verbose --permission-mode acceptEdits
//!   --permission-prompts none --allowedTools <list>` with the prompt on stdin; `--resume <id>`;
//!   `--json-schema <schema>` → `structured_output` on the result line
//! - never `--bare` (it ignores the subscription login)

use std::ffi::OsString;

use swarm_core::{ProviderKind, SessionId, Timestamp};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, RunStatus, Usage};
use crate::provider::{EventParser, Invocation, LoginStatus, Provider, RunRequest};

/// Longest tool-use summary or error text passed on to the event log.
const MAX_SUMMARY: usize = 300;

/// The Claude Code adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProvider {
    /// Tools the agent may use without asking (`--allowedTools`).
    pub allowed_tools: Vec<String>,
    /// Model alias or name (`--model`); `None` uses the account default.
    pub model: Option<String>,
}

impl Default for ClaudeProvider {
    fn default() -> Self {
        Self {
            allowed_tools: ["Read", "Edit", "Write", "Glob", "Grep"]
                .map(String::from)
                .to_vec(),
            model: None,
        }
    }
}

impl Provider for ClaudeProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn executable(&self) -> &str {
        "claude"
    }

    fn profile_env(&self, profile: &Profile) -> Vec<(OsString, OsString)> {
        vec![(
            "CLAUDE_CONFIG_DIR".into(),
            profile.dir.clone().into_os_string(),
        )]
    }

    fn login_command(&self) -> Vec<OsString> {
        vec!["auth".into(), "login".into()]
    }

    fn login_check_command(&self) -> Vec<OsString> {
        vec!["auth".into(), "status".into(), "--json".into()]
    }

    fn is_logged_in(&self, _outcome: &ProcessOutcome, lines: &[OutputLine]) -> LoginStatus {
        let stdout: String = lines
            .iter()
            .filter(|l| l.stream == Stream::Stdout)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let logged_in = serde_json::from_str::<serde_json::Value>(&stdout)
            .ok()
            .and_then(|v| v.get("loggedIn").and_then(serde_json::Value::as_bool));
        match logged_in {
            Some(true) => LoginStatus::LoggedIn,
            Some(false) => LoginStatus::LoggedOut,
            None => LoginStatus::Unknown {
                reason: "`claude auth status --json` did not report loggedIn".into(),
            },
        }
    }

    fn run(&self, request: &RunRequest) -> Invocation {
        let mut args: Vec<OsString> = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            if request.read_only {
                "dontAsk"
            } else {
                "acceptEdits"
            },
            "--permission-prompts",
            "none",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        if request.read_only {
            args.push("--allowedTools".into());
            args.push("Read Glob Grep".into());
        } else if !self.allowed_tools.is_empty() {
            args.push("--allowedTools".into());
            args.push(self.allowed_tools.join(" ").into());
        }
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
        if let Some(schema) = &request.output_schema {
            args.push("--json-schema".into());
            args.push(crate::provider::cli_schema(schema).to_string().into());
        }
        Invocation::new(
            args,
            StdinSource::Bytes(request.prompt.clone().into_bytes()),
        )
    }

    fn parser(&self, request: &RunRequest) -> Box<dyn EventParser> {
        Box::new(ClaudeParser {
            expect_structured: request.output_schema.is_some(),
            rejected_until: None,
        })
    }
}

/// Parses `claude -p --output-format stream-json --verbose` lines.
#[derive(Debug, Default)]
pub struct ClaudeParser {
    expect_structured: bool,
    /// Set when a `rate_limit_event` said the request was not allowed.
    rejected_until: Option<Option<Timestamp>>,
}

impl ClaudeParser {
    /// A parser; `expect_structured` makes a result without `structured_output` a failure.
    pub fn new(expect_structured: bool) -> Self {
        Self {
            expect_structured,
            rejected_until: None,
        }
    }
}

impl EventParser for ClaudeParser {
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
        match (str_at(&v, "type"), str_at(&v, "subtype")) {
            (Some("system"), Some("init")) => str_at(&v, "session_id")
                .and_then(|s| SessionId::new(s).ok())
                .map(|session_id| vec![AgentEvent::SessionStarted { session_id }])
                .unwrap_or_default(),
            (Some("system"), Some("api_retry")) => {
                if str_at(&v, "error") == Some("rate_limit") {
                    vec![AgentEvent::RateLimited { reset_at: None }]
                } else {
                    Vec::new()
                }
            }
            (Some("assistant"), _) => assistant_events(&v),
            (Some("rate_limit_event"), _) => self.rate_limit_event(&v),
            (Some("result"), _) => self.result(&v),
            // Tool results, summaries, unknown future types: nothing to report.
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, _outcome: &ProcessOutcome) -> Vec<AgentEvent> {
        Vec::new()
    }
}

impl ClaudeParser {
    fn rate_limit_event(&mut self, v: &serde_json::Value) -> Vec<AgentEvent> {
        let info = v.get("rate_limit_info");
        let status = info
            .and_then(|i| i.get("status"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("allowed");
        if status.starts_with("allowed") {
            return Vec::new();
        }
        let reset_at = info
            .and_then(|i| i.get("resetsAt"))
            .and_then(serde_json::Value::as_u64)
            .map(epoch_seconds);
        self.rejected_until = Some(reset_at);
        vec![AgentEvent::RateLimited { reset_at }]
    }

    fn result(&mut self, v: &serde_json::Value) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        if let Some(denials) = v
            .get("permission_denials")
            .and_then(serde_json::Value::as_array)
        {
            for denial in denials {
                let tool = str_at(denial, "tool_name").unwrap_or("a tool");
                events.push(AgentEvent::Error {
                    message: format!("permission denied: {tool}"),
                });
            }
        }

        let is_error = v
            .get("is_error")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let text = str_at(v, "result").map(str::to_owned);
        let structured = v.get("structured_output").filter(|s| !s.is_null()).cloned();

        let status = if is_error {
            match self.limit_from_result(v, text.as_deref()) {
                Some(reset_at) => RunStatus::RateLimited { reset_at },
                None => RunStatus::Failed {
                    reason: failure_reason(v, text.as_deref()),
                },
            }
        } else if self.expect_structured && structured.is_none() {
            RunStatus::Failed {
                reason: "a JSON schema was requested but the result has no structured_output"
                    .into(),
            }
        } else {
            RunStatus::Success
        };

        events.push(AgentEvent::Finished {
            status,
            session_id: str_at(v, "session_id").and_then(|s| SessionId::new(s).ok()),
            usage: usage_of(v),
            final_text: text,
            structured,
        });
        events
    }

    /// Whether an error result is a usage limit, and when it resets.
    fn limit_from_result(
        &self,
        v: &serde_json::Value,
        text: Option<&str>,
    ) -> Option<Option<Timestamp>> {
        if let Some(reset) = self.rejected_until {
            return Some(reset);
        }
        if v.get("api_error_status")
            .and_then(serde_json::Value::as_u64)
            == Some(429)
        {
            return Some(None);
        }
        let text = text?;
        let lower = text.to_ascii_lowercase();
        if !(lower.contains("usage limit") || lower.contains("rate limit")) {
            return None;
        }
        // Older CLIs: "Claude AI usage limit reached|<unix seconds>".
        let reset = text
            .rsplit_once('|')
            .and_then(|(_, secs)| secs.trim().parse::<u64>().ok())
            .map(epoch_seconds);
        Some(reset)
    }
}

fn assistant_events(v: &serde_json::Value) -> Vec<AgentEvent> {
    let Some(content) = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    content
        .iter()
        .filter_map(|item| match str_at(item, "type") {
            Some("text") => str_at(item, "text").map(|t| AgentEvent::Text { text: t.to_owned() }),
            Some("tool_use") => {
                let name = str_at(item, "name").unwrap_or("tool").to_owned();
                let summary = item.get("input").map(tool_summary).unwrap_or_default();
                Some(AgentEvent::ToolUse { name, summary })
            }
            _ => None,
        })
        .collect()
}

/// One line describing a tool call: the path, command or pattern it acted on.
fn tool_summary(input: &serde_json::Value) -> String {
    let field = [
        "file_path",
        "path",
        "command",
        "pattern",
        "url",
        "description",
    ]
    .iter()
    .find_map(|k| str_at(input, k))
    .unwrap_or_default();
    truncate(field, MAX_SUMMARY)
}

fn failure_reason(v: &serde_json::Value, text: Option<&str>) -> String {
    let subtype = str_at(v, "subtype").unwrap_or("error");
    match text.filter(|t| !t.is_empty()) {
        Some(t) => truncate(&format!("{subtype}: {t}"), MAX_SUMMARY),
        None => subtype.to_owned(),
    }
}

fn usage_of(v: &serde_json::Value) -> Option<Usage> {
    let u = v.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(serde_json::Value::as_u64);
    let usage = Usage {
        input_tokens: n("input_tokens"),
        output_tokens: n("output_tokens"),
        cache_read_tokens: n("cache_read_input_tokens"),
        cost_usd_micros: v
            .get("total_cost_usd")
            .and_then(serde_json::Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
            .map(|c| (c * 1_000_000.0).round() as u64),
    };
    (!usage.is_empty()).then_some(usage)
}

fn epoch_seconds(secs: u64) -> Timestamp {
    Timestamp(secs.saturating_mul(1000))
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
