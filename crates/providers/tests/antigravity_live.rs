//! Opt-in check against the installed `agy` CLI
//! (`cargo test -p swarm-providers --test antigravity_live -- --ignored`).
//! Runs only `agy usage --json` (no model call). Needs the machine to be signed in to agy.

// Test-only file: helpers may panic on unexpected results.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use swarm_core::AgentId;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{AntigravityProvider, LoginIsolation, LoginStatus, Provider};
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "needs the real agy CLI installed and signed in"]
async fn a_fresh_profile_shares_the_machine_login() {
    let base = std::env::temp_dir().join(format!("swarm agy live {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let provider = AntigravityProvider::default();
    let profile = app
        .ensure_profile(&AgentId::new("agy-live").unwrap(), provider.kind())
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
    // The login is in the OS credential store, not the profile: a brand-new profile is
    // already logged in. This is why the provider reports MachineWide.
    assert_eq!(status, LoginStatus::LoggedIn);
    assert_eq!(provider.login_isolation(), LoginIsolation::MachineWide);
    // State does follow the profile folder.
    assert!(ctx.profile.dir.join(".gemini").exists());
    let _ = std::fs::remove_dir_all(&base);
}
