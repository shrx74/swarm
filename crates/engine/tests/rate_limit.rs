//! M3.5: a usage limit marks the agent limited and sends the task back to the queue, where
//! another agent picks it up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_core::{AgentId, ProviderKind, TaskState, Timestamp};
use swarm_engine::{IdleAgent, dispatch_one};
use swarm_git::Worktrees;
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{Backoff, NewAgent, Store};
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
    // fake-agent reports a limit with retry_after_s = 60.
    let limited = agent(
        &tmp,
        &store,
        "claude-1",
        &["--write", "half.txt=x", "--rate-limit"],
    );
    let healthy = agent(&tmp, &store, "codex-1", &["--write", "done.txt=ok"]);
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let before = Timestamp::now();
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
    // Provider said 60 s: the reset time is used, not the backoff.
    let wait = limit.until.0 - before.0;
    assert!((55_000..=65_000).contains(&wait), "{wait} ms");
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

#[tokio::test]
async fn a_successful_run_clears_the_agents_limit_streak() {
    let tmp = Temp::new("clear");
    let repo = game_repo(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    store.add_task("quick").unwrap();
    let a = agent(&tmp, &store, "claude-1", &["--say", "ok"]);
    // A limit from earlier that has already expired.
    store
        .record_rate_limit(&a.id, Some(Timestamp(1)), Timestamp(0), Backoff::default())
        .unwrap();
    store
        .record_rate_limit(&a.id, None, Timestamp(0), Backoff::default())
        .unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();

    let done = dispatch(&mut store, &a, &trees, &repo).await;
    assert_eq!(done.state, TaskState::Reviewing);
    // Next limit starts a new streak.
    let next = store
        .record_rate_limit(&a.id, None, Timestamp(0), Backoff::default())
        .unwrap();
    assert_eq!(next.streak, 1);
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
