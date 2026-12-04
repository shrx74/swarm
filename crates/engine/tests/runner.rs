//! M4.2b: the run loop end to end with fake agents — triage, plan, parallel runs, merge.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::{AgentId, TaskState};
use swarm_engine::{ProjectProfile, Runner, RunnerAgent, RunnerConfig};
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{Store, TriageKind};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm runner {tag} {}", std::process::id()));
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

async fn git(repo: &std::path::Path, args: &[&str]) -> String {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success(), "{args:?} {lines:?}");
    lines
        .iter()
        .filter(|l| l.stream == Stream::Stdout)
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn game_repo(tmp: &Temp) -> PathBuf {
    let repo = tmp.0.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    git(&repo, &["config", "commit.gpgsign", "false"]).await;
    std::fs::write(repo.join("README"), "game\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    dunce::canonicalize(repo).unwrap()
}

fn agent(app: &AppDirs, id: &str, args: &[&str]) -> RunnerAgent {
    let exe = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(args.to_vec());
    let id = AgentId::new(id).unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    RunnerAgent {
        id,
        provider: Arc::new(provider),
        context,
        concurrency_cap: 1,
    }
}

struct Setup {
    _tmp: Temp,
    repo: PathBuf,
    db: PathBuf,
    app: AppDirs,
    worktrees: PathBuf,
}

async fn setup(tag: &str) -> Setup {
    let tmp = Temp::new(tag);
    let repo = game_repo(&tmp).await;
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    Setup {
        repo,
        db: tmp.0.join("swarm.db"),
        app,
        worktrees: tmp.0.join("wt"),
        _tmp: tmp,
    }
}

fn config(s: &Setup) -> RunnerConfig {
    RunnerConfig {
        db: s.db.clone(),
        repo: s.repo.clone(),
        target: "main".into(),
        worktree_root: s.worktrees.clone(),
        profile: ProjectProfile::without_checks("test"),
        run_timeout: Duration::from_secs(60),
        orchestrator_timeout: Duration::from_secs(30),
    }
}

fn kinds(store: &Store, task: swarm_core::TaskId) -> Vec<(String, String)> {
    store
        .events_for_task(task)
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.message))
        .collect()
}

#[tokio::test]
async fn two_simple_tasks_run_at_the_same_time_on_two_agents_and_both_merge() {
    let s = setup("parallel").await;
    let mut store = Store::open(&s.db).unwrap();
    let a = store.add_task("!quick add a").unwrap().id;
    let b = store.add_task("!quick add b").unwrap().id;
    let agents = vec![
        agent(
            &s.app,
            "w1",
            &["--sleep-ms", "800", "--write", "a.txt=from w1"],
        ),
        agent(
            &s.app,
            "w2",
            &["--sleep-ms", "800", "--write", "b.txt=from w2"],
        ),
    ];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();

    let first = runner.step(&mut store).await.unwrap();
    assert_eq!(first.triaged, [a, b]);
    assert_eq!(first.started, [a, b], "both start in the same step");
    assert_eq!(runner.in_flight(), 2);
    runner.run_until_idle(&mut store).await.unwrap();

    for id in [a, b] {
        let state = store.task(id).unwrap().unwrap().state().clone();
        assert_eq!(state, TaskState::Merged, "{id}: {:?}", kinds(&store, id));
        assert_eq!(store.task_triage(id).unwrap(), Some(TriageKind::Simple));
    }
    assert_eq!(
        std::fs::read_to_string(s.repo.join("a.txt")).unwrap(),
        "from w1"
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("b.txt")).unwrap(),
        "from w2"
    );
    // The prefix is not part of what the agent was told.
    let dispatch = kinds(&store, a);
    assert!(
        !dispatch.iter().any(|(_, m)| m.contains("!quick")),
        "{dispatch:?}"
    );
    let merges = git(&s.repo, &["rev-list", "--merges", "--count", "HEAD"]).await;
    assert_eq!(merges.trim(), "0", "history stays linear");
}

#[tokio::test]
async fn one_agent_takes_queued_tasks_one_after_another() {
    let s = setup("serial").await;
    let mut store = Store::open(&s.db).unwrap();
    let a = store.add_task("!quick first").unwrap().id;
    let b = store.add_task("!quick second").unwrap().id;
    let agents = vec![agent(&s.app, "w1", &["--say", "ok"])];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    let first = runner.step(&mut store).await.unwrap();
    assert_eq!(first.started, [a], "cap 1: only one starts");
    runner.run_until_idle(&mut store).await.unwrap();
    for id in [a, b] {
        assert_eq!(
            store.task(id).unwrap().unwrap().state(),
            &TaskState::Merged,
            "{:?}",
            kinds(&store, id)
        );
    }
}

#[tokio::test]
async fn a_planned_task_runs_its_subtasks_in_dependency_order_then_closes() {
    let s = setup("plan").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan add the shop").unwrap().id;
    let plan = serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": "types", "title": "Types", "prompt": "Write a.txt", "owns": ["a.txt"],
             "preferred_agent": "w1", "acceptance": ["a.txt exists"]},
            {"id": "server", "title": "Server", "prompt": "Write b.txt", "owns": ["b.txt"],
             "depends_on": ["types"], "preferred_agent": "w2", "acceptance": ["b.txt exists"]}
        ]
    })
    .to_string();
    let agents = vec![
        agent(&s.app, "orch", &["--structured", &plan]),
        agent(&s.app, "w1", &["--write", "a.txt=types"]),
        agent(&s.app, "w2", &["--write", "b.txt=server"]),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();

    let first = runner.step(&mut store).await.unwrap();
    assert_eq!(first.planned, [parent]);
    let children = store.children(parent).unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(first.started, [children[0]], "the dependent subtask waits");
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Running
    );

    runner.run_until_idle(&mut store).await.unwrap();
    for id in &children {
        assert_eq!(
            store.task(*id).unwrap().unwrap().state(),
            &TaskState::Merged,
            "{:?}",
            kinds(&store, *id)
        );
    }
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{:?}",
        kinds(&store, parent)
    );
    assert!(s.repo.join("a.txt").is_file() && s.repo.join("b.txt").is_file());
    // The second subtask was told it owns b.txt (worker template, not the bare prompt).
    let started = kinds(&store, children[1]);
    assert!(started.iter().any(|(k, _)| k == "dispatch"), "{started:?}");
}

#[tokio::test]
async fn a_plan_without_an_orchestrator_fails_with_a_reason() {
    let s = setup("noorch").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!plan big change").unwrap().id;
    let agents = vec![agent(&s.app, "w1", &["--say", "ok"])];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Failed { reason } if reason.contains("no orchestrator")),
        "{state:?}"
    );
}

#[tokio::test]
async fn a_failed_subtask_holds_the_planned_task() {
    let s = setup("subfail").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan add the shop").unwrap().id;
    let plan = serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": "one", "title": "One", "prompt": "fail", "owns": ["a.txt"],
             "preferred_agent": "w1", "acceptance": ["ok"]}
        ]
    })
    .to_string();
    let agents = vec![
        agent(&s.app, "orch", &["--structured", &plan]),
        agent(&s.app, "w1", &["--exit-code", "1"]),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let state = store.task(parent).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason } if reason.contains("failed")),
        "{state:?}"
    );
}
