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

use swarm_core::{AgentId, EffortTier, ProviderKind, TaskId, TaskState};
use swarm_engine::orchestrator::{OrchestratorCheckout, OrchestratorCheckouts, plan};
use swarm_engine::{
    CliOrchestrator, MergeQueue, PlanInput, ProjectProfile, Runner, RunnerAgent, RunnerConfig,
};
use swarm_git::Worktrees;
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{RunOutcome, RunRole, Store, TriageKind};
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
    agent_with_provider(app, id, args, ProviderKind::Claude)
}

fn agent_with_provider(app: &AppDirs, id: &str, args: &[&str], kind: ProviderKind) -> RunnerAgent {
    let exe = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
    let mut provider =
        FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(args.to_vec());
    provider.kind = kind;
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

/// The fake orchestrator's answer to a review: pass.
const PASS: &str = r#"reviewing a completed subtask={"verdict":"pass","reasons":[]}"#;

fn one_subtask_plan() -> String {
    serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": "one", "title": "One", "prompt": "Write a.txt", "owns": ["a.txt"],
             "preferred_agent": "w1", "acceptance": ["a.txt says right"]}
        ]
    })
    .to_string()
}

async fn assert_reviewer(tag: &str, claude: bool, settings: &str, expected: &str, fallback: bool) {
    let s = setup(tag).await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan add a.txt").unwrap().id;
    let plan = one_subtask_plan();
    let mut agents = vec![
        agent_with_provider(
            &s.app,
            "orch",
            &["--structured", &plan, "--structured-if", PASS],
            ProviderKind::Codex,
        ),
        agent_with_provider(
            &s.app,
            "w1",
            &["--write", "a.txt=right"],
            ProviderKind::Codex,
        ),
    ];
    if claude {
        agents.push(agent(&s.app, "claude", &["--structured-if", PASS]));
    }
    let mut cfg = config(&s);
    let profile = s._tmp.0.join("review.toml");
    std::fs::write(
        &profile,
        format!("version = 1\nname = \"test\"\n{settings}"),
    )
    .unwrap();
    cfg.profile = ProjectProfile::load(&profile).unwrap();
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let child = store.children(parent).unwrap()[0];
    assert_eq!(
        *store.task(child).unwrap().unwrap().state(),
        TaskState::Merged
    );
    let attempts = store.attempts_for_task(child).unwrap();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert_eq!(attempts[0].role, RunRole::Worker);
    assert_eq!(attempts[0].agent.as_str(), "w1");
    assert_eq!(attempts[0].outcome, RunOutcome::Passed);
    assert_eq!(attempts[1].role, RunRole::Review);
    assert_eq!(attempts[1].agent.as_str(), expected);
    assert_eq!(attempts[1].outcome, RunOutcome::Passed);
    assert_eq!(
        store.attempts_for_task(parent).unwrap()[0].role,
        RunRole::Plan
    );
    assert_eq!(kinds(&store, child).iter().any(|(kind, text)| kind == "review"
        && text == "cross-model review unavailable: no logged-in agent with a different provider"),
        fallback);
}

#[tokio::test]
async fn cross_model_review_chooses_claude_for_codex_work() {
    assert_reviewer("review-cross-model", true, "", "claude", false).await;
}

#[tokio::test]
async fn cross_model_review_logs_same_provider_fallback() {
    assert_reviewer("review-fallback", false, "", "orch", true).await;
}

#[tokio::test]
async fn cross_model_review_can_be_disabled() {
    assert_reviewer(
        "review-off",
        true,
        "[review]\ncross_model = false",
        "orch",
        false,
    )
    .await;
}

#[tokio::test]
async fn task_type_can_override_the_review_default() {
    assert_reviewer(
        "review-type",
        true,
        "[review]\ncross_model = false\n[review.by_type]\n\"a.txt\" = true",
        "claude",
        false,
    )
    .await;
}

fn kinds(store: &Store, task: swarm_core::TaskId) -> Vec<(String, String)> {
    store
        .events_for_task(task)
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.message))
        .collect()
}

fn run_tiers(store: &Store, task: TaskId) -> Vec<(String, EffortTier)> {
    store
        .runs_for_task(task)
        .unwrap()
        .into_iter()
        .map(|run| (run.agent.to_string(), run.tier.unwrap()))
        .collect()
}

fn recorded_run_argv(path: &str) -> Vec<Vec<String>> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .filter(|argv| argv.iter().any(|arg| arg == "--prompt-stdin"))
        .collect()
}

fn efforts_in_argv(path: &str) -> Vec<String> {
    recorded_run_argv(path)
        .iter()
        .map(|argv| argv.windows(2).find(|pair| pair[0] == "--effort").unwrap()[1].clone())
        .collect()
}

fn profile_with_effort(s: &Setup) -> ProjectProfile {
    let path = s._tmp.0.join("effort.toml");
    std::fs::write(
        &path,
        r#"
version = 1
name = "test"
checks = []

[effort]
heavy_keywords = ["DataStore"]
heavy_paths = ["src/server/Data/**"]
"#,
    )
    .unwrap();
    ProjectProfile::load(path).unwrap()
}

#[tokio::test]
async fn triage_and_overrides_choose_and_record_worker_effort() {
    let s = setup("effort-simple").await;
    let mut store = Store::open(&s.db).unwrap();
    let mut cfg = config(&s);
    cfg.profile = profile_with_effort(&s);
    let orch_argv = s._tmp.0.join("orch argv.jsonl");
    let worker_argv = s._tmp.0.join("worker argv.jsonl");
    let orch_argv = orch_argv.to_str().unwrap();
    let worker_argv = worker_argv.to_str().unwrap();
    let mut runner = Runner::new(
        cfg,
        vec![
            agent(
                &s.app,
                "zorch",
                &["--result-from-file", "README", "--record-argv", orch_argv],
            ),
            agent(
                &s.app,
                "w1",
                &["--record-argv", worker_argv, "--usage", "unreported"],
            ),
        ],
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    for (prompt, reply, expected, triaged) in [
        (
            "fix a DataStoreWrapper",
            "simple light",
            EffortTier::Light,
            true,
        ),
        ("fix another label", "simple", EffortTier::Standard, true),
        (
            "!heavy fix this label",
            "simple light",
            EffortTier::Heavy,
            true,
        ),
        (
            "!quick !light fix `datastore` timing",
            "unused",
            EffortTier::Heavy,
            false,
        ),
        ("!quick fix test", "unused", EffortTier::Standard, false),
    ] {
        std::fs::write(s.repo.join("README"), reply).unwrap();
        // No additional commit when successive override fixtures share the same reply.
        if !git(&s.repo, &["status", "--porcelain"]).await.is_empty() {
            git(&s.repo, &["commit", "-am", "set triage answer"]).await;
        }
        let task = store.add_task(prompt).unwrap().id;
        runner.run_until_idle(&mut store).await.unwrap();
        let log = kinds(&store, task);
        assert_eq!(
            store.task(task).unwrap().unwrap().state(),
            &TaskState::Merged,
            "{log:?}"
        );
        assert_eq!(store.task_tier(task).unwrap(), expected);
        let mut runs = Vec::new();
        if triaged {
            runs.push(("zorch".into(), EffortTier::Light));
        }
        runs.push(("w1".into(), expected));
        assert_eq!(run_tiers(&store, task), runs);
        assert_eq!(
            store
                .runs_for_task(task)
                .unwrap()
                .last()
                .unwrap()
                .usage
                .input_tokens,
            None
        );
        assert!(log.iter().any(|(kind, message)| {
            kind == "triage" && message.starts_with(&format!("simple, {expected}"))
        }));
        if prompt.contains("datastore") {
            assert!(log.iter().any(|(kind, message)| {
                kind == "triage"
                    && message.contains("profile keyword \"DataStore\"; overrides !light")
            }));
        }
    }
    assert_eq!(efforts_in_argv(orch_argv), ["low", "low", "low"]);
    assert_eq!(
        efforts_in_argv(worker_argv),
        ["low", "medium", "high", "high", "medium"]
    );
    assert!(
        recorded_run_argv(worker_argv)[0]
            .windows(2)
            .any(|pair| pair == ["--model", "sonnet"])
    );
}

#[tokio::test]
async fn planned_path_overlap_raises_only_the_affected_subtask() {
    let s = setup("effort-plan").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!light add two modules").unwrap().id;
    std::fs::write(s.repo.join("README"), "multi standard").unwrap();
    git(&s.repo, &["commit", "-am", "set triage answer"]).await;
    let mut cfg = config(&s);
    cfg.profile = profile_with_effort(&s);
    let orch_argv = s._tmp.0.join("orch argv.jsonl");
    let orch_argv = orch_argv.to_str().unwrap();
    let plan = serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": "data", "title": "Data", "prompt": "Add data module",
             "owns": ["src/server/*/storage.luau"], "preferred_agent": "w1", "acceptance": ["works"]},
            {"id": "view", "title": "View", "prompt": "Add a view",
             "owns": ["src/client/**"], "preferred_agent": "w1", "acceptance": ["works"]}
        ]
    });
    let answer = format!("Produce a JSON plan={plan}");
    let mut runner = Runner::new(
        cfg,
        vec![
            agent(
                &s.app,
                "orch",
                &[
                    "--result-from-file",
                    "README",
                    "--structured-if",
                    &answer,
                    "--structured-if",
                    PASS,
                    "--record-argv",
                    orch_argv,
                ],
            ),
            agent(&s.app, "w1", &["--say", "ok"]),
        ],
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let [data, view]: [TaskId; 2] = store.children(parent).unwrap().try_into().unwrap();
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(store.task_tier(parent).unwrap(), EffortTier::Light);
    assert_eq!(store.task_tier(data).unwrap(), EffortTier::Heavy);
    assert_eq!(store.task_tier(view).unwrap(), EffortTier::Light);
    assert_eq!(efforts_in_argv(orch_argv), ["low", "high", "high", "high"]);
    assert_eq!(
        run_tiers(&store, parent),
        [
            ("orch".into(), EffortTier::Light),
            ("orch".into(), EffortTier::Heavy)
        ]
    );
    assert_eq!(
        run_tiers(&store, data),
        [
            ("w1".into(), EffortTier::Heavy),
            ("orch".into(), EffortTier::Heavy)
        ]
    );
    assert_eq!(
        run_tiers(&store, view),
        [
            ("w1".into(), EffortTier::Light),
            ("orch".into(), EffortTier::Heavy)
        ]
    );
    assert!(kinds(&store, data).iter().any(|(kind, message)| {
        kind == "effort"
            && message.contains("src/server/Data/**")
            && message.contains("overrides !light")
    }));
}

#[tokio::test]
async fn conflict_timer_warns_while_both_tasks_are_running() {
    let s = setup("conflict-timer").await;
    let mut store = Store::open(&s.db).unwrap();
    let a = store.add_task("!quick first edit").unwrap().id;
    let b = store.add_task("!quick second edit").unwrap().id;
    let agents = vec![
        agent(
            &s.app,
            "w1",
            &["--write", "shared.txt=first", "--sleep-ms", "120000"],
        ),
        agent(
            &s.app,
            "w2",
            &["--write", "shared.txt=second", "--sleep-ms", "120000"],
        ),
    ];
    let mut cfg = config(&s);
    cfg.conflict_scan_every = Duration::from_millis(200);
    cfg.run_timeout = Duration::from_secs(150);
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    let pair = format!("{a} and {b} conflict in: shared.txt");

    let observe = async {
        let observer = Store::open(&s.db).unwrap();
        let paths = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let (Some(first), Some(second)) =
                    (observer.task_run(a).unwrap(), observer.task_run(b).unwrap())
                    && std::fs::read_to_string(first.worktree.join("shared.txt"))
                        .as_deref()
                        .ok()
                        == Some("first")
                    && std::fs::read_to_string(second.worktree.join("shared.txt"))
                        .as_deref()
                        .ok()
                        == Some("second")
                {
                    break [first.worktree, second.worktree];
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("both fake agents should write their files");
        // Merge previews use committed tips. Publish the fixture edits while the workers sleep.
        for path in paths {
            git(&path, &["add", "shared.txt"]).await;
            git(&path, &["commit", "-m", "publish fixture edit"]).await;
        }
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let board = observer.board_snapshot(100).unwrap();
                if board.events.iter().any(|event| {
                    event.kind == "conflict_warning"
                        && event.task_id == Some(a)
                        && event.message == pair
                }) {
                    for task in [a, b] {
                        assert_eq!(
                            board.tasks.iter().find(|row| row.id == task).unwrap().state,
                            "running"
                        );
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the timer should report the pair while both workers are still running");
        // Release the sleeping workers via the normal per-task cancellation path.
        for task in [a, b] {
            assert!(observer.request_cancel(task).unwrap());
        }
    };
    let (result, ()) = tokio::join!(runner.run_until_idle(&mut store), observe);
    result.unwrap();

    let log = kinds(&store, a);
    assert_eq!(
        log.iter()
            .filter(|(kind, message)| kind == "conflict_warning" && message == &pair)
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|(kind, message)| kind == "conflict_cleared"
                && message == &format!("Cleared: {pair}"))
            .count(),
        1
    );
}

#[tokio::test]
async fn conflict_timer_does_not_keep_an_empty_runner_alive() {
    let s = setup("conflict-idle").await;
    let mut store = Store::open(&s.db).unwrap();
    let mut cfg = config(&s);
    // Always due, so an accidental idle scan would keep the join set busy.
    cfg.conflict_scan_every = Duration::ZERO;
    let mut runner = Runner::new(cfg, Vec::new(), None, CancellationToken::new()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), runner.run_until_idle(&mut store))
        .await
        .expect("an empty runner should return without spawning a scan")
        .unwrap();
    assert!(store.board_snapshot(100).unwrap().events.is_empty());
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
async fn orchestrator_worktree_reuses_a_clean_checkout_for_two_triage_questions() {
    let s = setup("reuse-triage").await;
    std::fs::write(s.repo.join("README"), "simple").unwrap();
    git(&s.repo, &["commit", "-am", "set initial triage answer"]).await;
    let mut store = Store::open(&s.db).unwrap();
    let first = store.add_task("first triage").unwrap().id;
    let orch = agent(
        &s.app,
        "zorch",
        &[
            "--result-from-file",
            "README",
            "--write-if",
            "first triage::README=multi",
            "--write-if",
            "first triage::scratch.txt=dirty",
        ],
    );
    let mut runner = Runner::new(
        config(&s),
        vec![orch, agent(&s.app, "w1", &["--say", "ok"])],
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();

    runner.step(&mut store).await.unwrap();
    let [path]: [PathBuf; 1] = orchestrator_creations(&store, first).try_into().unwrap();
    assert!(path.is_dir());
    assert!(!path.join("scratch.txt").exists());
    assert_eq!(
        std::fs::read_to_string(path.join("README")).unwrap(),
        "simple"
    );
    assert!(
        kinds(&store, first)
            .iter()
            .any(|(kind, message)| { kind == "warning" && message.contains("scratch.txt") })
    );
    assert_eq!(store.task_triage(first).unwrap(), Some(TriageKind::Simple));

    // The second answer can only come from the latest target. The worker for the first
    // task makes no changes, so it can still merge after this update.
    std::fs::write(s.repo.join("README"), "SIMPLE").unwrap();
    git(&s.repo, &["commit", "-am", "advance target"]).await;
    let second = store.add_task("second triage").unwrap().id;
    runner.step(&mut store).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(path.join("README")).unwrap(),
        "SIMPLE"
    );
    assert_eq!(store.task_triage(second).unwrap(), Some(TriageKind::Simple));
    assert!(kinds(&store, second).iter().any(|(kind, message)| {
        kind == "triage" && message == "simple, standard (orchestrator)"
    }));
    assert!(orchestrator_creations(&store, second).is_empty());

    runner.run_until_idle(&mut store).await.unwrap();
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(&s.worktrees).unwrap().count(), 0);
}

fn orchestrator_creations(store: &Store, task: TaskId) -> Vec<PathBuf> {
    kinds(store, task)
        .into_iter()
        .filter(|(kind, _)| kind == "worktree")
        .filter_map(|(_, message)| {
            message
                .strip_prefix("created orchestrator worktree ")
                .map(PathBuf::from)
        })
        .collect()
}

#[tokio::test]
async fn orchestrator_worktree_keeps_two_concurrent_plans_isolated() {
    // The runner plans sequentially today. Exercise the shared pool with real planning
    // calls concurrently, as the runner already does for review calls.
    let s = setup("parallel-plans").await;
    let mut store = Store::open(&s.db).unwrap();
    let first = store.add_task("first plan").unwrap().id;
    let second = store.add_task("second plan").unwrap().id;
    let pool = OrchestratorCheckouts::new(
        Arc::new(Worktrees::new(s.worktrees.clone()).unwrap()),
        s.db.clone(),
    );
    let orch = agent(
        &s.app,
        "orch",
        &[
            "--write-if",
            "first plan::first.ready=yes",
            "--write-if",
            "second plan::second.ready=yes",
            "--sleep-ms",
            "120000",
        ],
    );
    let cfg = config(&s);
    let cancel = CancellationToken::new();
    let cli = |task| {
        CliOrchestrator::new(
            orch.provider.as_ref(),
            &orch.context,
            OrchestratorCheckout {
                pool: &pool,
                repo: &s.repo,
                target: &cfg.target,
                timeout: Duration::from_secs(120),
                task,
                agent: &orch.id,
            },
            cancel.clone(),
        )
    };
    let a = cli(first);
    let b = cli(second);
    let first_input = PlanInput {
        task: "first plan",
        profile_name: "test",
        checks: vec![],
    };
    let second_input = PlanInput {
        task: "second plan",
        ..first_input.clone()
    };
    let observe = async {
        let observer = Store::open(&s.db).unwrap();
        let paths = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let ([a], [b]) = (
                    orchestrator_creations(&observer, first).as_slice(),
                    orchestrator_creations(&observer, second).as_slice(),
                ) && a.join("first.ready").is_file()
                    && b.join("second.ready").is_file()
                {
                    break (a.clone(), b.clone());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        cancel.cancel();
        paths.expect("both planning agents should be running")
    };
    let (first_result, second_result, (a, b)) =
        tokio::join!(plan(&a, &first_input), plan(&b, &second_input), observe);
    assert!(first_result.unwrap_err().to_string().contains("cancelled"));
    assert!(second_result.unwrap_err().to_string().contains("cancelled"));
    for task in [first, second] {
        let attempts = store.attempts_for_task(task).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].role, RunRole::Plan);
        assert_eq!(attempts[0].outcome, RunOutcome::Cancelled);
    }
    assert_ne!(a, b);
    pool.cleanup(&mut store).await.unwrap();
    assert!(!a.exists());
    assert!(!b.exists());
}

#[tokio::test]
async fn orchestrator_worktree_replaces_a_broken_checkout_and_cleans_up_on_drop() {
    let s = setup("replace-checkout").await;
    let mut store = Store::open(&s.db).unwrap();
    let first = store.add_task("first triage").unwrap().id;
    let mut runner = Runner::new(
        config(&s),
        vec![agent(&s.app, "orch", &["--result-from-file", "README"])],
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    std::fs::write(s.repo.join("README"), "simple").unwrap();
    git(&s.repo, &["commit", "-am", "set triage answer"]).await;
    runner.step(&mut store).await.unwrap();
    let [old]: [PathBuf; 1] = orchestrator_creations(&store, first).try_into().unwrap();
    let git_dir = git(&old, &["rev-parse", "--absolute-git-dir"]).await;
    std::fs::write(PathBuf::from(git_dir).join("index.lock"), "").unwrap();

    let second = store.add_task("second triage").unwrap().id;
    runner.step(&mut store).await.unwrap();
    let [new]: [PathBuf; 1] = orchestrator_creations(&store, second).try_into().unwrap();
    assert_ne!(old, new);
    assert!(!old.exists());
    assert!(new.exists());
    assert!(kinds(&store, second).iter().any(|(kind, message)| {
        kind == "warning" && message.starts_with("could not reset orchestrator worktree ")
    }));
    assert!(kinds(&store, second).iter().any(|(kind, message)| {
        kind == "triage" && message == "simple, standard (orchestrator)"
    }));

    drop(runner);
    assert!(!new.exists());
    assert!(kinds(&store, second).iter().any(|(kind, message)| {
        kind == "worktree"
            && message == &format!("orchestrator worktree removed: {}", new.display())
    }));
}

#[tokio::test]
async fn orchestrator_worktree_recovers_only_abandoned_checkouts() {
    let s = setup("recover-checkout").await;
    let mut store = Store::open(&s.db).unwrap();
    std::fs::create_dir(&s.worktrees).unwrap();
    let abandoned = s.worktrees.join("orch-2147483647-123-0");
    let live = s
        .worktrees
        .join(format!("orch-{}-123-1", std::process::id()));
    let unrelated = s.worktrees.join("orch-unrelated");
    for path in [&abandoned, &live, &unrelated] {
        git(
            &s.repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                path.to_str().unwrap(),
            ],
        )
        .await;
    }
    let mut runner = Runner::new(config(&s), vec![], None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    assert!(!abandoned.exists());
    assert!(live.exists());
    assert!(unrelated.exists());
    assert!(
        store
            .board_snapshot(100)
            .unwrap()
            .events
            .iter()
            .any(|event| {
                event.kind == "worktree"
                    && event.message.starts_with("orchestrator worktree removed: ")
                    && event.message.ends_with("orch-2147483647-123-0")
            })
    );
}

#[tokio::test]
async fn orchestrator_worktree_discards_planning_edits_before_the_task_merges() {
    let s = setup("planning-isolated").await;
    let original_readme = std::fs::read(s.repo.join("README")).unwrap();
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan add a.txt").unwrap().id;
    let plan = one_subtask_plan();
    let agents = vec![
        agent(
            &s.app,
            "orch",
            &[
                "--structured",
                &plan,
                "--structured-if",
                PASS,
                "--write-if",
                "Produce a JSON plan::README=from the planner",
                "--write-if",
                "Produce a JSON plan::planner-only.txt=scratch",
            ],
        ),
        agent(&s.app, "w1", &["--write", "a.txt=right"]),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();

    runner.run_until_idle(&mut store).await.unwrap();

    let events = kinds(&store, parent);
    let cwd = events
        .iter()
        .filter(|(kind, _)| kind == "worktree")
        .find_map(|(_, message)| message.strip_prefix("created orchestrator worktree "))
        .expect("planning worktree was created");
    let cwd = std::path::Path::new(cwd);
    assert_ne!(cwd, s.repo);
    assert!(cwd.starts_with(dunce::canonicalize(&s.worktrees).unwrap()));
    for file in ["README", "planner-only.txt"] {
        assert!(
            events.iter().any(|(kind, message)| {
                kind == "warning"
                    && message.contains(file)
                    && message.contains(cwd.to_string_lossy().as_ref())
            }),
            "{events:?}"
        );
    }
    assert!(events.iter().any(|(kind, message)| {
        kind == "worktree"
            && message == &format!("orchestrator worktree removed: {}", cwd.display())
    }));
    assert!(!cwd.exists());
    assert_eq!(
        std::fs::read(s.repo.join("README")).unwrap(),
        original_readme
    );
    assert!(!s.repo.join("planner-only.txt").exists());
    assert_eq!(
        std::fs::read_to_string(s.repo.join("a.txt")).unwrap(),
        "right"
    );
    assert_eq!(
        *store.task(parent).unwrap().unwrap().state(),
        TaskState::Merged
    );
    assert_eq!(std::fs::read_dir(&s.worktrees).unwrap().count(), 0);
}

#[tokio::test]
async fn orchestrator_worktree_is_removed_when_the_runner_cancels_a_review() {
    let s = setup("cancel-review").await;
    let mut store = Store::open(&s.db).unwrap();
    let task = store.add_task("!quick add two files").unwrap().id;
    let agents = vec![
        agent(
            &s.app,
            "zorch",
            &["--write", "review-only.txt=scratch", "--sleep-ms", "120000"],
        ),
        agent(&s.app, "w1", &["--write", "a.txt=a", "--write", "b.txt=b"]),
    ];
    let mut cfg = config(&s);
    cfg.simple_file_limit = 1;
    cfg.orchestrator_timeout = Duration::from_secs(120);
    let cancel = CancellationToken::new();
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("zorch").unwrap()),
        cancel.clone(),
    )
    .unwrap();

    let observe = async {
        let observer = Store::open(&s.db).unwrap();
        let path = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                for (kind, message) in kinds(&observer, task) {
                    if kind == "worktree"
                        && let Some(path) = message.strip_prefix("created orchestrator worktree ")
                        && PathBuf::from(path).join("review-only.txt").is_file()
                    {
                        return PathBuf::from(path);
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("reviewer should write into the disposable worktree");
        cancel.cancel();
        path
    };
    let (result, path) = tokio::join!(runner.run_until_idle(&mut store), observe);
    result.unwrap();

    assert!(!path.exists());
    assert!(!s.repo.join("review-only.txt").exists());
    assert!(kinds(&store, task).iter().any(|(kind, message)| {
        kind == "worktree"
            && message == &format!("orchestrator worktree removed: {}", path.display())
    }));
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
        agent(
            &s.app,
            "orch",
            &["--structured", &plan, "--structured-if", PASS],
        ),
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

#[tokio::test]
async fn a_rejected_review_goes_back_to_the_same_session_and_the_fix_merges() {
    let s = setup("retry").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan !light one file").unwrap().id;
    let plan = one_subtask_plan();
    let argv = s._tmp.0.join("retry argv.jsonl");
    let argv = argv.to_str().unwrap();
    let agents = vec![
        agent(
            &s.app,
            "orch",
            &[
                "--structured",
                &plan,
                // The fixed diff passes; anything else fails with a reason.
                "--structured-if",
                r#"+right={"verdict":"pass","reasons":[]}"#,
                "--structured-if",
                r#"reviewing a completed subtask={"verdict":"fail","reasons":["a.txt must say right"]}"#,
            ],
        ),
        agent(
            &s.app,
            "w1",
            &[
                "--write",
                "a.txt=wrong",
                "--record-argv",
                argv,
                "--write-if",
                "did not pass::a.txt=right",
            ],
        ),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let child = store.children(parent).unwrap()[0];
    let log = kinds(&store, child);
    assert_eq!(
        store.task(child).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("a.txt")).unwrap(),
        "right"
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "review" && m.contains("a.txt must say right")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "retry" && m.contains("resuming session fake-session-1")),
        "{log:?}"
    );
    assert_eq!(log.iter().filter(|(k, _)| k == "retry").count(), 1);
    assert_eq!(efforts_in_argv(argv), ["low", "high"]);
    assert!(
        log.iter()
            .any(|(k, m)| k == "retry" && m.contains("retrying at heavy (was light)"))
    );
    assert_eq!(
        run_tiers(&store, child),
        [
            ("w1".into(), EffortTier::Light),
            ("orch".into(), EffortTier::Heavy),
            ("w1".into(), EffortTier::Heavy),
            ("orch".into(), EffortTier::Heavy)
        ]
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "review" && m.contains("review passed")),
        "{log:?}"
    );
}

#[tokio::test]
async fn retries_used_up_hold_the_subtask_and_its_plan() {
    let s = setup("retrycap").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan one file").unwrap().id;
    let plan = one_subtask_plan();
    let agents = vec![
        agent(
            &s.app,
            "orch",
            &[
                "--structured",
                &plan,
                "--structured-if",
                r#"reviewing a completed subtask={"verdict":"fail","reasons":["never good enough"]}"#,
            ],
        ),
        agent(&s.app, "w1", &["--write", "a.txt=wrong"]),
    ];
    let mut cfg = config(&s);
    cfg.max_retries = 1;
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let child = store.children(parent).unwrap()[0];
    let log = kinds(&store, child);
    let state = store.task(child).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason }
            if reason.contains("after 1 retry") && reason.contains("never good enough")),
        "{state:?} {log:?}"
    );
    assert_eq!(log.iter().filter(|(k, _)| k == "retry").count(), 1);
    assert!(matches!(
        store.task(parent).unwrap().unwrap().state(),
        TaskState::Held { .. }
    ));
    assert!(!s.repo.join("a.txt").exists(), "nothing merged");
    // The worktree stays for the person to look at.
    let run = store.task_run(child).unwrap().unwrap();
    assert!(run.worktree.join("a.txt").is_file());
}

#[tokio::test]
async fn a_simple_task_that_fails_its_checks_is_retried_with_the_check_output() {
    let s = setup("checkretry").await;
    let profile = s.repo.parent().unwrap().join("profile.toml");
    std::fs::write(
        &profile,
        "version = 1\nname = \"test\"\n\n[[checks]]\nprogram = \"git\"\nargs = [\"cat-file\", \"-e\", \"HEAD:ok.txt\"]\n",
    )
    .unwrap();
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick !light add a").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &["--write", "a.txt=x", "--write-if", "ok.txt::ok.txt=fine"],
    )];
    let mut cfg = config(&s);
    cfg.profile = ProjectProfile::load(&profile).unwrap();
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let log = kinds(&store, t);
    assert_eq!(
        store.task(t).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert!(s.repo.join("ok.txt").is_file() && s.repo.join("a.txt").is_file());
    assert!(
        log.iter()
            .any(|(k, m)| k == "review" && m.contains("check failed: git cat-file")),
        "{log:?}"
    );
    assert_eq!(log.iter().filter(|(k, _)| k == "retry").count(), 1);
    assert_eq!(
        run_tiers(&store, t),
        [
            ("w1".into(), EffortTier::Light),
            ("w1".into(), EffortTier::Heavy)
        ]
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "retry" && m.contains("retrying at heavy (was light)"))
    );
    let outcomes: Vec<_> = store
        .attempts_for_task(t)
        .unwrap()
        .into_iter()
        .map(|run| (run.attempt, run.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [(1, RunOutcome::FailedChecks), (2, RunOutcome::Passed)]
    );
    // Verification already ran the checks at this commit and main did not move.
    assert!(
        log.iter()
            .any(|(k, m)| k == "checks" && m.contains("checks already passed")),
        "{log:?}"
    );
}

#[tokio::test]
async fn post_rebase_check_failure_retries_the_same_session_and_merges() {
    let (s, store, task) = run_post_rebase_check_failure("rebase-retry", 1).await;
    let log = kinds(&store, task);
    assert_eq!(
        store.task(task).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    let retries: Vec<_> = log.iter().filter(|(kind, _)| kind == "retry").collect();
    assert_eq!(retries.len(), 1, "{log:?}");
    assert!(retries[0].1.contains("resuming session fake-session-1"));
    assert!(
        retries[0]
            .1
            .contains("checks failed after rebasing onto the latest main")
    );
    assert!(s.repo.join("first.txt").is_file());
    assert!(!s.repo.join("second.txt").exists());
    assert!(s.repo.join("fixed.txt").is_file(), "{log:?}");
    // The original commit is still in history, followed by the fix in the same branch.
    let history = git(&s.repo, &["log", "--format=%s"]).await;
    assert_eq!(
        history
            .lines()
            .filter(|line| *line == format!("swarm: {task}"))
            .count(),
        2
    );
}

#[tokio::test]
async fn post_rebase_check_failure_without_retries_is_held() {
    let (s, store, task) = run_post_rebase_check_failure("rebase-hold", 0).await;
    let log = kinds(&store, task);
    let record = store.task(task).unwrap().unwrap();
    assert!(
        matches!(record.state(), TaskState::Held { reason }
            if reason.contains("checks failed after rebasing onto the latest main")),
        "{:?} {log:?}",
        record.state()
    );
    assert!(log.iter().any(|(kind, _)| kind == "hold"));
    assert!(!log.iter().any(|(kind, _)| kind == "retry"));
    assert!(
        store
            .task_output(task)
            .unwrap()
            .unwrap()
            .contains("incompatible files")
    );
    assert!(!s.repo.join("second.txt").exists());
    let run = store.task_run(task).unwrap().unwrap();
    assert!(run.worktree.join("second.txt").is_file());
    assert_eq!(
        git(&run.worktree, &["rev-parse", "HEAD^"]).await,
        git(&s.repo, &["rev-parse", "HEAD"]).await
    );
}

async fn run_post_rebase_check_failure(tag: &str, max_retries: u32) -> (Setup, Store, TaskId) {
    let s = setup(tag).await;
    let profile = s._tmp.0.join("profile.toml");
    std::fs::write(
        &profile,
        r#"version = 1
name = "test"
[[checks]]
program = "git"
args = ["-c", '''alias.swarm-check=!if test -f first.txt && test -f second.txt; then printf '%s %s\n' incompatible files; exit 1; fi''', "swarm-check"]
"#,
    )
    .unwrap();
    let mut cfg = config(&s);
    cfg.profile = ProjectProfile::load(&profile).unwrap();
    cfg.max_retries = max_retries;
    let mut store = Store::open(&s.db).unwrap();
    let first = store.add_task("!quick add first").unwrap().id;
    let second = store.add_task("!quick add second").unwrap().id;
    let agents = vec![
        agent(&s.app, "w1", &["--write", "first.txt=first"]),
        agent(
            &s.app,
            "w2",
            &[
                "--write-if",
                "add second::second.txt=second",
                "--remove-if",
                "checks failed after rebasing::second.txt",
                "--write-if",
                "incompatible files::fixed.txt=fixed",
            ],
        ),
    ];
    let cancel = CancellationToken::new();
    let mut runner = Runner::new(cfg.clone(), agents, None, cancel.clone()).unwrap();
    assert_eq!(
        runner.step(&mut store).await.unwrap().started,
        [first, second]
    );
    // Both branches start at the original main. Merge the first before letting the runner
    // advance the second, independent of agent and check timing.
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if [first, second]
                .iter()
                .all(|&id| store.task(id).unwrap().unwrap().state() == &TaskState::Reviewing)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store.worker_outcome(first).unwrap(),
        Some(RunOutcome::Running)
    );
    let merged = MergeQueue::new(&s.repo, "main")
        .unwrap()
        .merge(&mut store, first, &cfg.profile, &worktrees(&s), cancel)
        .await
        .unwrap();
    assert_eq!(merged.state, TaskState::Merged);
    assert_eq!(
        store.worker_outcome(first).unwrap(),
        Some(RunOutcome::Passed)
    );

    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, second);
    let approved = log
        .iter()
        .position(|(kind, msg)| kind == "review" && msg == "approved: 1 check(s) passed")
        .unwrap();
    let rebase_failure = log
        .iter()
        .position(|(kind, msg)| kind == "checks" && msg.contains("checks failed after rebasing"))
        .unwrap();
    assert!(approved < rebase_failure, "{log:?}");
    let attempts = store.attempts_for_task(second).unwrap();
    assert_eq!(attempts[0].outcome, RunOutcome::FailedChecks);
    assert!(attempts[0].ended_at.is_some());
    (s, store, second)
}

#[tokio::test]
async fn agent_output_is_in_the_log_while_the_run_is_still_going() {
    let s = setup("live").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick slow").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &["--say", "working on it", "--sleep-ms", "8000"],
    )];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    let first = runner.step(&mut store).await.unwrap();
    assert_eq!(first.started, [t]);

    // Poll until the run ends (60 s deadline in the config): the agent's line must show up
    // before the run's `finished` entry is written.
    let mut seen = false;
    while matches!(
        store.task(t).unwrap().unwrap().state(),
        TaskState::Queued | TaskState::Running
    ) {
        let log = kinds(&store, t);
        if log.iter().any(|(k, m)| k == "text" && m == "working on it") {
            seen = !log.iter().any(|(k, _)| k == "finished");
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen, "{:?}", kinds(&store, t));
    runner.run_until_idle(&mut store).await.unwrap();
    assert_eq!(store.task(t).unwrap().unwrap().state(), &TaskState::Merged);
}

#[tokio::test]
async fn a_simple_task_that_changes_too_many_files_is_held_without_an_orchestrator() {
    let s = setup("toomany").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick tidy").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &[
            "--write", "a.txt=1", "--write", "b.txt=2", "--write", "c.txt=3",
        ],
    )];
    let mut cfg = config(&s);
    cfg.simple_file_limit = 2;
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason }
            if reason.contains("changed 3 files (limit 2)") && reason.contains("a.txt")),
        "{state:?} {:?}",
        kinds(&store, t)
    );
    assert!(kinds(&store, t).iter().any(|(k, _)| k == "safety"));
    assert!(!s.repo.join("a.txt").exists());
}

#[tokio::test]
async fn an_oversized_simple_task_merges_when_the_orchestrator_reviews_it() {
    let s = setup("toomanyok").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick tidy").unwrap().id;
    let agents = vec![
        // Named to sort last, so the worker (not the orchestrator) takes the task.
        agent(&s.app, "zorch", &["--structured-if", PASS]),
        agent(
            &s.app,
            "w1",
            &[
                "--write", "a.txt=1", "--write", "b.txt=2", "--write", "c.txt=3",
            ],
        ),
    ];
    let mut cfg = config(&s);
    cfg.simple_file_limit = 2;
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    assert_eq!(
        store.task(t).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "review" && m.contains("the review passed it")),
        "{log:?}"
    );
}

#[tokio::test]
async fn a_simple_task_that_edits_a_file_another_running_task_owns_is_held() {
    let s = setup("lockedfile").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan shared work").unwrap().id;
    let simple = store.add_task("!quick quick fix").unwrap().id;
    let plan = serde_json::json!({
        "kind": "multi",
        "subtasks": [
            {"id": "one", "title": "One", "prompt": "Write shared.txt", "owns": ["shared.txt"],
             "preferred_agent": "w1", "acceptance": ["ok"]}
        ]
    })
    .to_string();
    let agents = vec![
        agent(
            &s.app,
            "zorch",
            &["--structured", &plan, "--structured-if", PASS],
        ),
        agent(
            &s.app,
            "w1",
            &["--write", "shared.txt=planned", "--sleep-ms", "6000"],
        ),
        agent(&s.app, "w2", &["--write", "shared.txt=quick"]),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let state = store.task(simple).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason }
            if reason.contains("shared.txt (owned by t")),
        "{state:?} {:?}",
        kinds(&store, simple)
    );
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("shared.txt")).unwrap(),
        "planned"
    );
}

#[tokio::test]
async fn a_run_that_fails_is_sent_back_with_its_output_and_can_still_merge() {
    let s = setup("runfail").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick flaky").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &[
            "--say",
            "compile error in shop",
            "--exit-code",
            "1",
            "--exit-code-if",
            "did not pass=0",
            "--write-if",
            "compile error in shop::fixed.txt=ok",
        ],
    )];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    assert_eq!(
        store.task(t).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert!(log.iter().any(|(k, _)| k == "run_failed"), "{log:?}");
    assert_eq!(log.iter().filter(|(k, _)| k == "retry").count(), 1);
    // The retry prompt carried the failed run's output.
    assert!(s.repo.join("fixed.txt").is_file(), "{log:?}");
}

#[tokio::test]
async fn a_failing_run_is_held_once_its_retries_are_used_up() {
    let s = setup("runfailcap").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick broken").unwrap().id;
    let agents = vec![agent(&s.app, "w1", &["--exit-code", "1"])];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason } if reason.contains("run failed")),
        "{state:?} {log:?}"
    );
    assert_eq!(log.iter().filter(|(k, _)| k == "retry").count(), 2);
    assert!(
        log.iter()
            .any(|(k, m)| k == "hold" && m.contains("no retries left")),
        "{log:?}"
    );
}

#[tokio::test]
async fn stray_files_are_sent_back_to_be_reverted() {
    let s = setup("stray").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan one file").unwrap().id;
    let plan = one_subtask_plan();
    let agents = vec![
        agent(
            &s.app,
            "zorch",
            &["--structured", &plan, "--structured-if", PASS],
        ),
        agent(
            &s.app,
            "w1",
            &[
                "--write",
                "a.txt=right",
                // Only the first prompt (the subtask itself) leaves a stray file behind.
                "--write-if",
                "Write a.txt::stray.txt=oops",
                "--remove-if",
                "Revert your changes::stray.txt",
            ],
        ),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let child = store.children(parent).unwrap()[0];
    let log = kinds(&store, child);
    assert_eq!(
        store.task(child).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert!(log.iter().any(|(k, _)| k == "ownership"), "{log:?}");
    assert!(!s.repo.join("stray.txt").exists());
    assert!(s.repo.join("a.txt").is_file());
}

// M2.10: what the person can do with held and failed tasks.

fn worktrees(s: &Setup) -> swarm_git::Worktrees {
    swarm_git::Worktrees::new(s.worktrees.clone()).unwrap()
}

async fn branches(repo: &std::path::Path) -> String {
    git(repo, &["branch", "--list", "swarm/*"]).await
}

async fn held_by_safety_net(tag: &str) -> (Setup, Store, swarm_core::TaskId) {
    let s = setup(tag).await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick tidy").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &[
            "--write", "a.txt=1", "--write", "b.txt=2", "--write", "c.txt=3",
        ],
    )];
    let mut cfg = config(&s);
    cfg.simple_file_limit = 2;
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    assert!(matches!(
        store.task(t).unwrap().unwrap().state(),
        TaskState::Held { .. }
    ));
    (s, store, t)
}

#[tokio::test]
async fn an_accepted_held_result_is_merged_without_the_safety_net_stopping_it_again() {
    let (s, mut store, t) = held_by_safety_net("accept").await;
    assert_eq!(
        swarm_engine::accept(&mut store, t).unwrap(),
        swarm_engine::Recovered::Accepted(t)
    );
    let mut cfg = config(&s);
    cfg.simple_file_limit = 2;
    let agents = vec![agent(&s.app, "w1", &["--say", "unused"])];
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    assert_eq!(
        store.task(t).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{:?}",
        kinds(&store, t)
    );
    assert!(s.repo.join("c.txt").is_file());
}

#[tokio::test]
async fn a_requeued_held_task_loses_its_attempt_and_runs_again() {
    let (s, mut store, t) = held_by_safety_net("requeue").await;
    let run = store.task_run(t).unwrap().unwrap();
    let recovered = swarm_engine::requeue(&mut store, &worktrees(&s), &s.repo, t)
        .await
        .unwrap();
    assert_eq!(recovered, swarm_engine::Recovered::Requeued(t));
    assert_eq!(store.task(t).unwrap().unwrap().state(), &TaskState::Queued);
    assert!(!run.worktree.exists());
    assert!(store.task_run(t).unwrap().is_none());
    assert_eq!(branches(&s.repo).await.trim(), "");

    let agents = vec![agent(&s.app, "w1", &["--write", "a.txt=small"])];
    let mut runner = Runner::new(config(&s), agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    assert_eq!(store.task(t).unwrap().unwrap().state(), &TaskState::Merged);
    assert!(!s.repo.join("c.txt").exists());
}

#[tokio::test]
async fn discarding_a_held_task_removes_its_attempt_and_fails_it() {
    let (s, mut store, t) = held_by_safety_net("discard").await;
    let run = store.task_run(t).unwrap().unwrap();
    swarm_engine::discard(&mut store, &worktrees(&s), &s.repo, t)
        .await
        .unwrap();
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Failed { reason } if reason == "discarded by you"),
        "{state:?}"
    );
    assert!(!run.worktree.exists());
    assert_eq!(branches(&s.repo).await.trim(), "");
    // Nothing more to do with it, and nothing left to accept.
    assert!(swarm_engine::accept(&mut store, t).is_err());
}

#[tokio::test]
async fn a_failed_task_is_submitted_again_as_a_new_task() {
    let s = setup("resubmit").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick fix the shop").unwrap().id;
    store
        .transition_task(
            t,
            TaskState::Failed {
                reason: "timed out".into(),
            },
        )
        .unwrap();
    let recovered = swarm_engine::requeue(&mut store, &worktrees(&s), &s.repo, t)
        .await
        .unwrap();
    let swarm_engine::Recovered::Resubmitted { from, new } = recovered else {
        panic!("{recovered:?}");
    };
    assert_eq!(from, t);
    let copy = store.task(new).unwrap().unwrap();
    assert_eq!(copy.prompt, "!quick fix the shop");
    assert_eq!(copy.state(), &TaskState::Queued);
    assert!(matches!(
        store.task(t).unwrap().unwrap().state(),
        TaskState::Failed { .. }
    ));
}

#[tokio::test]
async fn recovery_refuses_tasks_in_the_wrong_state() {
    let s = setup("wrongstate").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("queued one").unwrap().id;
    let err = swarm_engine::requeue(&mut store, &worktrees(&s), &s.repo, t)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is queued"), "{err}");
    assert!(swarm_engine::accept(&mut store, t).is_err());
    assert!(
        swarm_engine::discard(&mut store, &worktrees(&s), &s.repo, t)
            .await
            .is_err()
    );
    assert!(
        swarm_engine::accept(&mut store, swarm_core::TaskId(99))
            .unwrap_err()
            .to_string()
            .contains("does not exist")
    );
}

#[tokio::test]
async fn accepting_a_held_subtask_reopens_its_plan_which_then_merges() {
    let s = setup("acceptsub").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!plan one file").unwrap().id;
    let plan = one_subtask_plan();
    let failing = r#"reviewing a completed subtask={"verdict":"fail","reasons":["not yet"]}"#;
    let agents = vec![
        agent(
            &s.app,
            "zorch",
            &["--structured", &plan, "--structured-if", failing],
        ),
        agent(&s.app, "w1", &["--write", "a.txt=right"]),
    ];
    let mut cfg = config(&s);
    cfg.max_retries = 0;
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let child = store.children(parent).unwrap()[0];
    assert!(matches!(
        store.task(parent).unwrap().unwrap().state(),
        TaskState::Held { .. }
    ));

    swarm_engine::accept(&mut store, child).unwrap();
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Running
    );
    // The person accepted it; this time the orchestrator agrees.
    let agents = vec![
        agent(&s.app, "zorch", &["--structured-if", PASS]),
        agent(&s.app, "w1", &["--say", "unused"]),
    ];
    let mut runner = Runner::new(
        config(&s),
        agents,
        Some(AgentId::new("zorch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    assert_eq!(
        store.task(child).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{:?}",
        kinds(&store, child)
    );
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
}

#[tokio::test]
async fn recovery_never_touches_a_task_branch_in_another_repository() {
    let (s, mut store, t) = held_by_safety_net("otherrepo").await;
    let run = store.task_run(t).unwrap().unwrap();
    // Another repository that happens to have a branch with the same name.
    let other = s.repo.parent().unwrap().join("other repo");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-b", "main"]).await;
    git(&other, &["config", "user.email", "test@example.com"]).await;
    git(&other, &["config", "user.name", "Test"]).await;
    std::fs::write(other.join("README"), "other\n").unwrap();
    git(&other, &["add", "README"]).await;
    git(&other, &["commit", "-m", "init"]).await;
    git(&other, &["branch", &run.branch]).await;
    let other = dunce::canonicalize(other).unwrap();

    // The worktree still exists: it belongs to the game repo, so the other one is refused.
    let err = swarm_engine::requeue(&mut store, &worktrees(&s), &other, t)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("belongs to"), "{err}");
    assert!(run.worktree.exists());

    // The worktree is gone: nothing proves whose branch it is, so no branch is deleted.
    let wts = worktrees(&s);
    wts.unlock(&swarm_git::Worktree {
        repo: s.repo.clone(),
        path: run.worktree.clone(),
        branch: run.branch.clone(),
        task: t,
    })
    .await
    .ok();
    git(
        &s.repo,
        &[
            "worktree",
            "remove",
            "--force",
            &run.worktree.to_string_lossy(),
        ],
    )
    .await;
    swarm_engine::requeue(&mut store, &wts, &other, t)
        .await
        .unwrap();
    assert!(branches(&other).await.contains(&run.branch));
    assert!(branches(&s.repo).await.contains(&run.branch));
    assert_eq!(store.task(t).unwrap().unwrap().state(), &TaskState::Queued);
    assert!(
        kinds(&store, t)
            .iter()
            .any(|(k, m)| k == "warning" && m.contains("left for you to delete"))
    );
}

fn bug_lune_profile(s: &Setup) -> ProjectProfile {
    let exe = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
    let program = exe.to_string_lossy().replace('\\', "/");
    let path = s._tmp.0.join("bug-profile.toml");
    std::fs::write(
        &path,
        format!(
            r#"version = 1
name = "bug"
checks = []
[[lune_tests]]
dir = "tests"
pattern = "*.spec.luau"
program = "{program}"
"#
        ),
    )
    .unwrap();
    ProjectProfile::load(&path).unwrap()
}

async fn seed_buggy_repo(s: &Setup, code: &str) {
    std::fs::create_dir_all(s.repo.join("src")).unwrap();
    std::fs::create_dir_all(s.repo.join("tests")).unwrap();
    std::fs::write(s.repo.join("src/code.txt"), code).unwrap();
    std::fs::write(s.repo.join("tests/.keep"), "").unwrap();
    git(&s.repo, &["add", "src/code.txt", "tests/.keep"]).await;
    git(&s.repo, &["commit", "-m", "seed"]).await;
}

#[tokio::test]
async fn bug_mode_merges_when_new_test_fails_on_base_and_passes_on_task() {
    let s = setup("bug-ok").await;
    seed_buggy_repo(&s, "BUG\n").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick !bug fix the code bug").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &[
            "--write",
            "tests/repro.spec.luau=-- FAIL_IF src/code.txt contains BUG",
            "--write",
            "src/code.txt=ok",
        ],
    )];
    let mut cfg = config(&s);
    cfg.profile = bug_lune_profile(&s);
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    assert_eq!(
        store.task(t).unwrap().unwrap().state(),
        &TaskState::Merged,
        "{log:?}"
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("src/code.txt")).unwrap(),
        "ok"
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "verify" && m.contains("bug-proof") && m.contains("passed")),
        "{log:?}"
    );
}

#[tokio::test]
async fn bug_mode_holds_when_new_test_already_passes_on_base() {
    let s = setup("bug-pass-base").await;
    seed_buggy_repo(&s, "ok\n").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick !bug fix nothing").unwrap().id;
    let agents = vec![agent(
        &s.app,
        "w1",
        &[
            "--write",
            "tests/repro.spec.luau=-- FAIL_IF src/code.txt contains BUG",
            "--write",
            "src/code.txt=still-ok",
        ],
    )];
    let mut cfg = config(&s);
    cfg.profile = bug_lune_profile(&s);
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason } if reason.contains("passed on base")),
        "{state:?} {log:?}"
    );
    assert!(
        log.iter()
            .any(|(k, m)| k == "verify" && m.contains("bug-proof") && m.contains("passed on base")),
        "{log:?}"
    );
}

#[tokio::test]
async fn bug_mode_holds_when_no_test_file_changed() {
    let s = setup("bug-no-test").await;
    seed_buggy_repo(&s, "BUG\n").await;
    let mut store = Store::open(&s.db).unwrap();
    let t = store.add_task("!quick !bug fix without a test").unwrap().id;
    let agents = vec![agent(&s.app, "w1", &["--write", "src/code.txt=ok"])];
    let mut cfg = config(&s);
    cfg.profile = bug_lune_profile(&s);
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    let log = kinds(&store, t);
    let state = store.task(t).unwrap().unwrap().state().clone();
    assert!(
        matches!(&state, TaskState::Held { reason } if reason.contains("test file")),
        "{state:?} {log:?}"
    );
    assert!(
        log.iter().any(|(k, m)| k == "verify"
            && m.contains("bug-proof")
            && m.contains("no changed test")),
        "{log:?}"
    );
}

fn best_profile(setup: &Setup) -> ProjectProfile {
    let path = setup._tmp.0.join("best-of.toml");
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let program = serde_json::to_string(exe.to_str().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("version = 1\nname = \"best-of\"\n[[checks]]\nprogram = {program}\nargs = [\"run\", \"result.txt\"]\n"),
    ).unwrap();
    ProjectProfile::load(path).unwrap()
}

fn best_workers(setup: &Setup, results: [&str; 3]) -> Vec<RunnerAgent> {
    [
        ("worker-a", ProviderKind::Claude),
        ("worker-b", ProviderKind::Codex),
        ("worker-c", ProviderKind::Cursor),
    ]
    .into_iter()
    .zip(results)
    .map(|((id, kind), result)| {
        agent_with_provider(
            &setup.app,
            id,
            &["--write", &format!("result.txt={result}")],
            kind,
        )
    })
    .collect()
}

async fn assert_best_cleaned(setup: &Setup, store: &Store, group: TaskId) {
    assert!(
        git(&setup.repo, &["branch", "--list", "swarm/*"])
            .await
            .is_empty()
    );
    for candidate in store.best_candidates(group).unwrap() {
        assert!(!setup.worktrees.join(candidate.task.to_string()).exists());
        assert!(
            store
                .events_for_task(candidate.task)
                .unwrap()
                .iter()
                .any(|event| {
                    event.kind == "branch" && event.message.starts_with("deleted swarm/")
                })
        );
    }
}

#[tokio::test]
async fn best_of_selects_only_verified_candidates_and_reasks_once() {
    let s = setup("best_of_select").await;
    let mut store = Store::open(&s.db).unwrap();
    let group = store.add_task("!best3 !light write result.txt").unwrap().id;
    let mut cfg = config(&s);
    cfg.profile = best_profile(&s);
    let mut agents = best_workers(&s, ["first", "FAIL", "winner"]);
    // Three different worker providers win the slots. Match the second prompt before the
    // original template because a provider without a session may receive both in one prompt.
    let id = TaskId(group.0 + 3);
    let correction = format!(r#"Your selection was rejected={{"candidate":"{id}"}}"#);
    let invalid = format!(
        r#"selecting one candidate={{"candidate":"{}"}}"#,
        TaskId(group.0 + 2)
    );
    agents.push(agent(
        &s.app,
        "worker-aa",
        &["--structured-if", &correction, "--structured-if", &invalid],
    ));
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("worker-aa").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    assert_eq!(
        store.task(group).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("result.txt")).unwrap(),
        "winner"
    );
    let attempts = store.attempts_for_task(group).unwrap();
    let workers: Vec<_> = attempts
        .iter()
        .filter(|attempt| attempt.role == RunRole::Worker)
        .collect();
    assert_eq!(workers.len(), 3);
    assert!(
        workers
            .iter()
            .all(|attempt| attempt.tier == EffortTier::Light)
    );
    assert_eq!(
        workers
            .iter()
            .filter(|attempt| attempt.outcome == RunOutcome::FailedChecks)
            .count(),
        1
    );
    let reviews: Vec<_> = attempts
        .iter()
        .filter(|attempt| attempt.role == RunRole::Review)
        .map(|a| a.outcome)
        .collect();
    assert_eq!(reviews, [RunOutcome::Rejected, RunOutcome::Passed]);
    assert_best_cleaned(&s, &store, group).await;
}

#[tokio::test]
async fn best_of_all_failed_checks_reports_every_candidate() {
    let s = setup("best_of_fail").await;
    let mut store = Store::open(&s.db).unwrap();
    let group = store.add_task("!quick !best3 write result.txt").unwrap().id;
    let mut cfg = config(&s);
    cfg.profile = best_profile(&s);
    let mut runner = Runner::new(
        cfg,
        best_workers(&s, ["FAIL"; 3]),
        None,
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let task = store.task(group).unwrap().unwrap();
    assert!(matches!(task.state(), TaskState::Failed { .. }));
    let reason = task.state().reason().unwrap();
    let candidates = store.best_candidates(group).unwrap();
    assert_eq!(candidates.len(), 3);
    for candidate in candidates {
        assert!(reason.contains(&format!("{}:", candidate.task)), "{reason}");
        assert_eq!(
            store.worker_outcome(candidate.task).unwrap(),
            Some(RunOutcome::FailedChecks)
        );
    }
    assert_best_cleaned(&s, &store, group).await;
}

#[tokio::test]
async fn best_of_manual_pick_merges_after_runner_restart() {
    let s = setup("best_of_manual").await;
    let mut store = Store::open(&s.db).unwrap();
    let group = store.add_task("!best3 write result.txt").unwrap().id;
    let mut cfg = config(&s);
    cfg.profile = best_profile(&s);
    let agents = best_workers(&s, ["first", "FAIL", "picked"]);
    let mut runner =
        Runner::new(cfg.clone(), agents.clone(), None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    drop(runner);

    let task = store.task(group).unwrap().unwrap();
    assert!(matches!(task.state(), TaskState::Held { .. }));
    let candidates = store.best_candidates(group).unwrap();
    let invalid = candidates
        .iter()
        .find(|candidate| candidate.checks.is_none())
        .unwrap();
    let winner = candidates.last().unwrap().task;
    assert!(swarm_engine::pick_candidate(&mut store, group, invalid.task).is_err());
    swarm_engine::pick_candidate(&mut store, group, winner).unwrap();
    assert!(swarm_engine::pick_candidate(&mut store, group, winner).is_err());
    let mut runner = Runner::new(cfg, agents, None, CancellationToken::new()).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    assert_eq!(
        store.task(group).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("result.txt")).unwrap(),
        "picked"
    );
    assert_best_cleaned(&s, &store, group).await;
}

#[tokio::test]
async fn best_of_plan_keeps_ownership_and_honors_manual_profile() {
    let s = setup("best_of_plan").await;
    let mut store = Store::open(&s.db).unwrap();
    let parent = store.add_task("!heavy !best2 !plan add a.txt").unwrap().id;
    let plan = one_subtask_plan();
    let agents = vec![
        agent(&s.app, "z-orch", &["--structured", &plan]),
        agent_with_provider(
            &s.app,
            "w1",
            &["--write", "a.txt=right"],
            ProviderKind::Codex,
        ),
        agent_with_provider(
            &s.app,
            "w2",
            &["--write", "outside.txt=stray"],
            ProviderKind::Cursor,
        ),
    ];
    let mut cfg = config(&s);
    let profile = s._tmp.0.join("manual profile.toml");
    std::fs::write(
        &profile,
        "version = 1\nname = \"manual\"\n[review.by_type]\nbest_of = false\n",
    )
    .unwrap();
    cfg.profile = ProjectProfile::load(profile).unwrap();
    let mut runner = Runner::new(
        cfg,
        agents,
        Some(AgentId::new("z-orch").unwrap()),
        CancellationToken::new(),
    )
    .unwrap();
    runner.run_until_idle(&mut store).await.unwrap();

    let group = store.children(parent).unwrap()[0];
    assert!(matches!(
        store.task(group).unwrap().unwrap().state(),
        TaskState::Held { .. }
    ));
    let candidates = store.best_candidates(group).unwrap();
    let winner = candidates
        .iter()
        .find(|candidate| candidate.checks.is_some())
        .unwrap()
        .task;
    let loser = candidates
        .iter()
        .find(|candidate| candidate.checks.is_none())
        .unwrap()
        .task;
    assert!(
        store
            .task(loser)
            .unwrap()
            .unwrap()
            .state()
            .reason()
            .unwrap()
            .contains("outside.txt")
    );

    let overlap = store.add_task("!quick also edit a.txt").unwrap().id;
    runner.step(&mut store).await.unwrap();
    assert_eq!(
        store.task(overlap).unwrap().unwrap().state(),
        &TaskState::Queued
    );
    store
        .transition_task(
            overlap,
            TaskState::Failed {
                reason: "test finished".into(),
            },
        )
        .unwrap();

    swarm_engine::pick_candidate(&mut store, group, winner).unwrap();
    runner.run_until_idle(&mut store).await.unwrap();
    assert_eq!(
        store.task(parent).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert_eq!(
        std::fs::read_to_string(s.repo.join("a.txt")).unwrap(),
        "right"
    );
    assert!(!s.repo.join("outside.txt").exists());
    assert_best_cleaned(&s, &store, group).await;
}
