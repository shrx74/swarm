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

use swarm_core::{ProviderKind, SessionId, Timestamp};
use swarm_platform::process::{OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;

use crate::event::{AgentEvent, QuotaBucket, QuotaSnapshot, RunStatus, Usage};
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

    fn quota_snapshot(&self, status_output: &[OutputLine]) -> Option<QuotaSnapshot> {
        parse_quota_snapshot(status_output)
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
                contents: crate::provider::cli_schema(schema).to_string(),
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

/// Parse remaining percentages and reset times from `agy usage --json`.
pub fn parse_quota_snapshot(lines: &[OutputLine]) -> Option<QuotaSnapshot> {
    let response = usage_response(lines)?;
    if str_at(&response, "status")? != "SUCCESS" {
        return None;
    }
    let groups = response
        .get("command")?
        .get("data")?
        .get("groups")?
        .as_array()?;
    let mut buckets = Vec::new();
    let mut minimum = f64::INFINITY;
    for group in groups {
        let group_buckets = group.get("buckets")?.as_array()?;
        if group_buckets.is_empty() {
            return None;
        }
        for bucket in group_buckets {
            let fraction = bucket.get("remaining_fraction")?.as_f64()?;
            minimum = minimum.min(fraction);
            let remaining_percent = (fraction.clamp(0.0, 1.0) * 100.0).floor() as u8;
            let window = str_at(bucket, "window")
                .filter(|w| !w.is_empty())
                .unwrap_or("quota")
                .to_owned();
            let id = str_at(bucket, "id")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            buckets.push(QuotaBucket {
                id,
                window,
                remaining_percent,
                reset_at: parse_reset_time(bucket.get("reset_time")),
            });
        }
    }
    if buckets.is_empty() || !minimum.is_finite() {
        return None;
    }
    Some(QuotaSnapshot {
        headroom_permille: (minimum.clamp(0.0, 1.0) * 1000.0).floor() as u16,
        buckets,
    })
}

fn parse_reset_time(value: Option<&serde_json::Value>) -> Option<Timestamp> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return Some(unix_to_timestamp(n));
    }
    if let Some(n) = value.as_i64() {
        let n = u64::try_from(n).ok()?;
        return Some(unix_to_timestamp(n));
    }
    let s = value.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(unix_to_timestamp(n));
    }
    // RFC3339 / ISO-8601, including a trailing Z.
    parse_rfc3339_ms(s).map(Timestamp)
}

fn unix_to_timestamp(n: u64) -> Timestamp {
    // Values below ~1e12 are treated as seconds; larger as milliseconds.
    if n < 1_000_000_000_000 {
        Timestamp(n.saturating_mul(1000))
    } else {
        Timestamp(n)
    }
}

fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    // Minimal parser: YYYY-MM-DDTHH:MM:SS[.frac]Z or with numeric offset.
    let (datetime, offset_mins) = split_rfc3339(s)?;
    let mut parts = datetime.split('T');
    let date = parts.next()?;
    let time = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time = time.split('.').next().unwrap_or(time);
    let mut time_parts = time.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let secs = i64::from(days)
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(i64::from(offset_mins) * 60)?;
    let ms = u64::try_from(secs).ok()?.checked_mul(1000)?;
    Some(ms)
}

fn split_rfc3339(s: &str) -> Option<(&str, i32)> {
    if let Some(body) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((body, 0));
    }
    let bytes = s.as_bytes();
    let sign_at = bytes.iter().rposition(|&b| b == b'+' || b == b'-')?;
    if sign_at < 10 {
        return None;
    }
    let (body, offset) = s.split_at(sign_at);
    let sign = if offset.starts_with('+') { 1 } else { -1 };
    let offset = offset.get(1..)?;
    let (hours, minutes) = if let Some((h, m)) = offset.split_once(':') {
        (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)
    } else if offset.len() == 4 {
        (
            offset.get(..2)?.parse::<i32>().ok()?,
            offset.get(2..)?.parse::<i32>().ok()?,
        )
    } else {
        return None;
    };
    Some((body, sign * (hours * 60 + minutes)))
}

/// Civil date to days since Unix epoch (Howard Hinnant algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i32> {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let month = i64::from(month);
    let day = i64::from(day);
    let doy = (153 * if month > 2 { month - 3 } else { month + 9 } + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era
        .checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)?;
    i32::try_from(days).ok()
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
