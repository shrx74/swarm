//! M1.13: `agent status` and the `agent login` loop, end to end with `fake-agent`.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_cli::agent::{self, AddOptions};
use swarm_cli::login::{self, LoginInput};
use swarm_cli::{Cli, ProviderFactory};
use swarm_core::{AgentId, ProviderKind};
use swarm_platform::process::EndReason;
use swarm_platform::profiles::AppDirs;
use swarm_providers::LoginStatus;
use swarm_providers::driver::AgentContext;
use swarm_testkit::FakeProvider;
use tokio::sync::mpsc;

struct Setup {
    base: PathBuf,
    cli: Cli,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn setup(tag: &str) -> Setup {
    let exe = swarm_testkit::fake_agent_exe()
        .expect("fake-agent is not built; run `cargo test --workspace`")
        .to_string_lossy()
        .into_owned();
    let factory: ProviderFactory = Arc::new(move |kind, _model| {
        let mut fake = FakeProvider::new(exe.clone());
        fake.kind = kind;
        Box::new(fake)
    });
    let base = std::env::temp_dir().join(format!("swarm cli login {tag} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let mut cli = Cli::open(app, factory).unwrap();
    for (id, kind) in [
        ("fake-1", ProviderKind::Claude),
        ("fake-2", ProviderKind::Codex),
    ] {
        let opts = AddOptions {
            id: AgentId::new(id).unwrap(),
            provider: kind,
            name: None,
            concurrency_cap: 1,
            model: None,
            orchestrator: false,
        };
        agent::add(&mut cli, opts, &mut Vec::new()).unwrap();
    }
    Setup { base, cli }
}

fn ctx(s: &Setup, id: &str) -> (Box<dyn swarm_providers::Provider>, AgentContext) {
    let id = AgentId::new(id).unwrap();
    let rec = s.cli.store.agent(&id).unwrap().unwrap();
    let provider = s.cli.provider(rec.provider, None);
    let profile = s.cli.app.ensure_profile(&id, rec.provider).unwrap();
    let ctx = AgentContext::resolve(provider.as_ref(), profile).unwrap();
    (provider, ctx)
}

#[tokio::test]
async fn login_then_status() {
    let s = setup("ok");
    let (provider, ctx) = ctx(&s, "fake-1");
    let (tx, rx) = mpsc::channel(8);
    tx.send(LoginInput::Resize {
        rows: 40,
        cols: 120,
    })
    .await
    .unwrap();
    tx.send(LoginInput::Keys(b"letmein\r".to_vec()))
        .await
        .unwrap();
    let mut screen = Vec::new();
    let (outcome, status) = login::drive(
        provider.as_ref(),
        &ctx,
        (24, 80),
        rx,
        &mut screen,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert!(outcome.success(), "{outcome:?}");
    assert_eq!(status, LoginStatus::LoggedIn);
    let screen = String::from_utf8_lossy(&screen);
    assert!(screen.contains("Paste the code:"), "{screen:?}");

    // Only the agent that logged in is logged in: profiles are separate.
    let mut out = Vec::new();
    let all = agent::status(&s.cli, None, false, &mut out).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].login, Ok(LoginStatus::LoggedIn));
    assert_eq!(all[1].login, Ok(LoginStatus::LoggedOut));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("logged in"), "{text}");
    assert!(text.contains("swarm-cli agent login fake-2"), "{text}");

    let mut out = Vec::new();
    let one = agent::status(
        &s.cli,
        Some(&AgentId::new("fake-2").unwrap()),
        true,
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(one.len(), 1);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json[0]["login"], "logged out");
}

#[tokio::test]
async fn aborting_a_login_kills_it() {
    let s = setup("abort");
    let (provider, ctx) = ctx(&s, "fake-1");
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tx.send(LoginInput::Abort).await;
        // Keep the channel open: the login must stop because of the abort, not the close.
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let (outcome, status) = login::drive(
        provider.as_ref(),
        &ctx,
        (24, 80),
        rx,
        &mut Vec::new(),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert_eq!(outcome.end, EndReason::Cancelled);
    assert!(outcome.elapsed < Duration::from_secs(30), "{outcome:?}");
    assert_eq!(status, LoginStatus::LoggedOut);
}

#[tokio::test]
async fn a_closed_keyboard_still_ends_at_the_timeout() {
    let s = setup("timeout");
    let (provider, ctx) = ctx(&s, "fake-2");
    let (tx, rx) = mpsc::channel(1);
    drop(tx);
    let (outcome, status) = login::drive(
        provider.as_ref(),
        &ctx,
        (24, 80),
        rx,
        &mut Vec::new(),
        Duration::from_millis(800),
    )
    .await
    .unwrap();
    assert_eq!(outcome.end, EndReason::TimedOut);
    assert_eq!(status, LoginStatus::LoggedOut);
}

#[tokio::test]
async fn status_reports_a_missing_cli() {
    let base = std::env::temp_dir().join(format!("swarm cli missing {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let factory: ProviderFactory = Arc::new(|kind, _| {
        let mut fake = FakeProvider::new("swarm-no-such-cli-anywhere");
        fake.kind = kind;
        Box::new(fake)
    });
    let app = AppDirs::new(base.join("data"), &base.join("pretend temp")).unwrap();
    let mut cli = Cli::open(app, factory).unwrap();
    let opts = AddOptions {
        id: AgentId::new("x-1").unwrap(),
        provider: ProviderKind::Cursor,
        name: None,
        concurrency_cap: 1,
        model: None,
        orchestrator: true,
    };
    let rec = agent::add(&mut cli, opts, &mut Vec::new()).unwrap();
    assert!(rec.is_orchestrator);
    let all = agent::status(&cli, None, false, &mut Vec::new())
        .await
        .unwrap();
    let err = all[0].login.as_ref().unwrap_err();
    assert!(err.contains("swarm-no-such-cli-anywhere"), "{err}");
    drop(cli);
    let _ = std::fs::remove_dir_all(&base);
}
