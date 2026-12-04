//! The provider driver, end to end with `fake-agent`.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::{AgentId, SessionId, Timestamp};
use swarm_platform::process::ProcessSpec;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext, ProviderError};
use swarm_providers::{
    AgentEvent, AntigravityProvider, LoginStatus, Provider, RunRequest, RunStatus, Usage,
};
use swarm_testkit::FakeProvider;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Setup {
    provider: FakeProvider,
    ctx: AgentContext,
    worktree: PathBuf,
}

fn setup(tag: &str, args: &[&str]) -> Setup {
    let base = std::env::temp_dir().join(format!("swarm driver {tag} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let worktree = base.join("work tree");
    std::fs::create_dir_all(&worktree).unwrap();
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let provider =
        FakeProvider::new(env!("CARGO_BIN_EXE_fake-agent")).with_args(args.iter().copied());
    let profile = app
        .ensure_profile(&AgentId::new("fake-1").unwrap(), provider.kind())
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    Setup {
        provider,
        ctx,
        worktree,
    }
}

fn request(s: &Setup, prompt: &str) -> RunRequest {
    RunRequest {
        tier: swarm_core::EffortTier::Standard,
        prompt: prompt.to_owned(),
        worktree: s.worktree.clone(),
        read_only: false,
        resume: None,
        output_schema: None,
        timeout: Duration::from_secs(30),
    }
}

async fn run_all(
    s: &Setup,
    req: RunRequest,
    cancel: CancellationToken,
) -> (driver::RunSummary, Vec<AgentEvent>) {
    let (tx, mut rx) = mpsc::channel(64);
    let collector = tokio::spawn(async move {
        let mut all = Vec::new();
        while let Some(e) = rx.recv().await {
            all.push(e);
        }
        all
    });
    let summary = driver::run(&s.provider, &s.ctx, req, tx, cancel)
        .await
        .unwrap();
    let events = collector.await.unwrap();
    // The core guarantee: exactly one Finished, and it is last.
    assert_eq!(
        events.iter().filter(|e| e.is_finished()).count(),
        1,
        "{events:#?}"
    );
    assert!(events.last().unwrap().is_finished(), "{events:#?}");
    (summary, events)
}

#[tokio::test]
async fn successful_run_streams_events_and_reports_usage() {
    let s = setup("success", &["--say", "working on it"]);
    let (summary, events) = run_all(
        &s,
        request(&s, "fix \"the\" button"),
        CancellationToken::new(),
    )
    .await;

    assert_eq!(summary.status, RunStatus::Success);
    assert_eq!(
        summary.session_id,
        Some(SessionId::new("fake-session-1").unwrap())
    );
    assert_eq!(
        summary.usage,
        Some(Usage {
            input_tokens: Some(120),
            output_tokens: Some(30),
            ..Usage::default()
        })
    );
    assert_eq!(summary.final_text.as_deref(), Some("done"));
    assert_eq!(
        &events[..2],
        &[
            AgentEvent::SessionStarted {
                session_id: SessionId::new("fake-session-1").unwrap()
            },
            AgentEvent::Text {
                text: "working on it".into()
            },
        ]
    );
    assert_eq!(s.provider.usage(events.last().unwrap()), summary.usage);
}

#[tokio::test]
async fn prompt_goes_through_stdin_unchanged() {
    let s = setup("stdin", &["--echo-prompt"]);
    let prompt = "line 1
\"quoted\" & %PATH% ^| — ü";
    let (summary, _) = run_all(&s, request(&s, prompt), CancellationToken::new()).await;
    assert_eq!(summary.final_text.as_deref(), Some(prompt));
}

#[tokio::test]
async fn non_json_lines_are_kept_as_unparsed() {
    let s = setup("garbage", &["--garbage"]);
    let (summary, events) = run_all(&s, request(&s, "x"), CancellationToken::new()).await;
    assert_eq!(summary.status, RunStatus::Success);
    assert!(events.contains(&AgentEvent::Unparsed {
        text: "this is not json".into()
    }));
}

#[tokio::test]
async fn resume_reuses_the_session() {
    let s = setup("resume", &[]);
    let mut req = request(&s, "try again with feedback");
    req.resume = Some(SessionId::new("abc-123").unwrap());
    let (summary, _) = run_all(&s, req, CancellationToken::new()).await;
    assert_eq!(summary.session_id, Some(SessionId::new("abc-123").unwrap()));
}

#[tokio::test]
async fn rate_limit_without_result_becomes_rate_limited() {
    let s = setup("rate limit", &["--rate-limit"]);
    let before = Timestamp::now();
    let (summary, events) = run_all(&s, request(&s, "x"), CancellationToken::new()).await;
    let RunStatus::RateLimited { reset_at: Some(at) } = summary.status else {
        panic!("{:?}", summary.status);
    };
    assert!(at >= before.saturating_add(Duration::from_secs(59)));
    let detected: Vec<_> = events
        .iter()
        .filter_map(|e| s.provider.detect_rate_limit(e))
        .collect();
    assert_eq!(detected.len(), 2, "event and final status both report it");
}

#[tokio::test]
async fn crash_without_result_is_a_failure_with_exit_code() {
    let s = setup("crash", &["--crash"]);
    let (summary, _) = run_all(&s, request(&s, "x"), CancellationToken::new()).await;
    assert_eq!(
        summary.status,
        RunStatus::Failed {
            reason: "the CLI exited with code 3 without a result".into()
        }
    );
    // The session id seen before the crash is kept, so the run can be resumed.
    assert_eq!(
        summary.session_id,
        Some(SessionId::new("fake-session-1").unwrap())
    );
}

#[tokio::test]
async fn agent_reported_error_is_a_failure() {
    let s = setup("is error", &["--exit-code", "1"]);
    let (summary, _) = run_all(&s, request(&s, "x"), CancellationToken::new()).await;
    assert!(
        matches!(summary.status, RunStatus::Failed { .. }),
        "{:?}",
        summary.status
    );
}

#[tokio::test]
async fn timeout_wins_over_anything_reported() {
    let s = setup("timeout", &["--sleep-ms", "60000"]);
    let mut req = request(&s, "x");
    req.timeout = Duration::from_millis(500);
    let (summary, _) = run_all(&s, req, CancellationToken::new()).await;
    assert_eq!(summary.status, RunStatus::TimedOut);
}

#[tokio::test]
async fn cancel_is_reported_as_cancelled() {
    let s = setup("cancel", &["--sleep-ms", "60000"]);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        trigger.cancel();
    });
    let (summary, _) = run_all(&s, request(&s, "x"), cancel).await;
    assert_eq!(summary.status, RunStatus::Cancelled);
}

#[tokio::test]
async fn structured_output_is_passed_through() {
    let s = setup(
        "structured",
        &["--structured", r#"{"kind":"simple","subtasks":[]}"#],
    );
    let (summary, _) = run_all(&s, request(&s, "plan this"), CancellationToken::new()).await;
    assert_eq!(
        summary.structured,
        Some(serde_json::json!({"kind": "simple", "subtasks": []}))
    );
}

#[tokio::test]
async fn stderr_lines_become_events() {
    let s = setup("stderr", &["--stderr", "warning: something"]);
    let (_, events) = run_all(&s, request(&s, "x"), CancellationToken::new()).await;
    assert!(events.contains(&AgentEvent::Stderr {
        text: "warning: something".into()
    }));
}

#[tokio::test]
async fn missing_worktree_is_rejected_without_events() {
    let s = setup("no worktree", &[]);
    let mut req = request(&s, "x");
    req.worktree = s.worktree.join("does not exist");
    let (tx, mut rx) = mpsc::channel(8);
    let err = driver::run(&s.provider, &s.ctx, req, tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::InvalidRequest(_)), "{err}");
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn login_check_follows_the_profile() {
    let s = setup("login", &[]);
    let check = || {
        driver::check_login(
            &s.provider,
            &s.ctx,
            Duration::from_secs(30),
            CancellationToken::new(),
        )
    };
    assert_eq!(check().await.unwrap(), LoginStatus::LoggedOut);

    // Log in non-interactively (the interactive path is covered in `login.rs`).
    let mut spec =
        ProcessSpec::from_launch(s.ctx.launch.clone(), Duration::from_secs(30)).arg("--login");
    spec.env_set.extend(s.provider.profile_env(&s.ctx.profile));
    let (outcome, _) = swarm_platform::process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success());

    assert_eq!(check().await.unwrap(), LoginStatus::LoggedIn);
}

#[tokio::test]
async fn headroom_check_uses_the_antigravity_status_command() {
    let s = setup("headroom", &[]);
    let mut ctx = s.ctx;
    ctx.launch.prefix_args.extend([
        "--usage-json".into(),
        r#"{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"remaining_fraction":0.25}]}]}}}"#
            .into(),
    ]);

    let headroom = driver::check_headroom(
        &AntigravityProvider::default(),
        &ctx,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(headroom, Some(250));
}

async fn login_of(s: &Setup) -> LoginStatus {
    driver::check_login(
        &s.provider,
        &s.ctx,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn two_profiles_have_independent_logins() {
    let a = setup("login a", &[]);
    let b = setup("login b", &[]);
    std::fs::write(a.ctx.profile.dir.join("logged-in"), "yes").unwrap();
    assert_eq!(login_of(&a).await, LoginStatus::LoggedIn);
    assert_eq!(login_of(&b).await, LoginStatus::LoggedOut);
}

#[tokio::test]
async fn run_files_are_written_to_the_profile_and_removed_after() {
    let mut s = setup("run files", &["--cat", "{schema}"]);
    s.provider.files.push(swarm_providers::RunFile {
        placeholder: "{schema}".into(),
        extension: "json".into(),
        contents: r#"{"type":"object"}"#.into(),
    });
    let (summary, events) = run_all(&s, request(&s, "plan"), CancellationToken::new()).await;
    assert_eq!(summary.status, RunStatus::Success);
    assert!(
        events.contains(&AgentEvent::Text {
            text: r#"{"type":"object"}"#.into()
        }),
        "{events:#?}"
    );
    let dir = s.ctx.profile.dir.join(driver::RUN_FILES_DIR);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    assert!(!s.worktree.join("{schema}").exists());
}

#[tokio::test]
async fn run_file_placeholder_must_appear_once() {
    let mut s = setup("run files missing", &[]);
    s.provider.files.push(swarm_providers::RunFile {
        placeholder: "{nowhere}".into(),
        extension: "json".into(),
        contents: "{}".into(),
    });
    let (tx, _rx) = mpsc::channel(8);
    let err = driver::run(
        &s.provider,
        &s.ctx,
        request(&s, "x"),
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ProviderError::InvalidRequest(_)), "{err}");
}
