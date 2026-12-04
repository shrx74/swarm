//! M2.9: one task end to end with `fake-agent`: submit → run → checks → merge.
//!
//! Drives the same `swarm-cli` command functions `main` calls, with a fake provider factory.
//! No real subscription is used.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use swarm_cli::agent::{self, AddOptions};
use swarm_cli::task::{self, MergeOptions};
use swarm_cli::{Cli, ProviderFactory};
use swarm_core::{AgentId, ProviderKind, TaskState};
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Setup {
    base: PathBuf,
    repo: PathBuf,
    worktrees: PathBuf,
    cli: Cli,
    agent: AgentId,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

async fn git(repo: &Path, args: &[&str]) -> String {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    let out = lines
        .iter()
        .filter(|l| l.stream == Stream::Stdout)
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(outcome.success(), "git {args:?}: {lines:?}");
    out
}

/// A game repo, one logged-in fake agent. Run `n` of the agent writes `task<n>.txt`.
async fn setup(tag: &str) -> Setup {
    let base = std::env::temp_dir().join(format!("swarm e2e {tag} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    git(&repo, &["config", "commit.gpgsign", "false"]).await;
    std::fs::write(repo.join("README"), "game\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    let repo = dunce::canonicalize(repo).unwrap();

    let exe = swarm_testkit::fake_agent_exe()
        .expect("fake-agent is not built; run `cargo test --workspace`")
        .to_string_lossy()
        .into_owned();
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&runs);
    let factory: ProviderFactory = Arc::new(move |kind, _model| {
        let n = runs.fetch_add(1, Ordering::SeqCst);
        let mut fake = FakeProvider::new(exe.clone()).with_args([
            "--say".to_owned(),
            "done".to_owned(),
            "--write".to_owned(),
            format!("task{n}.txt=work {n}"),
        ]);
        fake.kind = kind;
        Box::new(fake)
    });
    let app = AppDirs::new(base.join("Project Swarm"), &base.join("pretend temp")).unwrap();
    let mut cli = Cli::open(app, factory).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    agent::add(
        &mut cli,
        AddOptions {
            id: id.clone(),
            provider: ProviderKind::Claude,
            name: None,
            concurrency_cap: 1,
            model: None,
            orchestrator: true,
        },
        &mut Vec::new(),
    )
    .unwrap();
    // fake-agent reports "logged in" when this marker is in its profile.
    let profile = cli.app.ensure_profile(&id, ProviderKind::Claude).unwrap();
    std::fs::write(profile.dir.join("logged-in"), "yes").unwrap();
    // `agent add` built an adapter too; number the runs from here.
    counter.store(0, Ordering::SeqCst);

    Setup {
        worktrees: base.join("wt"),
        base,
        repo,
        cli,
        agent: id,
    }
}

fn write_profile(s: &Setup, checks: &str) -> PathBuf {
    let path = s.base.join("profile.toml");
    std::fs::write(&path, format!("version = 1\nname = 'e2e'\n{checks}")).unwrap();
    path
}

async fn run(s: &mut Setup) {
    let mut out = Vec::new();
    let (agent, repo, root) = (s.agent.clone(), s.repo.clone(), s.worktrees.clone());
    task::run_one(
        &mut s.cli,
        &agent,
        &repo,
        &root,
        Duration::from_secs(60),
        &mut out,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn two_tasks_submit_run_check_merge() {
    let mut s = setup("ok").await;
    let first = task::submit(&s.cli, "add task0", &mut Vec::new()).unwrap();
    let second = task::submit(&s.cli, "add task1", &mut Vec::new()).unwrap();

    // Both run before either merges, so the second must rebase onto the first.
    run(&mut s).await;
    run(&mut s).await;
    for id in [first.id, second.id] {
        assert_eq!(
            s.cli.store.task(id).unwrap().unwrap().state(),
            &TaskState::Reviewing
        );
    }

    // The check passes only in a tree that has the first task's file.
    let profile = write_profile(
        &s,
        "[[checks]]\nprogram = 'git'\nargs = ['ls-files', '--error-unmatch', 'task0.txt']\n",
    );
    let (repo, root) = (s.repo.clone(), s.worktrees.clone());
    let opts = MergeOptions {
        repo: &repo,
        target: "main",
        profile: Some(&profile),
        worktree_root: &root,
    };
    for id in [first.id, second.id] {
        let mut out = Vec::new();
        let state = task::merge(&mut s.cli, id, &opts, &mut out).await.unwrap();
        assert_eq!(
            state,
            TaskState::Merged,
            "{}",
            String::from_utf8_lossy(&out)
        );
        assert!(String::from_utf8_lossy(&out).contains("merged into main"));
    }

    assert_eq!(
        std::fs::read_to_string(s.repo.join("task0.txt")).unwrap(),
        "work 0"
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("task1.txt")).unwrap(),
        "work 1"
    );
    let merges = git(&s.repo, &["rev-list", "--merges", "--count", "HEAD"]).await;
    assert_eq!(merges.trim(), "0", "history stays linear");
    let commits = git(&s.repo, &["rev-list", "--count", "HEAD"]).await;
    assert_eq!(commits.trim(), "3", "init + one Swarm commit per task");
    let branches = git(&s.repo, &["branch", "--list", "swarm/*"]).await;
    assert!(
        branches.trim().is_empty(),
        "task branches deleted: {branches}"
    );
    let left = std::fs::read_dir(&s.worktrees).unwrap().count();
    assert_eq!(left, 0, "worktrees removed");

    // Every step is in the event log.
    let kinds: Vec<_> = s
        .cli
        .store
        .events_for_task(second.id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    for want in [
        "dispatch", "worktree", "lock", "finished", "diff", "commit", "rebase", "checks", "merge",
    ] {
        assert!(kinds.iter().any(|k| k == want), "missing {want}: {kinds:?}");
    }
}

#[tokio::test]
async fn failing_checks_leave_main_untouched_and_explain_why() {
    let mut s = setup("fail").await;
    let t = task::submit(&s.cli, "add task0", &mut Vec::new()).unwrap();
    run(&mut s).await;
    let before = git(&s.repo, &["rev-parse", "HEAD"]).await;

    let profile = write_profile(
        &s,
        "[[checks]]\nprogram = 'git'\nargs = ['ls-files', '--error-unmatch', 'not-there.luau']\n",
    );
    let (repo, root) = (s.repo.clone(), s.worktrees.clone());
    let opts = MergeOptions {
        repo: &repo,
        target: "main",
        profile: Some(&profile),
        worktree_root: &root,
    };
    let mut out = Vec::new();
    let err = task::merge(&mut s.cli, t.id, &opts, &mut out)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not merged"), "{err}");
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains("failed: check failed: git ls-files"),
        "{text}"
    );

    assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]).await, before);
    assert!(!s.repo.join("task0.txt").exists());

    let mut listed = Vec::new();
    task::list(&s.cli, true, &mut listed).unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&listed).unwrap();
    assert_eq!(rows[0]["state"], "failed");
    assert!(
        rows[0]["last_output"]
            .as_str()
            .unwrap_or_default()
            .contains("not-there.luau"),
        "{rows}"
    );
}

#[tokio::test]
async fn merging_without_a_profile_says_no_checks_ran() {
    let mut s = setup("noprofile").await;
    let t = task::submit(&s.cli, "add task0", &mut Vec::new()).unwrap();
    run(&mut s).await;
    let (repo, root) = (s.repo.clone(), s.worktrees.clone());
    let opts = MergeOptions {
        repo: &repo,
        target: "main",
        profile: None,
        worktree_root: &root,
    };
    let mut out = Vec::new();
    let state = task::merge(&mut s.cli, t.id, &opts, &mut out)
        .await
        .unwrap();
    assert_eq!(state, TaskState::Merged);
    assert!(String::from_utf8_lossy(&out).contains("without project checks"));
    assert!(s.repo.join("task0.txt").is_file());
}

#[tokio::test]
async fn a_rate_limited_agent_is_refused_until_its_limit_resets() {
    let mut s = setup("limited").await;
    task::submit(&s.cli, "add task0", &mut Vec::new()).unwrap();
    let now = swarm_core::Timestamp::now();
    s.cli
        .store
        .record_rate_limit(&s.agent, None, now, swarm_store::Backoff::default())
        .unwrap();
    let (agent, repo, root) = (s.agent.clone(), s.repo.clone(), s.worktrees.clone());
    let err = task::run_one(
        &mut s.cli,
        &agent,
        &repo,
        &root,
        Duration::from_secs(60),
        &mut Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("usage limit"), "{err}");
    // The task was not touched.
    let rows = s.cli.store.tasks().unwrap();
    assert_eq!(rows[0].state(), &TaskState::Queued);
}

#[tokio::test]
async fn run_works_through_the_whole_inbox_and_merges() {
    let mut s = setup("run").await;
    let first = task::submit(&s.cli, "!quick add task0", &mut Vec::new()).unwrap();
    let second = task::submit(&s.cli, "!quick add task1", &mut Vec::new()).unwrap();
    let (repo, root) = (s.repo.clone(), s.worktrees.clone());
    let opts = swarm_cli::run::RunOptions {
        repo: &repo,
        target: "main",
        profile: None,
        worktree_root: &root,
        run_timeout: Duration::from_secs(60),
        orchestrator_timeout: Duration::from_secs(30),
    };
    let mut out = Vec::new();
    swarm_cli::run::run(&mut s.cli, &opts, CancellationToken::new(), &mut out)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out);
    for id in [first.id, second.id] {
        assert_eq!(
            s.cli.store.task(id).unwrap().unwrap().state(),
            &TaskState::Merged,
            "{text}"
        );
    }
    assert!(text.contains("Done: 2 merged."), "{text}");
    // `run` builds one adapter per agent, so both runs of the one fake agent write task0.txt.
    assert!(s.repo.join("task0.txt").is_file());
}
