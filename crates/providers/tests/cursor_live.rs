//! Opt-in checks against the installed `cursor-agent` CLI
//! (`cargo test -p swarm-providers --test cursor_live -- --ignored`).
//! They use a fresh, logged-out profile: no model call, no plan usage. They prove the profile
//! environment hides the machine's own Cursor login and that the CLI's stderr error becomes the
//! run's failure reason. (The CLI checks the login before it reads the prompt, so these do not
//! prove stdin delivery; the recorded fixtures do.)

// Test-only file: helpers may panic on unexpected results.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use swarm_core::AgentId;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{AgentEvent, CursorProvider, LoginStatus, Provider, RunRequest, RunStatus};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn context(tag: &str) -> (std::path::PathBuf, CursorProvider, AgentContext) {
    let base = std::env::temp_dir().join(format!("swarm cursor live {tag} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let provider = CursorProvider::default();
    let profile = app
        .ensure_profile(&AgentId::new("cursor-live").unwrap(), provider.kind())
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    (base, provider, ctx)
}

#[tokio::test]
#[ignore = "needs the real cursor-agent CLI installed"]
async fn fresh_profile_is_logged_out_even_when_the_machine_is_logged_in() {
    let (base, provider, ctx) = context("login");
    let status = driver::check_login(
        &provider,
        &ctx,
        Duration::from_secs(60),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, LoginStatus::LoggedOut);
    assert!(ctx.profile.dir.join(".cursor").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[ignore = "needs the real cursor-agent CLI installed"]
async fn logged_out_run_fails_with_the_cli_error() {
    let (base, provider, ctx) = context("run");
    let worktree = base.join("work tree");
    std::fs::create_dir_all(&worktree).unwrap();
    let (tx, mut rx) = mpsc::channel(64);
    let collector = tokio::spawn(async move {
        let mut all = Vec::new();
        while let Some(e) = rx.recv().await {
            all.push(e);
        }
        all
    });
    let summary = driver::run(
        &provider,
        &ctx,
        RunRequest {
            tier: swarm_core::EffortTier::Standard,
            prompt: "Reply OK.".into(),
            worktree,
            read_only: false,
            resume: None,
            output_schema: None,
            timeout: Duration::from_secs(120),
        },
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let events = collector.await.unwrap();
    assert!(
        matches!(&summary.status, RunStatus::Failed { reason } if reason.contains("Authentication required")),
        "{events:#?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    let _ = std::fs::remove_dir_all(&base);
}
