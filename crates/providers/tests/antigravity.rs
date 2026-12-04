//! M1.10: Antigravity (`agy`) adapter against recorded (scrubbed) output.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::SessionId;
use swarm_platform::process::{EndReason, OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_providers::antigravity::{AntigravityParser, SCHEMA_PLACEHOLDER, stdin_message};
use swarm_providers::{
    AgentEvent, AntigravityProvider, EventParser, LoginIsolation, LoginStatus, Provider, RunFile,
    RunRequest, RunStatus, Usage,
};

fn read(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/antigravity")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn fixture(name: &str) -> Vec<OutputLine> {
    read(name)
        .lines()
        .map(|l| line(Stream::Stdout, l))
        .collect()
}

fn line(stream: Stream, text: &str) -> OutputLine {
    OutputLine {
        stream,
        text: text.into(),
        truncated: false,
    }
}

fn parse(parser: &mut AntigravityParser, lines: &[OutputLine]) -> Vec<AgentEvent> {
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

fn status(events: &[AgentEvent]) -> &RunStatus {
    let AgentEvent::Finished { status, .. } = finished(events) else {
        unreachable!()
    };
    status
}

fn request() -> RunRequest {
    RunRequest {
        tier: swarm_core::EffortTier::Standard,
        prompt: "say \"hi\"\nthen stop".into(),
        worktree: PathBuf::from(r"C:\work tree"),
        read_only: false,
        resume: None,
        output_schema: None,
        timeout: Duration::from_secs(600),
    }
}

fn args(inv: &swarm_providers::Invocation) -> Vec<String> {
    inv.args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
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

#[test]
fn reply_only_run() {
    let events = parse(&mut AntigravityParser::new(false), &fixture("reply.jsonl"));
    assert_eq!(
        events[0],
        AgentEvent::SessionStarted {
            session_id: session(1)
        }
    );
    // Deltas are joined into one text per response step.
    assert_eq!(events[1], AgentEvent::Text { text: "OK".into() });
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
            input_tokens: Some(10225),
            output_tokens: Some(29),
            cache_read_tokens: Some(0),
            cost_usd_micros: None,
        })
    );
}

#[test]
fn edit_run_reports_each_tool_once() {
    let events = parse(&mut AntigravityParser::new(false), &fixture("edit.jsonl"));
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
            ("read_file", r"C:\work\notes.txt"),
            ("edit_file", r"C:\work\notes.txt")
        ]
    );
    assert!(events.contains(&AgentEvent::Text {
        text: "DONE".into()
    }));
    assert_eq!(*status(&events), RunStatus::Success);
}

#[test]
fn structured_output_is_returned() {
    let events = parse(&mut AntigravityParser::new(true), &fixture("schema.jsonl"));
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
fn resume_keeps_the_conversation_id() {
    let events = parse(&mut AntigravityParser::new(false), &fixture("resume.jsonl"));
    let AgentEvent::Finished {
        session_id,
        final_text,
        ..
    } = finished(&events)
    else {
        unreachable!()
    };
    assert_eq!(*session_id, Some(session(1)));
    assert_eq!(final_text.as_deref(), Some("OK"));
}

#[test]
fn denied_tool_with_success_status_is_a_failure() {
    // Recorded: agy said SUCCESS and exited 0, but a denied command left it with no answer.
    let mut lines = fixture("schema_denied.jsonl");
    lines.extend(
        read("schema_denied.stderr")
            .lines()
            .map(|l| line(Stream::Stderr, l)),
    );
    for expect_structured in [true, false] {
        let events = parse(&mut AntigravityParser::new(expect_structured), &lines);
        assert!(
            events.contains(&AgentEvent::Error {
                message: "permission denied: Bash".into()
            }),
            "{events:#?}"
        );
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::Warning { message } if message.starts_with("run_command: permission check failed"))
        ));
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::Warning { message } if message.starts_with("no output produced"))
        ));
        assert!(
            matches!(status(&events), RunStatus::Failed { reason } if reason.contains("headless mode denied: Bash")),
            "{events:#?}"
        );
    }
}

#[test]
fn error_status_is_a_failure() {
    // Recorded with a UTF-8 BOM in front of the stdin message.
    let events = parse(
        &mut AntigravityParser::new(false),
        &fixture("error_result.jsonl"),
    );
    assert!(
        matches!(status(&events), RunStatus::Failed { reason } if reason.contains("failed to decode stream input"))
    );
    let limited = parse(
        &mut AntigravityParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"event":"result","result":{"status":"ERROR","error":"RESOURCE_EXHAUSTED: quota exceeded"}}"#,
        )],
    );
    assert_eq!(*status(&limited), RunStatus::RateLimited { reset_at: None });
}

#[test]
fn stderr_lines_are_classified() {
    let mut p = AntigravityParser::new(false);
    let events = p.line(&line(Stream::Stderr, "error: something broke"));
    assert_eq!(
        events[1],
        AgentEvent::Error {
            message: "something broke".into()
        }
    );
    assert_eq!(p.line(&line(Stream::Stderr, "plain")).len(), 1);
}

#[test]
fn hostile_and_odd_lines_never_panic() {
    let mut p = AntigravityParser::new(true);
    for text in [
        "",
        "not json",
        "{",
        "null",
        "[]",
        r#"{"event":5}"#,
        r#"{"event":"step_update"}"#,
        r#"{"event":"step_update","step_update":{"step_index":-1}}"#,
        r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"tool","state":"ERROR","tool_info":"x"}}"#,
        r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"agent_response","state":"ACTIVE","text_delta":7}}"#,
        r#"{"event":"result"}"#,
        r#"{"event":"result","result":{"denied_actions":"x","usage":{"input_tokens":-1}}}"#,
        r#"{"event":"result","result":{"status":"SUCCESS","denied_actions":[{}]}}"#,
    ] {
        let _ = p.line(&line(Stream::Stdout, text));
    }
    let events = parse(
        &mut AntigravityParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"event":"init","conversation_id":"--evil"}"#,
        )],
    );
    assert!(events.is_empty());
}

#[test]
fn prompt_goes_on_stdin_as_one_json_message() {
    let inv = AntigravityProvider::default().run(&request());
    assert_eq!(
        args(&inv),
        [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--mode",
            "accept-edits",
            "--print-timeout",
            "600s",
            "--effort",
            "medium",
        ]
    );
    assert!(!args(&inv).iter().any(|a| a == "-p" || a == "--print"));
    let StdinSource::Bytes(bytes) = &inv.stdin else {
        unreachable!()
    };
    // No BOM, exactly one line, the prompt intact (quotes and newline escaped).
    assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert_eq!(text.lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(v["event"], "user");
    assert_eq!(v["message"]["content"], "say \"hi\"\nthen stop");
    assert_eq!(text, stdin_message("say \"hi\"\nthen stop"));
}

#[test]
fn resume_model_and_schema_arguments() {
    let provider = AntigravityProvider {
        model: Some("gemini-4-neon-high".into()),
    };
    let mut req = request();
    req.resume = Some(session(5));
    req.output_schema = Some(serde_json::json!({"type": "object"}));
    let inv = provider.run(&req);
    assert_eq!(
        &args(&inv)[8..],
        [
            "--model",
            "gemini-4-neon-high",
            "--effort",
            "medium",
            "--conversation",
            "00000000-0000-4000-8000-000000000005",
            "--json-schema",
            SCHEMA_PLACEHOLDER,
        ]
    );
    assert_eq!(
        inv.files,
        [RunFile {
            placeholder: SCHEMA_PLACEHOLDER.into(),
            extension: "json".into(),
            contents: r#"{"type":"object"}"#.into(),
        }]
    );
}

#[test]
fn login_check_uses_usage() {
    let p = AntigravityProvider::default();
    // Recorded shape of `agy usage --json` (quota details trimmed).
    let yes = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t100%\n","num_turns":0}"#;
    assert_eq!(
        p.is_logged_in(&outcome(0), &[line(Stream::Stdout, yes)]),
        LoginStatus::LoggedIn
    );
    // Not observed live (the login is machine-wide, so we could not log out a profile).
    let no = r#"{"status":"ERROR","error":"Print mode: not authenticated"}"#;
    assert_eq!(
        p.is_logged_in(&outcome(1), &[line(Stream::Stdout, no)]),
        LoginStatus::LoggedOut
    );
    assert!(matches!(
        p.is_logged_in(&outcome(1), &[line(Stream::Stderr, "boom")]),
        LoginStatus::Unknown { .. }
    ));
    assert_eq!(p.login_check_command(), ["usage", "--json"]);
    assert!(p.login_command().is_empty());
    assert_eq!(p.executable(), "agy");
}

#[test]
fn login_is_machine_wide() {
    assert_eq!(
        AntigravityProvider::default().login_isolation(),
        LoginIsolation::MachineWide
    );
}

fn usage_status(status: &str, groups: serde_json::Value) -> OutputLine {
    let response = serde_json::json!({
        "status": status,
        "response": "Gemini Models\tWeekly Limit Remaining\n",
        "command": {"data": {"groups": groups}}
    });
    line(Stream::Stdout, &response.to_string())
}

#[test]
fn headroom_uses_the_tightest_bucket_across_all_groups() {
    let output = usage_status(
        "SUCCESS",
        serde_json::json!([
            {"name": "Gemini Pro Models", "buckets": [
                {"id": "pro-weekly", "window": "weekly", "remaining_fraction": 0.95},
                {"id": "pro-5h", "window": "5h", "remaining_fraction": 0.72}
            ]},
            {"name": "Gemini Flash Models", "buckets": [
                {"id": "flash-weekly", "window": "weekly", "remaining_fraction": 1.0},
                {"id": "flash-5h", "window": "5h", "remaining_fraction": 0.4169}
            ]}
        ]),
    );
    let lines = [line(Stream::Stdout, "agy startup notice"), output];
    assert_eq!(AntigravityProvider::default().headroom(&lines), Some(416));
    let snap = AntigravityProvider::default()
        .quota_snapshot(&lines)
        .expect("snapshot");
    assert_eq!(snap.headroom_permille, 416);
    assert_eq!(snap.buckets.len(), 4);
    assert_eq!(snap.buckets[3].remaining_percent, 41);
}

#[test]
fn quota_snapshot_parses_reset_times() {
    use swarm_core::Timestamp;

    let output = usage_status(
        "SUCCESS",
        serde_json::json!([{
            "buckets": [{
                "id": "pro-weekly",
                "window": "weekly",
                "remaining_fraction": 0.94,
                "reset_time": "2026-12-05T12:30:00Z"
            }]
        }]),
    );
    let snap = AntigravityProvider::default()
        .quota_snapshot(&[output])
        .expect("snapshot");
    assert_eq!(snap.buckets[0].remaining_percent, 94);
    assert_eq!(snap.buckets[0].reset_at, Some(Timestamp(1_796_473_800_000)));
}

#[test]
fn headroom_clamps_out_of_range_fractions() {
    let provider = AntigravityProvider::default();
    for (fraction, expected) in [(1.1, 1000), (-0.1, 0)] {
        let output = usage_status(
            "SUCCESS",
            serde_json::json!([{"buckets": [{"remaining_fraction": fraction}]}]),
        );
        assert_eq!(provider.headroom(&[output]), Some(expected));
    }
}

#[test]
fn headroom_is_unknown_for_missing_or_invalid_quota() {
    let provider = AntigravityProvider::default();
    for groups in [
        serde_json::json!([{"buckets": [
            {"window": "weekly", "remaining_fraction": 0.75},
            {"window": "5h"}
        ]}]),
        serde_json::json!([{"buckets": [{"remaining_fraction": "0.5"}]}]),
        serde_json::json!([]),
        serde_json::json!([{"buckets": []}]),
    ] {
        assert_eq!(provider.headroom(&[usage_status("SUCCESS", groups)]), None);
    }
    let failed = usage_status(
        "ERROR",
        serde_json::json!([{"buckets": [{"remaining_fraction": 0.5}]}]),
    );
    assert_eq!(provider.headroom(&[failed]), None);
    assert_eq!(provider.headroom(&[line(Stream::Stdout, "garbage")]), None);
}
