//! M2.4 / M2.5: dispatch, ownership on the real diff, Swarm commit.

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
use swarm_store::{Store, UsageRecord};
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

async fn game_repo(tmp: &Temp) -> PathBuf {
    let repo = tmp.0.join("game repo");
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
        &[],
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
    let repo = game_repo(&tmp).await;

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
        "--usage",
        "123,45",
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
        &[],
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
    assert!(kinds.contains(&"diff"), "{kinds:?}");
    assert!(kinds.contains(&"commit"), "{kinds:?}");
    assert!(
        events
            .iter()
            .any(|e| e.kind == "usage" && e.message.contains("recorded"))
    );
    assert_eq!(
        store.usage_for_task(first.id).unwrap(),
        [UsageRecord {
            input_tokens: Some(123),
            output_tokens: Some(45),
            ..UsageRecord::default()
        }]
    );
    assert_eq!(store.agent_usage_totals(&id).unwrap().runs, 1);
    assert!(
        events
            .iter()
            .any(|e| e.kind == "finished" && e.message.contains("fix the button")),
        "{events:?}"
    );
    // Swarm made the commit; the worktree is clean.
    git(&wt.path, &["diff", "--quiet", "HEAD"]).await;
    assert_eq!(
        store.task(second.id).unwrap().unwrap().state(),
        &TaskState::Queued
    );
    assert!(store.task_run(second.id).unwrap().is_none());
}

#[tokio::test]
async fn a_failed_run_keeps_the_worktree_and_marks_the_task_failed() {
    let tmp = Temp::new("fail");
    let repo = game_repo(&tmp).await;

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
        &[],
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

#[tokio::test]
async fn stray_files_hold_the_task_and_swarm_does_not_commit() {
    let tmp = Temp::new("stray");
    let repo = game_repo(&tmp).await;

    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("edit server only").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned())
        .with_args(["--write", "note.txt=oops"]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let owns = vec!["src/server/**".to_owned()];

    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        &owns,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(done.task, task.id);
    match &done.state {
        TaskState::Held { reason } => assert!(reason.contains("note.txt"), "{reason}"),
        other => panic!("expected held, got {other:?}"),
    }
    let wt = done.worktree.unwrap();
    assert!(wt.path.join("note.txt").is_file());
    // Uncommitted: Swarm did not commit a stray edit (still dirty / untracked).
    let dirty = swarm_git::changed_paths(&wt.path).await.unwrap();
    assert!(
        dirty.iter().any(|p| p == "note.txt"),
        "stray file should still be uncommitted: {dirty:?}"
    );
    let events = store.events_for_task(task.id).unwrap();
    assert!(events.iter().any(|e| e.kind == "ownership"), "{events:?}");
    assert!(!events.iter().any(|e| e.kind == "commit"), "{events:?}");
}

#[tokio::test]
async fn in_owns_files_are_committed_by_swarm() {
    let tmp = Temp::new("owns");
    let repo = game_repo(&tmp).await;
    std::fs::create_dir_all(repo.join("src").join("server")).unwrap();
    std::fs::write(repo.join("src").join("server").join("keep.txt"), "x\n").unwrap();
    git(&repo, &["add", "src"]).await;
    git(&repo, &["commit", "-m", "seed"]).await;

    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("edit server").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned())
        .with_args(["--write", "src/server/Shop.luau=ok"]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let owns = vec!["src/server/**".to_owned()];

    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        &owns,
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(done.task, task.id);
    assert_eq!(done.state, TaskState::Reviewing);
    let wt = done.worktree.unwrap();
    assert!(
        wt.path
            .join("src")
            .join("server")
            .join("Shop.luau")
            .is_file()
    );
    git(&wt.path, &["diff", "--quiet", "HEAD"]).await;
    let log = process::run_collect(
        ProcessSpec::new("git", Duration::from_secs(30))
            .cwd(&wt.path)
            .args(["log", "-1", "--pretty=%s"]),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let subject: String = log
        .1
        .iter()
        .filter(|l| l.stream == swarm_platform::process::Stream::Stdout)
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(subject.contains("swarm:"), "{subject}");
}

async fn repo_with_commit(tmp: &Temp) -> PathBuf {
    game_repo(tmp).await
}

/// A fake agent that prints, writes a marker, then sleeps a minute.
fn sleeper(tmp: &Temp) -> (FakeProvider, AgentId, AgentContext) {
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args([
        "--say",
        "halfway there",
        "--stderr",
        "still thinking",
        "--write",
        "started=yes",
        "--sleep-ms",
        "60000",
    ]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    (provider, id, context)
}

fn failed_reason(state: &TaskState) -> &str {
    match state {
        TaskState::Failed { reason } => reason,
        other => panic!("expected failed, got {other:?}"),
    }
}

#[tokio::test]
async fn a_run_past_its_deadline_is_killed_and_keeps_its_output() {
    let tmp = Temp::new("deadline");
    let repo = repo_with_commit(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("take forever").unwrap();
    let (provider, id, context) = sleeper(&tmp);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let started = std::time::Instant::now();
    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        &[],
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert!(started.elapsed() < Duration::from_secs(30), "not killed");
    assert_eq!(failed_reason(&done.state), "timed out");
    let output = store.task_output(task.id).unwrap().unwrap();
    assert!(output.contains("halfway there"), "{output}");
    assert!(output.contains("still thinking"), "{output}");
    assert!(
        !trees
            .is_locked(done.worktree.as_ref().unwrap())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn cancelling_the_token_kills_the_run() {
    let tmp = Temp::new("token");
    let repo = repo_with_commit(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("stop me").unwrap();
    let (provider, id, context) = sleeper(&tmp);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let registry = swarm_engine::CancelRegistry::new();
    let handle = registry.register(task.id, &CancellationToken::new());
    let marker = trees.root().join(format!("t{}", task.id.0)).join("started");
    {
        let registry = registry.clone();
        let task = task.id;
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !marker.is_file() {
                assert!(std::time::Instant::now() < deadline, "agent never started");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(registry.cancel(task));
        });
    }

    let started = std::time::Instant::now();
    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        &[],
        Duration::from_secs(120),
        handle.token(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(handle);

    assert!(started.elapsed() < Duration::from_secs(30), "not killed");
    assert_eq!(failed_reason(&done.state), "cancelled");
    assert!(!registry.is_running(task.id));
    let output = store.task_output(task.id).unwrap().unwrap();
    assert!(
        output.contains("halfway there") || output.contains("still thinking"),
        "{output}"
    );
}

#[tokio::test]
async fn a_cancel_request_from_another_process_kills_the_run() {
    let tmp = Temp::new("request");
    let repo = repo_with_commit(&tmp).await;
    let db = tmp.0.join("swarm.db");
    let mut store = Store::open(&db).unwrap();
    let task = store.add_task("stop me later").unwrap();
    let (provider, id, context) = sleeper(&tmp);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let marker = trees.root().join(format!("t{}", task.id.0)).join("started");
    let other = Store::open(&db).unwrap();
    let asker = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !marker.is_file() {
            assert!(std::time::Instant::now() < deadline, "agent never started");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(other.request_cancel(task.id).unwrap());
    });

    let started = std::time::Instant::now();
    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        &repo,
        &[],
        Duration::from_secs(120),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    asker.await.unwrap();

    assert!(started.elapsed() < Duration::from_secs(30), "not killed");
    assert_eq!(failed_reason(&done.state), "cancelled");
    let output = store.task_output(task.id).unwrap().unwrap();
    assert!(output.contains("halfway there"), "{output}");
    let events = store.events_for_task(task.id).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "cancel" && e.message.contains("process tree killed")),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_successful_run_with_invalid_usage_keeps_its_state_and_no_failure_output() {
    let tmp = Temp::new("ok output");
    let repo = repo_with_commit(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("quick").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args([
        "--say",
        "ok",
        "--usage",
        "9223372036854775808,0",
    ]);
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
        &repo,
        &[],
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(done.state, TaskState::Reviewing);
    assert_eq!(store.task_output(task.id).unwrap(), None);
    assert!(store.usage_for_task(task.id).unwrap().is_empty());
    let runs = store.runs_for_task(task.id).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].tier, Some(swarm_core::EffortTier::Standard));
    assert!(
        store
            .events_for_task(task.id)
            .unwrap()
            .iter()
            .any(|e| { e.kind == "warning" && e.message.contains("could not record usage") })
    );
}
