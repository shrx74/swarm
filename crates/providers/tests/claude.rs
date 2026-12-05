//! M1.7: Claude Code adapter against recorded (scrubbed) output.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::{SessionId, Timestamp};
use swarm_platform::process::{EndReason, OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_providers::claude::ClaudeParser;
use swarm_providers::{
    AgentEvent, ClaudeProvider, EventParser, LoginStatus, Provider, RunRequest, RunStatus, Usage,
};

fn fixture(name: &str) -> Vec<OutputLine> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| OutputLine {
            stream: Stream::Stdout,
            text: l.to_owned(),
            truncated: false,
        })
        .collect()
}

fn parse(parser: &mut ClaudeParser, lines: &[OutputLine]) -> Vec<AgentEvent> {
    lines.iter().flat_map(|l| parser.line(l)).collect()
}

fn session(n: u32) -> SessionId {
    SessionId::new(format!("00000000-0000-4000-8000-{n:012}")).unwrap()
}

fn finished(events: &[AgentEvent]) -> &AgentEvent {
    let all: Vec<_> = events.iter().filter(|e| e.is_finished()).collect();
    assert_eq!(all.len(), 1, "{events:#?}");
    all[0]
}

fn request() -> RunRequest {
    RunRequest {
        tier: swarm_core::EffortTier::Standard,
        prompt: "do it".into(),
        worktree: PathBuf::from("."),
        read_only: false,
        resume: None,
        output_schema: None,
        timeout: Duration::from_secs(60),
    }
}

fn outcome(code: i32) -> ProcessOutcome {
    ProcessOutcome {
        pid: Some(1),
        end: EndReason::Exited,
        exit_code: Some(code),
        output_capped: false,
        lines_dropped: 0,
        elapsed: Duration::from_secs(1),
    }
}

fn stdout(text: &str) -> Vec<OutputLine> {
    vec![OutputLine {
        stream: Stream::Stdout,
        text: text.into(),
        truncated: false,
    }]
}

#[test]
fn reply_only_run() {
    let events = parse(&mut ClaudeParser::new(false), &fixture("reply.jsonl"));
    assert_eq!(
        events[0],
        AgentEvent::SessionStarted {
            session_id: session(1)
        }
    );
    assert!(events.contains(&AgentEvent::Text { text: "OK".into() }));
    let AgentEvent::Finished {
        status,
        session_id,
        usage,
        final_text,
        structured,
    } = finished(&events)
    else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::Success);
    assert_eq!(*session_id, Some(session(1)));
    assert_eq!(final_text.as_deref(), Some("OK"));
    assert_eq!(*structured, None);
    assert_eq!(
        *usage,
        Some(Usage {
            input_tokens: Some(2),
            output_tokens: Some(4),
            cache_read_tokens: Some(30169),
            cost_usd_micros: Some(3632),
        })
    );
    // An "allowed" rate_limit_event is not a limit.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::RateLimited { .. }))
    );
}

#[test]
fn edit_run_reports_tool_uses_in_order() {
    let events = parse(&mut ClaudeParser::new(false), &fixture("edit.jsonl"));
    let tools: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolUse { name, summary } => Some((name.as_str(), summary.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("Read", r"C:\work\notes.txt"),
            ("Edit", r"C:\work\notes.txt")
        ]
    );
    assert!(events.contains(&AgentEvent::Text {
        text: "DONE".into()
    }));
    // The result line is not the last line in this capture (a task_summary follows); still
    // exactly one Finished.
    let AgentEvent::Finished { status, .. } = finished(&events) else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::Success);
}

#[test]
fn structured_output_is_returned() {
    let events = parse(
        &mut ClaudeParser::new(true),
        &fixture("schema_result.jsonl"),
    );
    let AgentEvent::Finished {
        status, structured, ..
    } = finished(&events)
    else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::Success);
    assert_eq!(*structured, Some(serde_json::json!({"kind": "simple"})));
}

#[test]
fn missing_structured_output_is_a_failure_when_requested() {
    let events = parse(&mut ClaudeParser::new(true), &fixture("reply.jsonl"));
    let AgentEvent::Finished { status, .. } = finished(&events) else {
        unreachable!()
    };
    assert!(matches!(status, RunStatus::Failed { reason } if reason.contains("structured_output")));
}

#[test]
fn rejected_rate_limit_is_reported_with_reset_time() {
    let events = parse(
        &mut ClaudeParser::new(false),
        &fixture("synthetic_rate_limited.jsonl"),
    );
    let reset = Some(Timestamp(1_796_374_200_000));
    assert!(events.contains(&AgentEvent::RateLimited { reset_at: reset }));
    let AgentEvent::Finished { status, .. } = finished(&events) else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::RateLimited { reset_at: reset });
}

#[test]
fn legacy_usage_limit_text_is_a_rate_limit() {
    let mut p = ClaudeParser::new(false);
    let events = parse(
        &mut p,
        &stdout(
            r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached|1796374200"}"#,
        ),
    );
    assert_eq!(
        events,
        [AgentEvent::Finished {
            status: RunStatus::RateLimited {
                reset_at: Some(Timestamp(1_796_374_200_000))
            },
            session_id: None,
            usage: None,
            final_text: Some("Claude AI usage limit reached|1796374200".into()),
            structured: None,
        }]
    );
}

#[test]
fn api_retry_rate_limit_is_an_event() {
    let mut p = ClaudeParser::new(false);
    assert_eq!(
        parse(
            &mut p,
            &stdout(r#"{"type":"system","subtype":"api_retry","error":"rate_limit","attempt":1}"#)
        ),
        [AgentEvent::RateLimited { reset_at: None }]
    );
    assert!(
        parse(
            &mut p,
            &stdout(r#"{"type":"system","subtype":"api_retry","error":"overloaded"}"#)
        )
        .is_empty()
    );
}

#[test]
fn errors_and_permission_denials() {
    let mut p = ClaudeParser::new(false);
    let events = parse(
        &mut p,
        &stdout(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"","permission_denials":[{"tool_name":"Bash","tool_input":{}}]}"#,
        ),
    );
    assert_eq!(
        events[0],
        AgentEvent::Error {
            message: "permission denied: Bash".into()
        }
    );
    let AgentEvent::Finished { status, .. } = finished(&events) else {
        unreachable!()
    };
    assert_eq!(
        *status,
        RunStatus::Failed {
            reason: "error_max_turns".into()
        }
    );
}

#[test]
fn hostile_and_odd_lines_never_panic() {
    let mut p = ClaudeParser::new(true);
    for text in [
        "",
        "not json",
        "{",
        "null",
        "[]",
        "42",
        r#"{"type":5}"#,
        r#"{"type":"assistant"}"#,
        r#"{"type":"assistant","message":{"content":"nope"}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use"},{"type":"text","text":7}]}}"#,
        r#"{"type":"system","subtype":"init","session_id":"--evil flag"}"#,
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":-5}}"#,
        r#"{"type":"result","total_cost_usd":-1,"usage":{"input_tokens":"x"}}"#,
        r#"{"type":"result","total_cost_usd":1e308}"#,
    ] {
        let _ = p.line(&OutputLine {
            stream: Stream::Stdout,
            text: text.into(),
            truncated: false,
        });
    }
    // A session id that looks like a flag is dropped, never passed on.
    let events = parse(
        &mut ClaudeParser::new(false),
        &stdout(r#"{"type":"system","subtype":"init","session_id":"--evil"}"#),
    );
    assert!(events.is_empty());
}

#[test]
fn stderr_and_non_json_are_kept() {
    let mut p = ClaudeParser::new(false);
    let err = p.line(&OutputLine {
        stream: Stream::Stderr,
        text: "warn".into(),
        truncated: false,
    });
    assert_eq!(
        err,
        [AgentEvent::Stderr {
            text: "warn".into()
        }]
    );
    assert_eq!(
        parse(&mut p, &stdout("plain text")),
        [AgentEvent::Unparsed {
            text: "plain text".into()
        }]
    );
}

#[test]
fn run_arguments_follow_the_guide() {
    let provider = ClaudeProvider::default();
    let inv = provider.run(&request());
    let args: Vec<String> = inv
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "acceptEdits",
            "--permission-prompts",
            "none",
            "--allowedTools",
            "Read Edit Write Glob Grep",
            "--effort",
            "medium",
        ]
    );
    assert!(!args.iter().any(|a| a == "--bare"));
    assert_eq!(inv.stdin, StdinSource::Bytes(b"do it".to_vec()));
}

#[test]
fn read_only_questions_use_a_fixed_read_tool_allowlist() {
    let provider = ClaudeProvider {
        allowed_tools: vec!["Bash".into(), "Edit".into()],
        model: None,
    };
    let mut req = request();
    req.read_only = true;
    req.tier = swarm_core::EffortTier::Light;
    req.resume = Some(session(7));
    assert_eq!(
        provider.run(&req).args,
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
            "--allowedTools",
            "Read Glob Grep",
            "--model",
            "sonnet",
            "--effort",
            "low",
            "--resume",
            session(7).as_str(),
        ]
    );
}

#[test]
fn resume_and_schema_and_model_arguments() {
    let provider = ClaudeProvider {
        model: Some("haiku".into()),
        ..ClaudeProvider::default()
    };
    let mut req = request();
    req.resume = Some(session(7));
    req.tier = swarm_core::EffortTier::Heavy;
    req.output_schema = Some(serde_json::json!({"type": "object"}));
    let args: Vec<String> = provider
        .run(&req)
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let tail = &args[args.len() - 8..];
    assert_eq!(
        tail,
        [
            "--model",
            "haiku",
            "--effort",
            "high",
            "--resume",
            "00000000-0000-4000-8000-000000000007",
            "--json-schema",
            r#"{"type":"object"}"#
        ]
    );
}

/// Regression: Claude Code 2.1.336 rejects the `$schema` draft-2020-12 keyword schemars emits
/// ("not a valid JSON Schema"), so every plan failed with exit 1 and no result.
#[test]
fn plan_schema_is_sent_without_the_dollar_schema_keyword() {
    let provider = ClaudeProvider::default();
    let mut req = request();
    let schema = swarm_core::plan_json_schema();
    assert!(
        schema.get("$schema").is_some(),
        "schemars still emits $schema"
    );
    req.output_schema = Some(schema);
    let args: Vec<String> = provider
        .run(&req)
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let at = args.iter().position(|a| a == "--json-schema").unwrap();
    let sent: serde_json::Value = serde_json::from_str(&args[at + 1]).unwrap();
    assert!(sent.get("$schema").is_none(), "{sent}");
    assert!(sent.get("properties").is_some(), "{sent}");
}

#[test]
fn login_status_reads_logged_in_field() {
    let p = ClaudeProvider::default();
    // Shapes recorded from `claude auth status --json` (values replaced).
    let yes = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","email":"someone@example.com"}"#;
    let no = r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty","loginExpiresAt":null}"#;
    assert_eq!(
        p.is_logged_in(&outcome(0), &stdout(yes)),
        LoginStatus::LoggedIn
    );
    // Logged out exits 1; the field decides, not the exit code.
    assert_eq!(
        p.is_logged_in(&outcome(1), &stdout(no)),
        LoginStatus::LoggedOut
    );
    assert!(matches!(
        p.is_logged_in(&outcome(1), &stdout("error: boom")),
        LoginStatus::Unknown { .. }
    ));
}

#[test]
fn commands_and_profile_env() {
    let p = ClaudeProvider::default();
    assert_eq!(p.executable(), "claude");
    assert_eq!(p.login_command(), ["auth", "login"]);
    assert_eq!(p.login_check_command(), ["auth", "status", "--json"]);
}
