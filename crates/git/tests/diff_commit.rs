//! M2.5: changed paths and Swarm-authored commits.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_git::{CommitOutcome, changed_paths, commit_all};
use swarm_platform::process::{self, ProcessSpec};
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm diff {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn git(repo: &std::path::Path, args: &[&str]) {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success(), "{args:?} {lines:?}");
}

#[tokio::test]
async fn lists_modified_and_untracked_then_commits() {
    let tmp = Temp::new("ok");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(repo.join("README"), "one\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;

    std::fs::write(repo.join("README"), "two\n").unwrap();
    std::fs::write(repo.join("note.txt"), "new\n").unwrap();

    let paths = changed_paths(&repo).await.unwrap();
    assert!(paths.iter().any(|p| p == "README"), "{paths:?}");
    assert!(paths.iter().any(|p| p == "note.txt"), "{paths:?}");

    match commit_all(&repo, "swarm: t1").await.unwrap() {
        CommitOutcome::Committed { sha } => assert!(!sha.is_empty()),
        CommitOutcome::Empty => panic!("expected a commit"),
    }
    assert!(changed_paths(&repo).await.unwrap().is_empty());
    assert!(matches!(
        commit_all(&repo, "swarm: again").await.unwrap(),
        CommitOutcome::Empty
    ));
}
