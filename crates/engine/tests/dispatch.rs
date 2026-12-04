//! M2.4: one queued task, one idle agent, prompt on stdin, events in the log.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_core::{AgentId, TaskId, TaskState};
use swarm_engine::{IdleAgent, dispatch_one};
use swarm_git::Worktrees;
use swarm_platform::process::{self, ProcessSpec};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::Store;
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm dispatch {tag} {}", std::process::id()));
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
async fn an_empty_inbox_does_not_start_the_agent() {
    let tmp = Temp::new("empty");
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned());
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &Worktrees::new(tmp.0.join("wt")).unwrap(),
        &tmp.0,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(done.is_none());
}

#[tokio::test]
async fn dispatch_runs_in_a_worktree_and_logs_the_prompt() {
    let tmp = Temp::new("run");
    let repo = tmp.0.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(repo.join("README"), "hello\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;

    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let first = store.add_task("fix the button").unwrap();
    let second = store.add_task("fix the models").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().to_string()).with_args([
        "--echo-prompt",
        "--say",
        "working",
        "--write",
        "note.txt=hello",
    ]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(done.task, first.id);
    assert_eq!(done.state, TaskState::Reviewing);
    let wt = done.worktree.unwrap();
    assert!(wt.path.join("note.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(wt.path.join("note.txt")).unwrap(),
        "hello"
    );
    assert!(!trees.is_locked(&wt).await.unwrap());
    let run = store.task_run(first.id).unwrap().unwrap();
    assert_eq!(run.agent, id);
    assert_eq!(run.branch, format!("swarm/{}", TaskId(first.id.0)));
    assert!(run.session_id.is_some());

    let events = store.events_for_task(first.id).unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
    assert!(kinds.contains(&"dispatch"), "{kinds:?}");
    assert!(kinds.contains(&"lock"), "{kinds:?}");
    assert!(kinds.contains(&"text"), "{kinds:?}");
    assert!(kinds.contains(&"tool"), "{kinds:?}");
    assert!(kinds.contains(&"unlock"), "{kinds:?}");
    assert!(
        events
            .iter()
            .any(|e| e.kind == "finished" && e.message.contains("fix the button")),
        "{events:?}"
    );
    // The second task was not started.
    assert_eq!(
        store.task(second.id).unwrap().unwrap().state(),
        &TaskState::Queued
    );
    assert!(store.task_run(second.id).unwrap().is_none());
}

#[tokio::test]
async fn a_failed_run_keeps_the_worktree_and_marks_the_task_failed() {
    let tmp = Temp::new("fail");
    let repo = tmp.0.join("game");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    std::fs::write(repo.join("README"), "hello\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;

    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("break it").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args([
        "--exit-code",
        "1",
        "--write",
        "note.txt=kept",
    ]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(done.task, task.id);
    assert!(matches!(done.state, TaskState::Failed { .. }));
    let wt = done.worktree.unwrap();
    assert!(wt.path.join("note.txt").is_file());
    assert!(!trees.is_locked(&wt).await.unwrap());
    assert!(wt.path.exists());
}
