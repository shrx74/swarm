//! M2.3: worktrees outside the repo, locked while in use, removed without following links.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_core::TaskId;
use swarm_git::{GitError, Worktree, Worktrees};
use swarm_platform::process::{self, ProcessSpec};
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm wt {tag} {}", std::process::id()));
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

async fn git(repo: &Path, args: &[&str]) {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success(), "{args:?} {lines:?}");
}

async fn repo(dir: &Path) -> PathBuf {
    let repo = dir.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(repo.join("README"), "hello\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    repo
}

#[tokio::test]
async fn creates_locks_and_removes_outside_the_repo() {
    let tmp = Temp::new("ok");
    let repo = repo(&tmp.0).await;
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let wt = trees.create(&repo, TaskId(7)).await.unwrap();
    // Worktree paths are canonical; the root as given may be a short (8.3) or subst path,
    // e.g. TEMP on GitHub's Windows runners is C:\Users\RUNNER~1\...
    let root = dunce::canonicalize(trees.root()).unwrap();
    assert!(
        wt.path.starts_with(&root),
        "{:?} not under {root:?}",
        wt.path
    );
    assert!(!wt.path.starts_with(&repo));
    assert!(wt.path.join("README").is_file());
    assert_eq!(wt.branch, "swarm/t7");
    assert!(trees.longpaths_enabled(&repo).await.unwrap());
    assert!(std::fs::symlink_metadata(&wt.path).unwrap().is_dir());

    trees.lock(&wt).await.unwrap();
    assert!(trees.is_locked(&wt).await.unwrap());
    trees.unlock(&wt).await.unwrap();
    assert!(!trees.is_locked(&wt).await.unwrap());

    let second = trees.create(&repo, TaskId(8)).await.unwrap();
    assert_ne!(wt.path, second.path);

    trees.remove(&wt).await.unwrap();
    assert!(!wt.path.exists());
    assert!(second.path.join("README").is_file());
    trees.remove(&second).await.unwrap();
}

#[tokio::test]
async fn a_detached_worktree_uses_the_target_tip_and_discards_changes() {
    let tmp = Temp::new("detached");
    let repo = repo(&tmp.0).await;
    let main = swarm_git::rev_parse(&repo, "HEAD").await.unwrap();
    git(&repo, &["switch", "-c", "target"]).await;
    std::fs::write(repo.join("README"), "target").unwrap();
    git(&repo, &["commit", "-am", "target content"]).await;
    let target = swarm_git::rev_parse(&repo, "HEAD").await.unwrap();
    git(&repo, &["switch", "main"]).await;

    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let wt = trees.create_detached(&repo, "target").await.unwrap();
    assert_eq!(wt.commit, target);
    assert_eq!(
        swarm_git::rev_parse(&wt.path, "HEAD").await.unwrap(),
        target
    );
    assert!(
        std::fs::read_to_string(wt.path.join(".git"))
            .unwrap()
            .starts_with("gitdir:")
    );
    // A commit on the disposable checkout leaves the target branch at its original tip.
    std::fs::write(wt.path.join("README"), "changed in detached worktree").unwrap();
    git(&wt.path, &["commit", "-am", "disposable edit"]).await;
    assert_eq!(
        swarm_git::committed_changed_paths(&wt.path, &wt.commit)
            .await
            .unwrap(),
        ["README"]
    );
    assert_eq!(swarm_git::rev_parse(&repo, "target").await.unwrap(), target);

    trees.remove_detached(&wt).await.unwrap();
    assert!(!wt.path.exists());
    assert_eq!(swarm_git::rev_parse(&repo, "HEAD").await.unwrap(), main);
}

#[tokio::test]
async fn a_root_inside_the_repo_is_refused() {
    let tmp = Temp::new("inside");
    let repo = repo(&tmp.0).await;
    let trees = Worktrees::new(repo.join("inside")).unwrap();
    let err = trees.create(&repo, TaskId(1)).await.unwrap_err();
    assert!(matches!(err, GitError::OverlapsRepo { .. }), "{err}");
}

#[tokio::test]
async fn remove_does_not_follow_a_link() {
    let tmp = Temp::new("link");
    let repo = repo(&tmp.0).await;
    let victim = tmp.0.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("keep.txt"), "safe").unwrap();
    let link = tmp.0.join("link");
    make_dir_link(&victim, &link);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let fake = Worktree {
        repo: repo.clone(),
        path: link.clone(),
        branch: "swarm/t1".into(),
        task: TaskId(1),
    };
    let err = trees.remove(&fake).await.unwrap_err();
    assert!(matches!(err, GitError::RefusingLink(_)), "{err}");
    assert_eq!(
        std::fs::read_to_string(victim.join("keep.txt")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn a_missing_worktree_fails_without_a_long_retry() {
    let tmp = Temp::new("missing");
    let repo = repo(&tmp.0).await;
    let trees = Worktrees::new(tmp.0.join("wt"))
        .unwrap()
        .with_remove_retries(2, Duration::from_millis(1));
    let fake = Worktree {
        repo,
        path: tmp.0.join("no such tree"),
        branch: "swarm/t1".into(),
        task: TaskId(1),
    };
    let started = std::time::Instant::now();
    let err = trees.remove(&fake).await.unwrap_err();
    assert!(matches!(err, GitError::Command { .. }), "{err}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[cfg(windows)]
fn make_dir_link(target: &Path, link: &Path) {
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

/// Regression: two runs starting at once both wrote `core.longpaths` and one failed with
/// "could not lock config file .git/config: File exists".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worktrees_created_and_removed_at_the_same_time_all_succeed() {
    let tmp = Temp::new("concurrent");
    let repo = repo(&tmp.0).await;
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let creates: Vec<_> = (1..=6)
        .map(|n| {
            let (trees, repo) = (trees.clone(), repo.clone());
            tokio::spawn(async move { trees.create(&repo, TaskId(n)).await })
        })
        .collect();
    let mut made = Vec::new();
    for c in creates {
        made.push(c.await.unwrap().unwrap());
    }
    let removes: Vec<_> = made
        .into_iter()
        .map(|wt| {
            let trees = trees.clone();
            tokio::spawn(async move { trees.remove(&wt).await })
        })
        .collect();
    for r in removes {
        r.await.unwrap().unwrap();
    }
}
