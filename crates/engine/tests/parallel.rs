//! M3.7: parallel scheduling end to end with fake agent processes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::{AgentId, TaskId, TaskState};
use swarm_engine::{ProjectProfile, Runner, RunnerAgent, RunnerConfig};
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{EventRecord, NewAgent, Store};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm parallel {tag} {}", std::process::id()));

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
    // The fake agent can write files but cannot create their parent directories.
    std::fs::create_dir_all(repo.join("src/a")).unwrap();
    std::fs::write(repo.join("src/a/base.luau"), "return true\n").unwrap();
    git(&repo, &["add", "."]).await;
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
        rate_limit_backoff: swarm_engine::DEFAULT_RATE_LIMIT_BACKOFF,
        max_retries: 2,
        simple_file_limit: 20,
        conflict_scan_every: swarm_engine::DEFAULT_CONFLICT_SCAN_EVERY,
    }
}

const SLEEP_MS: &str = "3000";

fn assert_merged(store: &Store, tasks: &[TaskId]) {
    for &id in tasks {
        assert_eq!(
            store.task(id).unwrap().unwrap().state(),
            &TaskState::Merged,
            "{id}: {:?}",
            store.events_for_task(id).unwrap()
        );
    }
}

fn run_events(store: &Store, tasks: &[TaskId]) -> Vec<EventRecord> {
    let mut events: Vec<_> = tasks
        .iter()
        .flat_map(|&id| store.events_for_task(id).unwrap())
        .filter(|event| matches!(event.kind.as_str(), "dispatch" | "finished"))
        .collect();
    // Row IDs order events across tasks even when timestamps share a millisecond.
    events.sort_unstable_by_key(|event| event.id);
    events
}

fn assert_peak_runs(store: &Store, tasks: &[TaskId], expected: usize) {
    let events = run_events(store, tasks);
    assert_eq!(events.len(), 2 * tasks.len(), "{events:?}");
    let mut seen = HashSet::new();
    let mut active = HashSet::new();
    let mut peak = 0;
    for event in &events {
        let run = (event.task_id.unwrap(), event.agent_id.as_ref().unwrap());
        if event.kind == "dispatch" {
            assert!(seen.insert(run.0), "duplicate dispatch: {events:?}");
            active.insert(run);
            peak = peak.max(active.len());
        } else {
            assert!(active.remove(&run), "finish without dispatch: {events:?}");
        }
    }
    assert!(active.is_empty(), "unfinished runs: {events:?}");
    assert_eq!(peak, expected, "{events:?}");
}

#[tokio::test]
async fn four_quick_tasks_share_three_agents_and_clean_up_after_linear_merges() {
    let s = setup("three agents").await;
    let mut store = Store::open(&s.db).unwrap();
    let tasks = ["!quick one", "!quick two", "!quick three", "!quick four"]
        .map(|prompt| store.add_task(prompt).unwrap().id);
    let agents = ["a", "b", "c"].map(|id| {
        agent(
            &s.app,
            id,
            &["--sleep-ms", SLEEP_MS, "--write", &format!("{id}.txt={id}")],
        )
    });
    let mut runner =
        Runner::new(config(&s), agents.into(), None, CancellationToken::new()).unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    assert_merged(&store, &tasks);
    assert_peak_runs(&store, &tasks, 3);
    // A worker's second run can repeat its own edit.
    for id in ["a", "b", "c"] {
        assert_eq!(
            std::fs::read_to_string(s.repo.join(format!("{id}.txt"))).unwrap(),
            id
        );
    }
    assert_eq!(
        git(&s.repo, &["rev-list", "--count", "--merges", "main"]).await,
        "0"
    );
    let worktrees = git(&s.repo, &["worktree", "list", "--porcelain"]).await;
    assert_eq!(
        worktrees
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count(),
        1,
        "{worktrees}"
    );
    assert!(std::fs::read_dir(&s.worktrees).unwrap().next().is_none());
    assert!(
        git(&s.repo, &["branch", "--list", "swarm/*"])
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn one_agent_with_cap_two_runs_two_tasks_together() {
    let s = setup("cap two").await;
    let mut store = Store::open(&s.db).unwrap();
    let tasks = ["!quick first", "!quick second"].map(|prompt| store.add_task(prompt).unwrap().id);
    let mut worker = agent(&s.app, "worker", &["--sleep-ms", SLEEP_MS]);
    worker.concurrency_cap = 2;
    let mut runner = Runner::new(config(&s), vec![worker], None, CancellationToken::new()).unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    assert_merged(&store, &tasks);
    assert_peak_runs(&store, &tasks, 2);
}

fn planner(
    s: &Setup,
    path_worker: &str,
    owns: &str,
    studio_worker: &str,
    scene: &str,
) -> RunnerAgent {
    let plan = serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": path_worker, "title": path_worker, "prompt": "Write the assigned file",
             "owns": [owns], "preferred_agent": path_worker, "acceptance": ["File exists"]},
            {"id": studio_worker, "title": studio_worker, "prompt": "Write the scene",
             "owns": [scene], "resources": ["studio"], "preferred_agent": studio_worker,
             "acceptance": ["Scene exists"]}
        ]
    })
    .to_string();
    // Plans every task; passes every review (the runner reviews planned subtasks before merge).
    agent(
        &s.app,
        "planner",
        &[
            "--structured",
            &plan,
            "--structured-if",
            r#"reviewing a completed subtask={"verdict":"pass","reasons":[]}"#,
        ],
    )
}

#[tokio::test]
async fn planned_tasks_serialize_overlapping_paths_and_shared_studio() {
    let s = setup("planned locks").await;
    let mut store = Store::open(&s.db).unwrap();
    let first = store.add_task("!plan first change").unwrap().id;
    let first_planner = planner(
        &s,
        "path-first",
        "src/a/**",
        "studio-first",
        "src/scene-one.luau",
    );
    let planner_id = first_planner.id.clone();
    // Persist the first plan with its preferred workers absent so children from
    // both plans compete in the same lock manager during the second pass.
    Runner::new(
        config(&s),
        vec![first_planner],
        Some(planner_id.clone()),
        CancellationToken::new(),
    )
    .unwrap()
    .run_until_idle(&mut store)
    .await
    .unwrap();
    let first_children = store.children(first).unwrap();
    assert_eq!(first_children.len(), 2);
    assert!(run_events(&store, &first_children).is_empty());

    let second = store.add_task("!plan second change").unwrap().id;
    let mut agents = vec![planner(
        &s,
        "path-second",
        "src/a/x.luau",
        "studio-second",
        "src/scene-two.luau",
    )];
    for (id, edit) in [
        ("path-first", "src/a/y.luau=return 1"),
        ("studio-first", "src/scene-one.luau=return 1"),
        ("path-second", "src/a/x.luau=return 2"),
        ("studio-second", "src/scene-two.luau=return 2"),
    ] {
        agents.push(agent(
            &s.app,
            id,
            &["--write", edit, "--sleep-ms", SLEEP_MS],
        ));
    }
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(planner_id),
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    assert_merged(&store, &[first, second]);
    let second_children = store.children(second).unwrap();
    assert_eq!(second_children.len(), 2);
    assert_merged(&store, &first_children);
    assert_merged(&store, &second_children);
    for ((&a, &b), reason) in first_children.iter().zip(&second_children).zip([
        "path glob \"src/a/x.luau\" overlaps with \"src/a/**\"",
        "resource \"studio\" is already held",
    ]) {
        assert_peak_runs(&store, &[a, b], 1);
        let events = store.events_for_task(b).unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.kind == "wait" && event.message.contains(reason)),
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn rate_limited_agent_requeues_its_task_and_gets_no_more_work() {
    let s = setup("failover").await;
    let mut store = Store::open(&s.db).unwrap();
    let [first, second, third] = ["!quick retry", "!quick other work", "!quick later work"]
        .map(|prompt| store.add_task(prompt).unwrap().id);
    let limited = agent(&s.app, "a-limited", &["--rate-limit"]);
    let healthy = agent(&s.app, "b-healthy", &["--sleep-ms", SLEEP_MS]);
    for worker in [&limited, &healthy] {
        store
            .add_agent(NewAgent::new(worker.id.clone(), worker.provider.kind()))
            .unwrap();
    }
    let mut runner = Runner::new(
        config(&s),
        vec![limited.clone(), healthy.clone()],
        None,
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    assert_merged(&store, &[first, second, third]);
    let events = store.events_for_task(first).unwrap();
    assert!(
        events.iter().any(|event| {
            event.kind == "rate_limit" && event.agent_id.as_ref() == Some(&limited.id)
        }),
        "{events:?}"
    );
    let attempts: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.kind.as_str(), "dispatch" | "finished" | "requeue"))
        .map(|event| (event.kind.as_str(), event.agent_id.as_ref().unwrap()))
        .collect();
    assert_eq!(
        attempts,
        [
            ("dispatch", &limited.id),
            ("finished", &limited.id),
            ("requeue", &limited.id),
            ("dispatch", &healthy.id),
            ("finished", &healthy.id),
        ]
    );
    for id in [second, third] {
        let events = run_events(&store, &[id]);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            events
                .iter()
                .all(|event| event.agent_id.as_ref() == Some(&healthy.id)),
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn cancelling_the_runner_stops_both_active_runs() {
    let s = setup("cancel").await;
    let mut store = Store::open(&s.db).unwrap();
    let tasks = ["!quick first", "!quick second"].map(|prompt| store.add_task(prompt).unwrap().id);
    let agents = ["a", "b"].map(|id| {
        agent(
            &s.app,
            id,
            &["--write", "started=yes", "--sleep-ms", "60000"],
        )
    });
    let cancel = CancellationToken::new();
    let mut runner = Runner::new(config(&s), agents.into(), None, cancel.clone()).unwrap();
    runner.step(&mut store).await.unwrap();

    // The fake process writes this marker after dispatch and before sleeping.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !tasks.iter().all(|&id| {
            store
                .task_run(id)
                .unwrap()
                .is_some_and(|run| run.worktree.join("started").is_file())
        }) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both fake processes should start before cancellation");
    cancel.cancel();
    runner.run_until_idle(&mut store).await.unwrap();

    assert_eq!(runner.in_flight(), 0);
    for id in tasks {
        let record = store.task(id).unwrap().unwrap();
        let events = run_events(&store, &[id]);
        assert!(
            matches!(record.state(), TaskState::Failed { .. } | TaskState::Queued),
            "{record:?}: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == "finished" && event.message.starts_with("cancelled")),
            "{events:?}"
        );
    }
}
