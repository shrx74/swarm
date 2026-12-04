//! Opt-in checks against the installed `claude` CLI (`cargo test -p swarm-providers -- --ignored`).
//! They only run `claude auth status`: no prompt, no plan usage.

// Test-only file: helpers may panic on unexpected results.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use swarm_core::AgentId;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{ClaudeProvider, LoginStatus, Provider};
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "needs the real claude CLI installed"]
async fn fresh_profile_is_logged_out() {
    let base = std::env::temp_dir().join(format!("swarm claude live {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let provider = ClaudeProvider::default();
    let profile = app
        .ensure_profile(&AgentId::new("claude-live").unwrap(), provider.kind())
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    let status = driver::check_login(
        &provider,
        &ctx,
        Duration::from_secs(60),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, LoginStatus::LoggedOut);
    // The CLI wrote its own state into the profile folder, not the user's ~/.claude.
    assert!(ctx.profile.dir.join(".claude.json").exists());
    let _ = std::fs::remove_dir_all(&base);
}
