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
