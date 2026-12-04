//! M1.9: Cursor Agent adapter against recorded (scrubbed) output.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::{AgentId, ProviderKind, SessionId};
use swarm_platform::process::{EndReason, OutputLine, ProcessOutcome, StdinSource, Stream};
use swarm_platform::profiles::Profile;
use swarm_providers::cursor::{CursorParser, SCHEMA_INSTRUCTION};
use swarm_providers::{
    AgentEvent, CursorProvider, EventParser, LoginStatus, Provider, RunRequest, RunStatus, Usage,
};

fn fixture(name: &str) -> Vec<OutputLine> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cursor")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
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

fn parse(parser: &mut CursorParser, lines: &[OutputLine]) -> Vec<AgentEvent> {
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
        prompt: "do it".into(),
        worktree: PathBuf::from(r"C:\work tree"),
        read_only: false,
        resume: None,
        output_schema: None,
        timeout: Duration::from_secs(60),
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
    let events = parse(&mut CursorParser::new(false), &fixture("reply.jsonl"));
    assert_eq!(
        events[0],
        AgentEvent::SessionStarted {
            session_id: session(1)
        }
    );
    // Thinking deltas and the echoed user prompt are not reported.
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
            input_tokens: Some(9762),
            output_tokens: Some(18),
            cache_read_tokens: Some(4224),
            cost_usd_micros: None,
        })
    );
}

#[test]
fn edit_run_reports_each_tool_call_once() {
    let events = parse(&mut CursorParser::new(false), &fixture("edit.jsonl"));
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
            ("glob", "notes.txt"),
            ("grep", r"C:\work"),
            ("edit", r"C:\work\notes.txt"),
        ]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Warning { .. }))
    );
    assert!(events.contains(&AgentEvent::Text {
        text: "DONE".into()
    }));
    assert_eq!(*status(&events), RunStatus::Success);
}

#[test]
fn resume_keeps_the_session_id() {
    let events = parse(&mut CursorParser::new(false), &fixture("resume.jsonl"));
    let AgentEvent::Finished { session_id, .. } = finished(&events) else {
        unreachable!()
    };
    // Same id as the reply run it resumed.
    assert_eq!(*session_id, Some(session(1)));
}

#[test]
fn json_answer_is_parsed_when_a_schema_was_requested() {
    let events = parse(&mut CursorParser::new(true), &fixture("json_result.json"));
    let AgentEvent::Finished {
        status, structured, ..
    } = finished(&events)
    else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::Success);
    assert_eq!(*structured, Some(serde_json::json!({"kind": "simple"})));

    let fenced = parse(
        &mut CursorParser::new(true),
        &[line(
            Stream::Stdout,
            r#"{"type":"result","is_error":false,"result":"```json\n{\"kind\":\"multi\"}\n```"}"#,
        )],
    );
    let AgentEvent::Finished { structured, .. } = finished(&fenced) else {
        unreachable!()
    };
    assert_eq!(*structured, Some(serde_json::json!({"kind": "multi"})));
}

#[test]
fn non_json_answer_fails_when_a_schema_was_requested() {
    let events = parse(&mut CursorParser::new(true), &fixture("reply.jsonl"));
    assert!(matches!(status(&events), RunStatus::Failed { reason } if reason.contains("JSON")));
}

#[test]
fn stderr_errors_are_reported() {
    // Recorded shape of a logged-out run: nothing on stdout, this on stderr, exit 1.
    let mut p = CursorParser::new(false);
    let events = p.line(&line(
        Stream::Stderr,
        "Error: Authentication required. Please run 'agent login' first, or set CURSOR_API_KEY environment variable.",
    ));
    assert!(
        matches!(&events[..], [AgentEvent::Stderr { .. }, AgentEvent::Error { message }]
        if message.starts_with("Authentication required"))
    );
    let limit = p.line(&line(
        Stream::Stderr,
        "Error: You have hit your usage limit",
    ));
    assert!(limit.contains(&AgentEvent::RateLimited { reset_at: None }));
    assert_eq!(p.line(&line(Stream::Stderr, "warn")).len(), 1);
}

#[test]
fn error_results_and_failed_tools() {
    let mut p = CursorParser::new(false);
    let events = parse(
        &mut p,
        &[
            line(
                Stream::Stdout,
                r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"rm -rf x"},"result":{"rejected":{}}}}}"#,
            ),
            line(
                Stream::Stdout,
                r#"{"type":"result","subtype":"error","is_error":true,"result":"boom"}"#,
            ),
        ],
    );
    assert_eq!(
        events[..2],
        [
            AgentEvent::ToolUse {
                name: "shell".into(),
                summary: "rm -rf x".into()
            },
            AgentEvent::Warning {
                message: "shell: rejected".into()
            }
        ]
    );
    assert_eq!(
        *status(&events),
        RunStatus::Failed {
            reason: "boom".into()
        }
    );
    let limited = parse(
        &mut CursorParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"type":"result","is_error":true,"result":"Rate limit exceeded (429)"}"#,
        )],
    );
    assert_eq!(*status(&limited), RunStatus::RateLimited { reset_at: None });
}

#[test]
fn hostile_and_odd_lines_never_panic() {
    let mut p = CursorParser::new(true);
    for text in [
        "",
        "not json",
        "{",
        "null",
        "[]",
        r#"{"type":5}"#,
        r#"{"type":"assistant","message":{"content":"x"}}"#,
        r#"{"type":"tool_call"}"#,
        r#"{"type":"tool_call","tool_call":[]}"#,
        r#"{"type":"tool_call","subtype":"completed","tool_call":{"xToolCall":{"result":[]}}}"#,
        r#"{"type":"result"}"#,
        r#"{"type":"result","is_error":false,"result":"```"}"#,
        r#"{"type":"result","usage":{"inputTokens":-1}}"#,
    ] {
        let _ = p.line(&line(Stream::Stdout, text));
    }
    let events = parse(
        &mut CursorParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"type":"system","subtype":"init","session_id":"--evil"}"#,
        )],
    );
    assert!(events.is_empty());
}

#[test]
fn run_arguments_follow_the_guide() {
    let inv = CursorProvider::default().run(&request());
    assert_eq!(
        args(&inv),
        [
            "-p",
            "--force",
            "--trust",
            "--output-format",
            "stream-json",
            "--workspace",
            r"C:\work tree",
        ]
    );
    assert_eq!(inv.stdin, StdinSource::Bytes(b"do it".to_vec()));
}

#[test]
fn resume_model_and_schema() {
    let provider = CursorProvider {
        model: Some("sonnet-4".into()),
    };
    let mut req = request();
    req.resume = Some(session(3));
    req.output_schema = Some(serde_json::json!({"type": "object"}));
    let inv = provider.run(&req);
    assert_eq!(
        &args(&inv)[7..],
        [
            "--model",
            "sonnet-4",
            "--resume",
            "00000000-0000-4000-8000-000000000003"
        ]
    );
    let StdinSource::Bytes(prompt) = &inv.stdin else {
        unreachable!()
    };
    assert_eq!(
        String::from_utf8(prompt.clone()).unwrap(),
        format!("do it{SCHEMA_INSTRUCTION}{{\"type\":\"object\"}}")
    );
}

#[test]
fn login_status_reads_is_authenticated() {
    let p = CursorProvider::default();
    // Shapes recorded from `cursor-agent status --format json` (account details removed).
    let yes = "{\n  \"status\": \"authenticated\",\n  \"isAuthenticated\": true,\n  \"hasAccessToken\": true\n}";
    let no = "{\n  \"status\": \"unauthenticated\",\n  \"isAuthenticated\": false,\n  \"message\": \"Not logged in\"\n}";
    let lines =
        |s: &str| -> Vec<OutputLine> { s.lines().map(|l| line(Stream::Stdout, l)).collect() };
    assert_eq!(
        p.is_logged_in(&outcome(0), &lines(yes)),
        LoginStatus::LoggedIn
    );
    assert_eq!(
        p.is_logged_in(&outcome(0), &lines(no)),
        LoginStatus::LoggedOut
    );
    assert!(matches!(
        p.is_logged_in(&outcome(1), &lines("Error: boom")),
        LoginStatus::Unknown { .. }
    ));
}

#[test]
fn profile_env_moves_home_and_appdata() {
    let p = CursorProvider::default();
    let profile = Profile {
        agent: AgentId::new("cursor-1").unwrap(),
        provider: ProviderKind::Cursor,
        dir: PathBuf::from(r"C:\profiles\cursor-1"),
    };
    let env: Vec<(String, String)> = p
        .profile_env(&profile)
        .into_iter()
        .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
        .collect();
    let dir = PathBuf::from(r"C:\profiles\cursor-1");
    assert_eq!(
        env,
        [
            ("USERPROFILE".into(), dir.display().to_string()),
            ("HOME".into(), dir.display().to_string()),
            (
                "APPDATA".into(),
                dir.join("AppData").join("Roaming").display().to_string()
            ),
        ]
    );
    assert_eq!(p.executable(), "cursor-agent");
    assert_eq!(p.login_command(), ["login"]);
    assert_eq!(p.login_check_command(), ["status", "--format", "json"]);
}
