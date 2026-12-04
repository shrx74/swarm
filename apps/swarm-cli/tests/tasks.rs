//! M2.2: `task submit` returns immediately and can be called again and again.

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
