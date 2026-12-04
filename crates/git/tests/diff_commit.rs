//! M2.5: changed paths and Swarm-authored commits.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_git::{
    CommitOutcome, GitError, MergePreview, branch_changed_paths, branch_diff, changed_paths,
    commit_all, preview_merge,
};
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

#[tokio::test]
async fn previews_clean_and_conflicting_branches_without_touching_checkout() {
    let tmp = Temp::new("preview");
    let repo = &tmp.0;
    let file = if cfg!(windows) {
        "shared asset.luau"
    } else {
        "shared asset\r\n.luau"
    };
    git(repo, &["init", "-b", "main"]).await;
    git(repo, &["config", "user.email", "test@example.com"]).await;
    git(repo, &["config", "user.name", "Test"]).await;
    git(repo, &["config", "commit.gpgsign", "false"]).await;
    std::fs::write(repo.join(file), "original\n").unwrap();
    git(repo, &["add", "--", file]).await;
    git(repo, &["commit", "-m", "base"]).await;
    git(repo, &["switch", "-c", "other"]).await;
    std::fs::write(repo.join(file), "from other\n").unwrap();
    git(repo, &["commit", "-am", "other side"]).await;
    git(repo, &["switch", "main"]).await;

    let clean = preview_merge(repo, "main", "other").await.unwrap();
    assert_eq!(clean, preview_merge(repo, "other", "other").await.unwrap());
    assert!(matches!(clean, MergePreview::Clean { .. }));

    std::fs::write(repo.join(file), "from main\n").unwrap();
    git(repo, &["commit", "-am", "main side"]).await;
    std::fs::write(repo.join(file), "staged\n").unwrap();
    git(repo, &["add", "--", file]).await;
    std::fs::write(repo.join(file), "unstaged\n").unwrap();
    let index_path = repo.join(".git").join("index");
    let index_before = std::fs::read(&index_path).unwrap();
    assert_eq!(
        preview_merge(repo, "main", "other").await.unwrap(),
        MergePreview::Conflicts {
            paths: vec![file.into()]
        }
    );
    assert_eq!(std::fs::read(&index_path).unwrap(), index_before);
    assert_eq!(
        std::fs::read_to_string(repo.join(file)).unwrap(),
        "unstaged\n"
    );

    git(repo, &["branch", "-D", "other"]).await;
    assert!(matches!(
        preview_merge(repo, "main", "other").await,
        Err(GitError::Command { .. })
    ));
}

#[tokio::test]
async fn swarm_scratch_files_are_never_listed_or_committed() {
    let tmp = Temp::new("scratch");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(repo.join("README"), "one\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;

    for file in swarm_git::SWARM_SCRATCH_FILES {
        std::fs::write(repo.join(file), "scratch\n").unwrap();
    }
    assert!(changed_paths(&repo).await.unwrap().is_empty());
    assert!(matches!(
        commit_all(&repo, "swarm: t1").await.unwrap(),
        CommitOutcome::Empty
    ));

    // A nested preview belongs to Swarm. A nested check output belongs to the agent.
    let nested_preview = repo.join("sub/.swarm-preview.project.json");
    std::fs::write(&nested_preview, "scratch\n").unwrap();
    std::fs::write(repo.join("sub").join(".swarm-check.rbxl"), "agent\n").unwrap();
    std::fs::write(repo.join("real.luau"), "x\n").unwrap();
    let paths = changed_paths(&repo).await.unwrap();
    assert_eq!(paths, ["real.luau", "sub/.swarm-check.rbxl"], "{paths:?}");
    assert!(matches!(
        commit_all(&repo, "swarm: t2").await.unwrap(),
        CommitOutcome::Committed { .. }
    ));
    for file in swarm_git::SWARM_SCRATCH_FILES {
        assert!(repo.join(file).is_file(), "scratch file kept on disk");
    }
    assert!(nested_preview.is_file());
    let (outcome, tracked) = process::run_collect(
        ProcessSpec::new("git", Duration::from_secs(30))
            .cwd(&repo)
            .args(["ls-files", "sub/.swarm-preview.project.json"]),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(outcome.success(), "{tracked:?}");
    assert!(
        tracked
            .iter()
            .all(|line| line.stream != process::Stream::Stdout)
    );
}

#[tokio::test]
async fn branch_diff_shows_only_the_branch_work_since_it_left_main() {
    let tmp = Temp::new("branchdiff");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(
        repo.join("README"),
        "one
",
    )
    .unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    git(&repo, &["checkout", "-b", "work"]).await;
    std::fs::write(
        repo.join("shop.luau"),
        "return 1
",
    )
    .unwrap();
    std::fs::write(repo.join(".swarm-check.rbxl"), "scratch").unwrap();
    commit_all(&repo, "work").await.unwrap();
    // main moving on its own is not part of the branch's diff.
    git(&repo, &["checkout", "main"]).await;
    std::fs::write(
        repo.join("other.txt"),
        "main only
",
    )
    .unwrap();
    git(&repo, &["add", "other.txt"]).await;
    git(&repo, &["commit", "-m", "main"]).await;
    git(&repo, &["checkout", "work"]).await;

    let repo = dunce::canonicalize(&repo).unwrap();
    let diff = branch_diff(&repo, "main").await.unwrap();
    assert!(
        diff.contains("shop.luau") && diff.contains("+return 1"),
        "{diff}"
    );
    assert!(!diff.contains("other.txt"), "{diff}");
    assert!(!diff.contains(".swarm-check.rbxl"), "{diff}");
    assert!(
        branch_diff(std::path::Path::new("relative"), "main")
            .await
            .is_err()
    );
    assert_eq!(
        branch_changed_paths(&repo, "main").await.unwrap(),
        ["shop.luau"]
    );
}
