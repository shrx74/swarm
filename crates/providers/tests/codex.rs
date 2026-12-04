//! M1.8: Codex CLI adapter against recorded (scrubbed) output.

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
use swarm_providers::codex::{CodexParser, SCHEMA_PLACEHOLDER, strict_schema};
use swarm_providers::{
    AgentEvent, CodexProvider, EventParser, LoginStatus, Provider, RunFile, RunRequest, RunStatus,
    Usage,
};

fn fixture(name: &str) -> Vec<OutputLine> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex")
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

fn parse(parser: &mut CodexParser, lines: &[OutputLine]) -> Vec<AgentEvent> {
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

fn line(stream: Stream, text: &str) -> OutputLine {
    OutputLine {
        stream,
        text: text.into(),
        truncated: false,
    }
}

#[test]
fn reply_only_run() {
    let events = parse(&mut CodexParser::new(false), &fixture("reply.jsonl"));
    assert_eq!(
        events[0],
        AgentEvent::SessionStarted {
            session_id: session(1)
        }
    );
    // The ignored-config notices are warnings, not errors.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Warning { message } if message.contains("ignoring")))
    );
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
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
            input_tokens: Some(19204),
            output_tokens: Some(5),
            cache_read_tokens: Some(8576),
            cost_usd_micros: None,
        })
    );
}

#[test]
fn edit_run_reports_each_command_once() {
    let events = parse(&mut CodexParser::new(false), &fixture("edit.jsonl"));
    let tools: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolUse { name, summary } => Some((name.as_str(), summary.as_str())),
            _ => None,
        })
        .collect();
    // Two commands, each seen as item.started and item.completed: reported once each.
    assert_eq!(tools.len(), 2, "{tools:#?}");
    assert!(tools.iter().all(|(n, _)| *n == "command_execution"));
    assert!(tools[1].1.contains("goodbye"));
    let AgentEvent::Finished {
        status, final_text, ..
    } = finished(&events)
    else {
        unreachable!()
    };
    assert_eq!(*status, RunStatus::Success);
    assert_eq!(final_text.as_deref(), Some("DONE"));
}

#[test]
fn structured_output_is_the_final_message() {
    let events = parse(&mut CodexParser::new(true), &fixture("schema.jsonl"));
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
fn non_json_final_message_fails_when_a_schema_was_requested() {
    let events = parse(&mut CodexParser::new(true), &fixture("reply.jsonl"));
    assert!(matches!(status(&events), RunStatus::Failed { reason } if reason.contains("JSON")));
}

#[test]
fn resume_keeps_the_thread_id() {
    let events = parse(&mut CodexParser::new(false), &fixture("resume.jsonl"));
    let AgentEvent::Finished { session_id, .. } = finished(&events) else {
        unreachable!()
    };
    assert_eq!(*session_id, Some(session(1)));
}

#[test]
fn not_logged_in_run_fails_with_a_clear_reason() {
    let events = parse(
        &mut CodexParser::new(false),
        &fixture("not_logged_in.jsonl"),
    );
    // Reconnect attempts are warnings; only the final error is an error.
    let errors = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Error { .. }))
        .count();
    assert_eq!(errors, 1, "{events:#?}");
    assert!(
        matches!(status(&events), RunStatus::Failed { reason } if reason.starts_with("not logged in")),
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::RateLimited { .. }))
    );
}

#[test]
fn usage_limit_is_a_rate_limit() {
    let mut p = CodexParser::new(false);
    let events = parse(
        &mut p,
        &[
            line(
                Stream::Stdout,
                r#"{"type":"thread.started","thread_id":"t-1"}"#,
            ),
            line(
                Stream::Stdout,
                r#"{"type":"error","message":"You've hit your usage limit. Try again later."}"#,
            ),
            line(
                Stream::Stdout,
                r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit."}}"#,
            ),
        ],
    );
    assert!(events.contains(&AgentEvent::RateLimited { reset_at: None }));
    assert_eq!(*status(&events), RunStatus::RateLimited { reset_at: None });
    // A reconnect that mentions 429 is not by itself a limit.
    let reconnect = parse(
        &mut CodexParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"type":"error","message":"Reconnecting... 1/5 (429 Too Many Requests)"}"#,
        )],
    );
    assert!(matches!(reconnect[..], [AgentEvent::Warning { .. }]));
}

#[test]
fn file_changes_list_their_paths() {
    let events = parse(
        &mut CodexParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"type":"item.completed","item":{"id":"item_9","type":"file_change","changes":[{"path":"src/a.luau","kind":"update"},{"path":"src/b.luau","kind":"add"}],"status":"completed"}}"#,
        )],
    );
    assert_eq!(
        events,
        [AgentEvent::ToolUse {
            name: "file_change".into(),
            summary: "src/a.luau, src/b.luau".into()
        }]
    );
}

#[test]
fn hostile_and_odd_lines_never_panic() {
    let mut p = CodexParser::new(true);
    for text in [
        "",
        "not json",
        "{",
        "null",
        "[]",
        r#"{"type":5}"#,
        r#"{"type":"item.completed"}"#,
        r#"{"type":"item.completed","item":"x"}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":7}}"#,
        r#"{"type":"item.started","item":{"type":"file_change","changes":"x"}}"#,
        r#"{"type":"turn.failed"}"#,
        r#"{"type":"turn.failed","error":"x"}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":-1}}"#,
        r#"{"type":"error"}"#,
    ] {
        let _ = p.line(&line(Stream::Stdout, text));
    }
    // A thread id that looks like a flag is dropped, never passed on.
    let events = parse(
        &mut CodexParser::new(false),
        &[line(
            Stream::Stdout,
            r#"{"type":"thread.started","thread_id":"--evil"}"#,
        )],
    );
    assert!(events.is_empty());
    assert_eq!(
        CodexParser::new(false).line(&line(Stream::Stderr, "warn")),
        [AgentEvent::Stderr {
            text: "warn".into()
        }]
    );
}

#[test]
fn run_arguments_follow_the_guide() {
    let inv = CodexProvider::default().run(&request());
    assert_eq!(
        args(&inv),
        [
            "--no-daemon",
            "exec",
            "--json",
            "--sandbox",
            "workspace-write",
            "-c",
            "approval_policy=never",
            "-c",
            "model_reasoning_effort=medium",
            "-C",
            r"C:\work tree",
            "-",
        ]
    );
    assert!(!args(&inv).iter().any(|a| a == "--full-auto"));
    assert_eq!(inv.stdin, StdinSource::Bytes(b"do it".to_vec()));
    assert!(inv.files.is_empty());
}

#[test]
fn read_only_questions_keep_the_sandbox_on_resume() {
    let provider = CodexProvider::default();
    let mut req = request();
    req.read_only = true;
    assert_eq!(
        args(&provider.run(&req)),
        [
            "--no-daemon",
            "exec",
            "--json",
            "--sandbox",
            "read-only",
            "-c",
            "approval_policy=never",
            "-c",
            "model_reasoning_effort=medium",
            "-C",
            r"C:\work tree",
            "-",
        ]
    );
    req.resume = Some(session(7));
    assert_eq!(
        args(&provider.run(&req)),
        [
            "--no-daemon",
            "exec",
            "resume",
            "--json",
            "-c",
            "sandbox_mode=read-only",
            "-c",
            "approval_policy=never",
            "-c",
            "model_reasoning_effort=medium",
            session(7).as_str(),
            "-",
        ]
    );
}

#[test]
fn resume_schema_and_model_arguments() {
    let provider = CodexProvider {
        model: Some("gpt-5.5".into()),
    };
    let mut req = request();
    req.resume = Some(session(7));
    req.tier = swarm_core::EffortTier::Heavy;
    req.output_schema = Some(serde_json::json!({"type": "object"}));
    let inv = provider.run(&req);
    assert_eq!(
        args(&inv),
        [
            "--no-daemon",
            "exec",
            "resume",
            "--json",
            "-c",
            "sandbox_mode=workspace-write",
            "-c",
            "approval_policy=never",
            "-m",
            "gpt-5.5",
            "-c",
            "model_reasoning_effort=high",
            "--output-schema",
            SCHEMA_PLACEHOLDER,
            "00000000-0000-4000-8000-000000000007",
            "-",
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
fn login_status_reads_the_text() {
    let p = CodexProvider::default();
    // Shapes recorded from `codex login status` (codex-cli 0.174.0).
    assert_eq!(
        p.is_logged_in(
            &outcome(0),
            &[line(Stream::Stderr, "Logged in using ChatGPT")]
        ),
        LoginStatus::LoggedIn
    );
    assert_eq!(
        p.is_logged_in(&outcome(1), &[line(Stream::Stdout, "Not logged in")]),
        LoginStatus::LoggedOut
    );
    assert!(matches!(
        p.is_logged_in(&outcome(2), &[line(Stream::Stderr, "error: boom")]),
        LoginStatus::Unknown { .. }
    ));
}

#[test]
fn commands_and_profile_env() {
    let p = CodexProvider::default();
    assert_eq!(p.executable(), "codex");
    assert_eq!(p.login_command(), ["login"]);
    assert_eq!(p.login_check_command(), ["login", "status"]);
}

/// Every object in `v` lists all of its properties as required and forbids extra ones.
fn assert_strict(v: &serde_json::Value, at: &str) {
    match v {
        serde_json::Value::Object(map) => {
            assert!(!map.contains_key("default"), "default at {at}");
            assert!(!map.contains_key("oneOf"), "oneOf at {at}");
            assert!(!map.contains_key("$schema"), "$schema at {at}");
            if map.get("$ref").is_some_and(|r| r.is_string()) {
                assert_eq!(map.len(), 1, "$ref with siblings at {at}");
            }
            if let Some(props) = map.get("properties").and_then(|p| p.as_object()) {
                let required: Vec<&str> = map["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r.as_str().unwrap())
                    .collect();
                for key in props.keys() {
                    assert!(
                        required.contains(&key.as_str()),
                        "{key} not required at {at}"
                    );
                }
                assert_eq!(map["additionalProperties"], false, "at {at}");
            }
            for (k, child) in map {
                assert_strict(child, &format!("{at}/{k}"));
            }
        }
        serde_json::Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                assert_strict(child, &format!("{at}/{i}"));
            }
        }
        _ => {}
    }
}

#[test]
fn the_plan_schema_is_made_strict_for_codex() {
    let strict = strict_schema(&swarm_core::plan_json_schema());
    assert_strict(&strict, "");
    let subtask = &strict["$defs"]["Subtask"];
    assert_eq!(subtask["required"].as_array().unwrap().len(), 9);
    assert!(strict["$defs"]["PlanKind"]["anyOf"].is_array());
}

#[test]
fn a_ref_loses_its_siblings_for_codex() {
    // Regression: codex-cli 0.174.0 rejected the plan schema with "$ref cannot have sibling
    // keyword description in strict schemas" (live run, 2026-12-04).
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "kind": {"$ref": "#/$defs/Kind", "description": "simple or multi", "default": "simple"}
        },
        "$defs": {"Kind": {"type": "string", "description": "kept on the definition"}}
    });
    let strict = strict_schema(&schema);
    assert_eq!(
        strict["properties"]["kind"],
        serde_json::json!({"$ref": "#/$defs/Kind"})
    );
    assert_eq!(
        strict["$defs"]["Kind"]["description"],
        "kept on the definition"
    );
}

#[test]
fn a_plan_with_every_field_filled_still_parses() {
    // What strict mode makes Codex send: optional lists empty, preferred_agent null.
    let json = r#"{"kind":"simple","subtasks":[{"id":"s1","title":"t","prompt":"p",
        "owns":["src/a.luau"],"reads":[],"resources":[],"depends_on":[],
        "preferred_agent":null,"acceptance":["ok"]}]}"#;
    swarm_core::parse_plan(json).unwrap();
}

#[test]
fn the_schema_file_codex_reads_is_the_strict_one() {
    let mut req = request();
    req.output_schema = Some(swarm_core::plan_json_schema());
    let inv = CodexProvider::default().run(&req);
    let file: serde_json::Value = serde_json::from_str(&inv.files[0].contents).unwrap();
    assert_eq!(file, strict_schema(&swarm_core::plan_json_schema()));
}
