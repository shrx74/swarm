//! M1.4: data folder and per-agent profile folders.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};

use swarm_core::{AgentId, ProviderKind};
use swarm_platform::profiles::{AppDirs, MARKER_FILE, ProfileError};

/// A fresh data folder with spaces in its path. Tests pass a different "temp" folder so the
/// real temp folder can host the test data.
fn dirs(tag: &str) -> (AppDirs, PathBuf) {
    let root = std::env::temp_dir()
        .join(format!("swarm profiles {tag} {}", std::process::id()))
        .join("Project Swarm");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
    std::fs::create_dir_all(&root).unwrap();
    let fake_temp = root.parent().unwrap().join("pretend temp");
    (AppDirs::new(root.clone(), &fake_temp).unwrap(), root)
}

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

#[test]
fn ensure_creates_profile_with_marker_and_is_idempotent() {
    let (app, root) = dirs("ensure");
    let p = app
        .ensure_profile(&id("claude-1"), ProviderKind::Claude)
        .unwrap();
    assert!(p.dir.is_dir());
    assert!(p.dir.ends_with(Path::new("profiles").join("claude-1")));
    assert!(!p.dir.to_string_lossy().starts_with(r"\\?\"), "{:?}", p.dir);
    assert!(p.dir.starts_with(dunce::canonicalize(&root).unwrap()));

    let marker = std::fs::read_to_string(p.dir.join(MARKER_FILE)).unwrap();
    assert!(marker.contains(r#""version": 1"#), "{marker}");
    assert!(marker.contains(r#""provider": "claude""#), "{marker}");

    // A file the provider CLI wrote survives a second ensure.
    std::fs::write(p.dir.join("cli-state.json"), "{}").unwrap();
    let again = app
        .ensure_profile(&id("claude-1"), ProviderKind::Claude)
        .unwrap();
    assert_eq!(again, p);
    assert!(p.dir.join("cli-state.json").exists());
}

#[test]
fn two_accounts_of_one_provider_get_separate_folders() {
    let (app, _) = dirs("separate");
    let a = app
        .ensure_profile(&id("claude-1"), ProviderKind::Claude)
        .unwrap();
    let b = app
        .ensure_profile(&id("claude-2"), ProviderKind::Claude)
        .unwrap();
    assert_ne!(a.dir, b.dir);
    assert!(!a.dir.starts_with(&b.dir) && !b.dir.starts_with(&a.dir));
}

#[test]
fn provider_mismatch_is_refused() {
    let (app, _) = dirs("mismatch");
    app.ensure_profile(&id("agent-a"), ProviderKind::Codex)
        .unwrap();
    let err = app
        .ensure_profile(&id("agent-a"), ProviderKind::Cursor)
        .unwrap_err();
    assert!(matches!(err, ProfileError::NotAProfile { .. }), "{err}");
}

#[test]
fn foreign_folder_is_left_alone() {
    let (app, _) = dirs("foreign");
    let dir = app.profile_dir(&id("someone"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("precious.txt"), "keep me").unwrap();

    let err = app
        .ensure_profile(&id("someone"), ProviderKind::Claude)
        .unwrap_err();
    assert!(matches!(err, ProfileError::NotAProfile { .. }), "{err}");
    let err = app.remove_profile(&id("someone")).unwrap_err();
    assert!(matches!(err, ProfileError::NotAProfile { .. }), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("precious.txt")).unwrap(),
        "keep me"
    );
}

#[test]
fn marker_for_another_agent_is_refused() {
    let (app, _) = dirs("wrong marker");
    let a = app
        .ensure_profile(&id("agent-a"), ProviderKind::Claude)
        .unwrap();
    let b_dir = app.profile_dir(&id("agent-b"));
    std::fs::create_dir_all(&b_dir).unwrap();
    std::fs::copy(a.dir.join(MARKER_FILE), b_dir.join(MARKER_FILE)).unwrap();
    let err = app.remove_profile(&id("agent-b")).unwrap_err();
    assert!(matches!(err, ProfileError::NotAProfile { .. }), "{err}");
    assert!(b_dir.exists());
}

#[test]
fn newer_marker_version_is_reported() {
    let (app, _) = dirs("newer");
    let p = app
        .ensure_profile(&id("agent-a"), ProviderKind::Claude)
        .unwrap();
    std::fs::write(
        p.dir.join(MARKER_FILE),
        r#"{"version": 99, "agent": "agent-a", "provider": "claude", "new_field": true}"#,
    )
    .unwrap();
    let err = app.read_marker(&id("agent-a")).unwrap_err();
    assert!(
        matches!(err, ProfileError::NewerMarker { found: 99, .. }),
        "{err}"
    );
}

#[test]
fn list_skips_junk() {
    let (app, _) = dirs("list");
    app.ensure_profile(&id("b-agent"), ProviderKind::Codex)
        .unwrap();
    app.ensure_profile(&id("a-agent"), ProviderKind::Claude)
        .unwrap();
    std::fs::create_dir_all(app.profiles_dir().join("no-marker")).unwrap();
    std::fs::create_dir_all(app.profiles_dir().join("Not Valid Id")).unwrap();
    std::fs::write(app.profiles_dir().join("stray-file"), "").unwrap();

    let listed: Vec<_> = app
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| (p.agent.to_string(), p.provider))
        .collect();
    assert_eq!(
        listed,
        [
            ("a-agent".to_owned(), ProviderKind::Claude),
            ("b-agent".to_owned(), ProviderKind::Codex)
        ]
    );
}

#[test]
fn list_with_no_profiles_folder_is_empty() {
    let (app, _) = dirs("list empty");
    assert!(app.list_profiles().unwrap().is_empty());
}

#[test]
fn remove_deletes_profile_once() {
    let (app, _) = dirs("remove");
    let p = app
        .ensure_profile(&id("gone"), ProviderKind::Cursor)
        .unwrap();
    std::fs::create_dir_all(p.dir.join(".cursor")).unwrap();
    std::fs::write(p.dir.join(".cursor").join("cli-config.json"), "{}").unwrap();
    assert!(app.remove_profile(&id("gone")).unwrap());
    assert!(!p.dir.exists());
    assert!(!app.remove_profile(&id("gone")).unwrap());
}

#[test]
fn remove_refuses_a_link_to_another_folder() {
    let (app, root) = dirs("link");
    // A real profile somewhere else, then a link in the profiles folder pointing at it.
    let victim_app = AppDirs::new(root.join("elsewhere"), &root.join("pretend temp")).unwrap();
    let victim = victim_app
        .ensure_profile(&id("linked"), ProviderKind::Claude)
        .unwrap();
    std::fs::write(victim.dir.join("login.json"), "secret-ish").unwrap();
    std::fs::create_dir_all(app.profiles_dir()).unwrap();
    let link = app.profile_dir(&id("linked"));
    make_dir_link(&victim.dir, &link);

    let err = app.remove_profile(&id("linked")).unwrap_err();
    assert!(matches!(err, ProfileError::NotAProfile { .. }), "{err}");
    assert!(
        victim.dir.join("login.json").exists(),
        "link target was deleted"
    );
}

#[test]
fn data_folder_must_be_absolute_and_outside_temp() {
    let temp = std::env::temp_dir();
    let err = AppDirs::new(temp.join("Project Swarm"), &temp).unwrap_err();
    assert!(matches!(err, ProfileError::UnderTemp { .. }), "{err}");
    let err = AppDirs::new(PathBuf::from("relative/swarm"), &temp).unwrap_err();
    assert!(matches!(err, ProfileError::NotAbsolute(_)), "{err}");
}

#[test]
fn default_and_legacy_names_are_platform_specific() {
    #[cfg(any(windows, target_os = "macos"))]
    {
        assert_eq!(swarm_platform::profiles::DATA_DIR_NAME, "Swarm");
        assert_eq!(
            swarm_platform::profiles::LEGACY_DATA_DIR_NAME,
            "Project Swarm"
        );
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        assert_eq!(swarm_platform::profiles::DATA_DIR_NAME, "swarm");
        assert_eq!(
            swarm_platform::profiles::LEGACY_DATA_DIR_NAME,
            "project-swarm"
        );
    }
}

#[cfg(windows)]
fn make_dir_link(target: &Path, link: &Path) {
    // A junction needs no admin rights. Test-only, so std::process directly.
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
}

#[cfg(unix)]
fn make_dir_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}
