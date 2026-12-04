//! M1.11: interactive login in a pseudo-terminal, end to end with `fake-agent`.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::AgentId;
use swarm_platform::process::EndReason;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext, LoginSession};
use swarm_providers::{LoginStatus, Provider};
use swarm_testkit::FakeProvider;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Setup {
    base: PathBuf,
    provider: FakeProvider,
    ctx: AgentContext,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn setup(tag: &str) -> Setup {
    let base = std::env::temp_dir().join(format!("swarm login {tag} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let provider = FakeProvider::new(env!("CARGO_BIN_EXE_fake-agent"));
    let profile = app
        .ensure_profile(&AgentId::new("fake-login").unwrap(), provider.kind())
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    Setup {
        base,
        provider,
        ctx,
    }
}

async fn status(s: &Setup) -> LoginStatus {
    driver::check_login(
        &s.provider,
        &s.ctx,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

/// Read terminal output until it contains `needle`; then keep draining in the background.
async fn read_until(mut rx: mpsc::Receiver<Vec<u8>>, needle: &str) -> String {
    let mut seen = String::new();
    let found = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(chunk) = rx.recv().await {
            seen.push_str(&String::from_utf8_lossy(&chunk));
            if seen.contains(needle) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(found, "never saw {needle:?} in {seen:?}");
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    seen
}

#[tokio::test]
async fn interactive_login_through_a_terminal() {
    let s = setup("ok");
    assert_eq!(status(&s).await, LoginStatus::LoggedOut);

    let LoginSession {
        mut session,
        input,
        output,
    } = driver::start_login(&s.provider, &s.ctx, 30, 100).unwrap();
    let screen = read_until(output, "Paste the code:").await;
    // The CLI really sees a terminal, which is the point of using a pty.
    assert!(screen.contains("tty=true"), "{screen:?}");
    input.resize(40, 120).unwrap();
    input.write(b"letmein\r".to_vec()).await.unwrap();

    let outcome = session
        .wait(Some(Duration::from_secs(30)), CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success(), "{outcome:?}");
    assert_eq!(status(&s).await, LoginStatus::LoggedIn);
    // The login landed in this profile.
    assert!(s.ctx.profile.dir.join("logged-in").exists());
}

#[tokio::test]
async fn a_wrong_answer_leaves_the_profile_logged_out() {
    let s = setup("wrong");
    let LoginSession {
        mut session,
        input,
        output,
    } = driver::start_login(&s.provider, &s.ctx, 24, 80).unwrap();
    read_until(output, "Paste the code:").await;
    input.write(b"nope\r".to_vec()).await.unwrap();
    let outcome = session
        .wait(Some(Duration::from_secs(30)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.end, EndReason::Exited);
    assert_eq!(outcome.exit_code, Some(1));
    assert_eq!(status(&s).await, LoginStatus::LoggedOut);
}

#[tokio::test]
async fn cancelling_a_login_kills_it() {
    let s = setup("cancel");
    let LoginSession {
        mut session,
        output,
        ..
    } = driver::start_login(&s.provider, &s.ctx, 24, 80).unwrap();
    read_until(output, "Paste the code:").await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        trigger.cancel();
    });
    let outcome = session
        .wait(Some(Duration::from_secs(60)), cancel)
        .await
        .unwrap();
    assert_eq!(outcome.end, EndReason::Cancelled);
    assert_eq!(outcome.exit_code, None);
    assert!(outcome.elapsed < Duration::from_secs(30), "{outcome:?}");
    assert_eq!(status(&s).await, LoginStatus::LoggedOut);
    // A second wait is an error, not a hang.
    assert!(session.wait(None, CancellationToken::new()).await.is_err());
}

#[tokio::test]
async fn an_abandoned_login_times_out() {
    let s = setup("timeout");
    let LoginSession {
        mut session,
        output,
        ..
    } = driver::start_login(&s.provider, &s.ctx, 24, 80).unwrap();
    read_until(output, "Paste the code:").await;
    let outcome = session
        .wait(Some(Duration::from_millis(500)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.end, EndReason::TimedOut);
}

#[tokio::test]
async fn dropping_a_running_login_does_not_hang() {
    let s = setup("drop");
    let login = driver::start_login(&s.provider, &s.ctx, 24, 80).unwrap();
    let pid = login.session.pid();
    assert!(pid.is_some());
    drop(login);
    assert_eq!(status(&s).await, LoginStatus::LoggedOut);
}
