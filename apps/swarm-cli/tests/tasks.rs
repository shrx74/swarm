//! CLI task inbox and board tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::Duration;

use swarm_platform::process::{self, ProcessSpec, Stream};
use tokio_util::sync::CancellationToken;

struct DataDir(PathBuf);

impl DataDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("swarm tasks {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn swarm(data: &DataDir, args: &[&str]) -> Output {
    let spec = ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(30))
        .arg("--data-dir")
        .arg(&data.0)
        .args(args);
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    let pick = |stream: Stream| {
        lines
            .iter()
            .filter(|line| line.stream == stream)
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    Output {
        code: outcome.exit_code,
        stdout: pick(Stream::Stdout),
        stderr: pick(Stream::Stderr),
    }
}

#[tokio::test]
async fn watch_once_prints_the_board_to_stdout() {
    let data = DataDir::new("watch once");
    let out = swarm(
        &data,
        &["agent", "add", "codex", "worker", "--orchestrator"],
    )
    .await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let out = swarm(&data, &["task", "submit", "fix the shop"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = swarm(&data, &["watch", "--once"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout.lines().filter(|line| *line == "Agents").count(),
        1
    );
    assert!(out.stdout.contains("worker codex busy 0/1 [orchestrator]"));
    assert!(out.stdout.contains("$0.0000 (estimate)"));
    assert!(out.stdout.contains("  queued\n    t1  fix the shop"));
    assert!(out.stdout.contains("Recent events"));
    assert!(!out.stdout.contains('\x1b'));
}

#[tokio::test]
async fn submit_returns_immediately_and_can_be_repeated() {
    let data = DataDir::new("spam");
    let started = std::time::Instant::now();
    for n in 1..=5 {
        let word = n.to_string();
        let out = swarm(&data, &["task", "submit", "fix", &word]).await;
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert!(out.stdout.contains("Queued t"), "{}", out.stdout);
    }
    // Five submits must not wait on an agent.
    assert!(started.elapsed() < Duration::from_secs(20));

    let out = swarm(&data, &["task", "list", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let rows: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["state"], "queued");
    assert_eq!(rows[0]["prompt"], "fix 1");
    assert_eq!(rows[4]["prompt"], "fix 5");
    assert!(rows[0]["id"].as_u64().unwrap() < rows[4]["id"].as_u64().unwrap());

    let out = swarm(&data, &["task", "submit"]).await;
    assert_ne!(out.code, Some(0));
}

#[tokio::test]
async fn cancel_stops_a_queued_task_and_refuses_finished_ones() {
    let data = DataDir::new("cancel");
    let out = swarm(&data, &["task", "submit", "never", "mind"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = swarm(&data, &["task", "cancel", "t1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("Cancelled t1"), "{}", out.stdout);

    let out = swarm(&data, &["task", "list", "--json"]).await;
    let rows: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(rows[0]["state"], "failed");
    assert_eq!(rows[0]["reason"], "cancelled before it started");

    // Already finished: nothing to cancel.
    let out = swarm(&data, &["task", "cancel", "1"]).await;
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("nothing to cancel"), "{}", out.stderr);

    let out = swarm(&data, &["task", "cancel", "t99"]).await;
    assert_ne!(out.code, Some(0));
    let out = swarm(&data, &["task", "cancel", "banana"]).await;
    assert_ne!(out.code, Some(0));
}

#[tokio::test]
async fn cancel_asks_the_owner_of_a_running_task() {
    let data = DataDir::new("cancel running");
    let out = swarm(&data, &["task", "submit", "long", "job"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    // Pretend another `task run` has started it.
    {
        let mut store = swarm_store::Store::open(&data.0.join(swarm_store::DB_FILE)).unwrap();
        store
            .transition_task(swarm_core::TaskId(1), swarm_core::TaskState::Running)
            .unwrap();
    }
    let out = swarm(&data, &["task", "cancel", "t1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("Asked t1 to stop"), "{}", out.stdout);
    let out = swarm(&data, &["task", "cancel", "t1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("already been asked"), "{}", out.stdout);

    let store = swarm_store::Store::open(&data.0.join(swarm_store::DB_FILE)).unwrap();
    assert!(store.cancel_requested(swarm_core::TaskId(1)).unwrap());
}

#[tokio::test]
async fn conflicts_prints_warnings_and_records_events() {
    use swarm_core::{AgentId, ProviderKind, TaskState};
    use swarm_store::{DB_FILE, NewAgent, Store, TaskRun};

    async fn git(repo: &std::path::Path, args: &[&str]) {
        let spec = ProcessSpec::new("git", Duration::from_secs(30))
            .cwd(repo)
            .args(args);
        let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
            .await
            .unwrap();
        assert!(outcome.success(), "git {args:?}: {lines:?}");
    }

    let data = DataDir::new("conflicts");
    let repo = data.0.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    git(&repo, &["config", "commit.gpgsign", "false"]).await;
    let asset = repo.join("a.luau");
    std::fs::write(&asset, "base\n").unwrap();
    git(&repo, &["add", "a.luau"]).await;
    git(&repo, &["commit", "-m", "base"]).await;
    git(&repo, &["switch", "-c", "task-branch"]).await;
    std::fs::write(&asset, "task edit\n").unwrap();
    git(&repo, &["commit", "-am", "task edit"]).await;
    git(&repo, &["switch", "main"]).await;
    std::fs::write(&asset, "main edit\n").unwrap();
    git(&repo, &["commit", "-am", "main edit"]).await;
    git(&repo, &["branch", "preview-target", "task-branch"]).await;

    let id = {
        let mut store = Store::open(&data.0.join(DB_FILE)).unwrap();
        let agent = AgentId::new("worker").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
            .unwrap();
        let id = store.add_task("edit a.luau").unwrap().id;
        store.transition_task(id, TaskState::Running).unwrap();
        store
            .set_task_run(&TaskRun {
                task: id,
                agent,
                worktree: repo.clone(),
                branch: "task-branch".into(),
                session_id: None,
            })
            .unwrap();
        id
    };

    let repo = repo.to_str().unwrap();
    let out = swarm(&data, &["task", "conflicts", "--repo", repo]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, format!("{id} conflicts with main in: a.luau"));
    let out = swarm(&data, &["task", "conflicts", "--repo", repo, "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!([{ "a": id.0, "b": null, "paths": ["a.luau"] }])
    );
    let out = swarm(
        &data,
        &[
            "task",
            "conflicts",
            "--repo",
            repo,
            "--target",
            "preview-target",
        ],
    )
    .await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, "no conflicts");

    let store = Store::open(&data.0.join(DB_FILE)).unwrap();
    let events = store.events_for_task(id).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|event| event.kind == "conflict_warning"));
}

#[tokio::test]
async fn pick_queues_one_verified_candidate_for_merge() {
    use swarm_core::TaskState;
    use swarm_store::{DB_FILE, Store};

    let data = DataDir::new("pick");
    let result = swarm(&data, &["task", "submit", "!best2", "choose"]).await;
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    let mut store = Store::open(&data.0.join(DB_FILE)).unwrap();
    let task = store.tasks().unwrap()[0].id;
    let candidates = store.start_best_group(task, 2).unwrap();
    for id in &candidates {
        store.transition_task(*id, TaskState::Running).unwrap();
        store.transition_task(*id, TaskState::Reviewing).unwrap();
    }
    store
        .pass_best_candidate(candidates[1], "1 check passed", None)
        .unwrap();
    store
        .transition_task(
            task,
            TaskState::Held {
                reason: "pick".into(),
            },
        )
        .unwrap();

    let task_arg = task.to_string();
    let invalid_arg = candidates[0].to_string();
    let out = swarm(&data, &["task", "pick", &task_arg, &invalid_arg]).await;
    assert_ne!(out.code, Some(0));
    let winner_arg = candidates[1].to_string();
    let out = swarm(&data, &["task", "pick", &task_arg, &winner_arg]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        store.task(task).unwrap().unwrap().state(),
        &TaskState::Reviewing
    );
    assert!(
        store
            .best_candidate(candidates[1])
            .unwrap()
            .unwrap()
            .selected
    );
}
