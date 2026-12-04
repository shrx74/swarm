//! Worker rate-limit scheduling, backoff and recovery with the fake CLI.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use swarm_core::{AgentId, ProviderKind, TaskId, TaskState, Timestamp, parse_plan};
use swarm_engine::{IdleAgent, ProjectProfile, Runner, RunnerAgent, RunnerConfig, dispatch_one};
use swarm_git::Worktrees;
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{Backoff, NewAgent, RunOutcome, RunRole, Store};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("swarm ratelimit {tag} {}", std::process::id()));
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

async fn git(repo: &Path, args: &[&str]) -> String {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome.success(), "git {args:?}: {lines:?}");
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
    std::fs::write(repo.join("README"), "hello\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    repo
}

struct Agent {
    id: AgentId,
    provider: FakeProvider,
    context: AgentContext,
}

impl Agent {
    fn runner_agent(&self) -> RunnerAgent {
        RunnerAgent {
            id: self.id.clone(),
            provider: Arc::new(self.provider.clone()),
            context: self.context.clone(),
            concurrency_cap: 1,
        }
    }
}

fn agent(tmp: &Temp, store: &Store, name: &str, args: &[&str]) -> Agent {
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(args.to_vec());
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new(name).unwrap();
    store
        .add_agent(NewAgent::new(id.clone(), ProviderKind::Claude))
        .unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    Agent {
        id,
        provider,
        context,
    }
}

async fn dispatch(
    store: &mut Store,
    a: &Agent,
    trees: &Worktrees,
    repo: &Path,
) -> swarm_engine::Dispatched {
    dispatch_one(
        store,
        &IdleAgent {
            id: &a.id,
            provider: &a.provider,
            context: &a.context,
        },
        trees,
        repo,
        &[],
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn a_rate_limited_run_requeues_and_another_agent_finishes_it() {
    let tmp = Temp::new("failover");
    let repo = game_repo(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("fix the shop").unwrap();
    let reset_at = Timestamp::now().saturating_add(Duration::from_secs(90));
    let limited = agent(
        &tmp,
        &store,
        "claude-1",
        &[
            "--write",
            "half.txt=x",
            "--rate-limit-at-ms",
            &reset_at.0.to_string(),
        ],
    );
    let healthy = agent(&tmp, &store, "codex-1", &["--write", "done.txt=ok"]);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let first = dispatch(&mut store, &limited, &trees, &repo).await;
    assert_eq!(first.task, task.id);
    assert_eq!(first.state, TaskState::Queued);
    assert!(first.worktree.is_none());
    assert!(store.task_run(task.id).unwrap().is_none());
    let branches = git(&repo, &["branch", "--list", "swarm/*"]).await;
    assert!(
        branches.trim().is_empty(),
        "attempt branch removed: {branches}"
    );
    assert_eq!(std::fs::read_dir(trees.root()).unwrap().count(), 0);

    let limit = store
        .rate_limit(&limited.id, Timestamp::now())
        .unwrap()
        .expect("agent is limited");
    assert_eq!(limit.streak, 1);
    assert_eq!(limit.until, reset_at);
    assert_eq!(
        store
            .rate_limit(&limited.id, Timestamp(reset_at.0 - 1))
            .unwrap(),
        Some(limit)
    );
    assert_eq!(store.rate_limit(&limited.id, reset_at).unwrap(), None);
    assert!(store.events_for_task(task.id).unwrap().iter().any(|event| {
        event.kind == "rate_limit"
            && event
                .message
                .contains(&format!("lifts at {reset_at} (provider reset time)"))
    }));
    let kinds: Vec<_> = store
        .events_for_task(task.id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.iter().any(|k| k == "rate_limit"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == "requeue"), "{kinds:?}");

    // Another agent takes the same task from the queue and finishes it.
    let second = dispatch(&mut store, &healthy, &trees, &repo).await;
    assert_eq!(second.task, task.id);
    assert_eq!(second.state, TaskState::Reviewing);
    let wt = second.worktree.unwrap();
    assert!(wt.path.join("done.txt").is_file());
    assert!(
        !wt.path.join("half.txt").exists(),
        "the limited attempt left nothing behind"
    );
    assert_eq!(store.task_run(task.id).unwrap().unwrap().agent, healthy.id);
    assert!(
        store
            .rate_limit(&healthy.id, Timestamp::now())
            .unwrap()
            .is_none()
    );
}

fn config(tmp: &Temp, repo: PathBuf) -> RunnerConfig {
    RunnerConfig {
        db: tmp.0.join("swarm.db"),
        repo,
        target: "main".into(),
        worktree_root: tmp.0.join("wt"),
        profile: ProjectProfile::without_checks("test"),
        run_timeout: Duration::from_secs(30),
        orchestrator_timeout: Duration::from_secs(30),
        rate_limit_backoff: Backoff {
            base: Duration::from_millis(50),
            ..Backoff::DEFAULT
        },
        max_retries: 1,
        simple_file_limit: 20,
        conflict_scan_every: swarm_engine::DEFAULT_CONFLICT_SCAN_EVERY,
    }
}

fn state(store: &Store, id: TaskId) -> TaskState {
    store.task(id).unwrap().unwrap().state().clone()
}

#[tokio::test]
async fn fallback_doubles_and_recovers_then_success_resets_it() {
    let tmp = Temp::new("backoff");
    let cfg = config(&tmp, game_repo(&tmp).await);
    let mut store = Store::open(&cfg.db).unwrap();
    let a = agent(&tmp, &store, "worker", &["--rate-limit-if", "LIMIT"]);
    let mut runner =
        Runner::new(cfg, vec![a.runner_agent()], None, CancellationToken::new()).unwrap();

    for (streak, delay_ms) in [(1, 50), (2, 100), (1, 50)] {
        let task = store.add_task("!quick LIMIT").unwrap().id;
        assert_eq!(runner.step(&mut store).await.unwrap().started, [task]);

        // Observe requeue before the next scheduling step so the same task cannot redispatch.
        let log = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if state(&store, task) == TaskState::Queued
                    && let Some(event) = store
                        .events_for_task(task)
                        .unwrap()
                        .into_iter()
                        .find(|event| event.kind == "rate_limit")
                {
                    break event;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(log.agent_id.as_ref(), Some(&a.id));
        let (_, detail) = log.message.split_once("lifts at ").unwrap();
        let (until_ms, source) = detail.split_once("ms ").unwrap();
        let until = Timestamp(until_ms.parse().unwrap());
        assert_eq!(source, format!("({delay_ms}ms backoff)"));
        let limit = store
            .rate_limit(&a.id, Timestamp(until.0 - 1))
            .unwrap()
            .unwrap();
        assert_eq!(limit.until, until);
        assert_eq!(limit.streak, streak);
        assert_eq!(store.rate_limit(&a.id, until).unwrap(), None);

        store
            .transition_task(
                task,
                TaskState::Failed {
                    reason: "test ended this task".into(),
                },
            )
            .unwrap();
        while Timestamp::now() < until {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        runner.run_until_idle(&mut store).await.unwrap();
        let recovered = store
            .board_snapshot(100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| {
                event.kind == "rate_limit_over"
                    && event.agent_id.as_ref() == Some(&a.id)
                    && event.message.contains(&format!("lifted at {until}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].at >= until);

        if streak == 2 {
            let success = store.add_task("!quick healthy run").unwrap().id;
            runner.run_until_idle(&mut store).await.unwrap();
            assert_eq!(state(&store, success), TaskState::Merged);
        }
    }
}

#[tokio::test]
async fn another_idle_agent_merges_the_subtask_before_the_limit_lifts() {
    let tmp = Temp::new("scheduled failover");
    let cfg = config(&tmp, game_repo(&tmp).await);
    let mut store = Store::open(&cfg.db).unwrap();
    let limited = agent(&tmp, &store, "a-limited", &["--rate-limit"]);
    let healthy = agent(&tmp, &store, "b-healthy", &["--write", "done.txt=ok"]);
    let reviewer = agent(
        &tmp,
        &store,
        "z-reviewer",
        &["--structured", r#"{"verdict":"pass","reasons":[]}"#],
    );
    let parent = store.add_task("change the shop").unwrap().id;
    let plan = parse_plan(
        r#"{"kind":"multi","subtasks":[{
        "id":"shop","title":"Shop","prompt":"Update the shop","owns":["done.txt"],
        "reads":[],"resources":[],"depends_on":[],"preferred_agent":"a-limited",
        "acceptance":["Write done.txt"]
    }]}"#,
    )
    .unwrap();
    let subtask = store.add_subtasks(parent, &plan).unwrap()[0];
    store.transition_task(parent, TaskState::Running).unwrap();
    let mut runner = Runner::new(
        cfg,
        vec![
            limited.runner_agent(),
            healthy.runner_agent(),
            reviewer.runner_agent(),
        ],
        Some(reviewer.id.clone()),
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    let log = store.events_for_task(subtask).unwrap();
    assert_eq!(state(&store, subtask), TaskState::Merged, "{log:?}");
    assert!(
        store
            .rate_limit(&limited.id, Timestamp::now())
            .unwrap()
            .is_some()
    );
    let assignments: Vec<_> = log
        .iter()
        .filter(|event| event.kind == "dispatch")
        .map(|event| event.agent_id.as_ref().unwrap())
        .collect();
    assert_eq!(assignments, [&limited.id, &healthy.id]);
    assert!(log.iter().any(|event| event.kind == "requeue"));
    assert!(!log.iter().any(|event| event.kind == "retry"));
    let attempts = store.attempts_for_task(subtask).unwrap();
    assert_eq!(attempts[0].outcome, RunOutcome::RateLimited);
    assert_eq!(attempts[1].outcome, RunOutcome::Passed);
    assert_eq!(attempts[2].role, RunRole::Review);
    assert_eq!(attempts[2].agent, reviewer.id);
}

#[tokio::test]
async fn a_limited_retry_leaves_the_retry_budget_for_the_next_agent() {
    let tmp = Temp::new("retry budget");
    let mut cfg = config(&tmp, game_repo(&tmp).await);
    cfg.rate_limit_backoff.base = Duration::from_secs(60);
    let mut store = Store::open(&cfg.db).unwrap();
    let limited = agent(
        &tmp,
        &store,
        "a-limited",
        &["--exit-code", "1", "--rate-limit-if", "did not pass"],
    );
    let healthy = agent(
        &tmp,
        &store,
        "b-healthy",
        &["--exit-code", "1", "--exit-code-if", "did not pass=0"],
    );
    let task = store.add_task("!quick fix").unwrap().id;
    let mut runner = Runner::new(
        cfg,
        vec![limited.runner_agent(), healthy.runner_agent()],
        None,
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    let log = store.events_for_task(task).unwrap();
    assert_eq!(state(&store, task), TaskState::Merged, "{log:?}");
    let retries: Vec<_> = log
        .iter()
        .filter(|event| event.kind == "retry")
        .map(|event| event.agent_id.as_ref().unwrap())
        .collect();
    assert_eq!(retries, [&limited.id, &healthy.id]);
    assert!(
        log.iter()
            .any(|event| event.kind == "retry_refund"
                && event.agent_id.as_ref() == Some(&limited.id))
    );
}

#[tokio::test]
async fn limited_triage_waits_and_an_override_can_still_run() {
    let tmp = Temp::new("limited triage");
    let cfg = config(&tmp, game_repo(&tmp).await);
    let mut store = Store::open(&cfg.db).unwrap();
    let reset_at = Timestamp::now().saturating_add(Duration::from_secs(90));
    let orch = agent(
        &tmp,
        &store,
        "orch",
        &["--rate-limit-at-ms", &reset_at.0.to_string()],
    );
    let worker = agent(&tmp, &store, "worker", &["--say", "ok"]);
    let waiting = store.add_task("please fix the shop").unwrap().id;
    let quick = store.add_task("!quick update the README").unwrap().id;
    let mut runner = Runner::new(
        cfg,
        vec![orch.runner_agent(), worker.runner_agent()],
        Some(orch.id.clone()),
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    assert_eq!(state(&store, waiting), TaskState::Queued);
    assert_eq!(state(&store, quick), TaskState::Merged);
    let log = store.events_for_task(waiting).unwrap();
    let limits: Vec<_> = log
        .iter()
        .filter(|event| event.kind == "rate_limit")
        .collect();
    assert_eq!(limits.len(), 1, "{log:?}");
    assert_eq!(limits[0].agent_id.as_ref(), Some(&orch.id));
    assert!(
        limits[0]
            .message
            .contains(&format!("during triage (#1 in a row), lifts at {reset_at}"))
    );
}

#[tokio::test]
async fn an_unknown_agent_still_requeues_the_task() {
    let tmp = Temp::new("unknown");
    let repo = game_repo(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("fix").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider =
        FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(["--rate-limit"]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("not-in-db").unwrap();
    let profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, profile).unwrap();
    let ghost = Agent {
        id,
        provider,
        context,
    };
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let done = dispatch(&mut store, &ghost, &trees, &repo).await;
    assert_eq!(done.state, TaskState::Queued);
    assert_eq!(
        store.task(task.id).unwrap().unwrap().state(),
        &TaskState::Queued
    );
    assert!(
        store
            .events_for_task(task.id)
            .unwrap()
            .iter()
            .any(|e| e.kind == "rate_limit" && e.message.contains("could not be recorded"))
    );
}
