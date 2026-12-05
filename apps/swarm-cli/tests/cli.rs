//! M1.13: the `swarm-cli agent` commands through the real binary (no provider CLI is started).

// Test-only file: helpers may panic on unexpected results.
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

/// A data folder outside the temp folder (Swarm refuses one inside it).
struct DataDir(PathBuf);

impl DataDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("swarm cli {tag} {}", std::process::id()));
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

#[tokio::test]
async fn doctor_reports_tool_status_and_only_requires_git() {
    let dir = DataDir::new("doctor");
    let bin = dir.0.join("bin");
    let repo = dir.0.join("game repo");
    let data = dir.0.join("unused data");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir(&repo).unwrap();

    let run = |json: bool| {
        let mut spec = ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(20))
            .arg("--data-dir")
            .arg(&data)
            .arg("doctor")
            .arg("--repo")
            .arg(&repo)
            .env("PATH", &bin);
        if json {
            spec = spec.arg("--json");
        }
        process::run_collect(spec, CancellationToken::new())
    };

    let (outcome, lines) = run(true).await.unwrap();
    assert_eq!(outcome.exit_code, Some(1), "{lines:?}");
    let stdout = lines
        .iter()
        .filter(|line| line.stream == Stream::Stdout)
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let report: swarm_engine::doctor::DoctorReport = serde_json::from_str(&stdout).unwrap();
    assert!(report.git_failed());
    assert_eq!(report.problem_count(), 8);

    let fake = swarm_testkit::fake_agent_exe().expect("build swarm-testkit --bins before testing");
    let git = bin.join(format!("git{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(fake, git).unwrap();
    // The fake answers --version successfully, but its banner is not a Git version.
    let (outcome, lines) = run(false).await.unwrap();
    assert_eq!(outcome.exit_code, Some(0), "{lines:?}");
    assert!(lines.iter().any(|line| {
        line.stream == Stream::Stdout && line.text.starts_with("git") && line.text.contains("warn")
    }));
    assert!(
        lines
            .iter()
            .any(|line| line.stream == Stream::Stdout && line.text == "8 problems")
    );
    assert!(!data.exists());
}

#[tokio::test]
async fn usage_shows_each_agent_and_estimate_label() {
    use swarm_core::AgentId;
    use swarm_store::{DB_FILE, Store, UsageRecord};

    let data = DataDir::new("usage");
    for (provider, id) in [
        ("codex", "codex-1"),
        ("claude", "claude-1"),
        ("cursor", "cursor-1"),
    ] {
        let out = swarm(&data, &["agent", "add", provider, id]).await;
        assert_eq!(out.code, Some(0), "{}", out.stderr);
    }
    let store = Store::open(&data.0.join(DB_FILE)).unwrap();
    let task = store.add_task("record usage").unwrap();
    store
        .record_usage(
            task.id,
            &AgentId::new("codex-1").unwrap(),
            &UsageRecord {
                input_tokens: Some(40),
                output_tokens: Some(10),
                cost_usd_micros: Some(12_350),
                ..UsageRecord::default()
            },
        )
        .unwrap();
    drop(store);

    let out = swarm(
        &data,
        &["agent", "budget", "codex-1", "--7d", "100", "--5h", "50"],
    )
    .await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = swarm(&data, &["usage"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    for id in ["codex-1", "claude-1", "cursor-1"] {
        assert!(out.stdout.contains(id), "{}", out.stdout);
    }
    assert!(out.stdout.contains("estimate"), "{}", out.stdout);
    assert!(
        out.stdout.contains("of 7d budget used (estimate)"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("claude: ok"), "{}", out.stdout);
    assert!(out.stdout.contains("no budget set"), "{}", out.stdout);

    let out = swarm(&data, &["usage", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let rows: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert!(rows.is_array(), "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "codex-1" && r["remaining"]["kind"] == "budget"),
        "{rows}"
    );

    // `agent usage` shares the same view.
    let out = swarm(&data, &["agent", "usage"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("codex-1"), "{}", out.stdout);
    assert!(out.stdout.contains("estimate"), "{}", out.stdout);
}

async fn swarm(data: &DataDir, args: &[&str]) -> Output {
    let spec = ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(60))
        .arg("--data-dir")
        .arg(&data.0)
        .args(args);
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    let pick = |s: Stream| {
        lines
            .iter()
            .filter(|l| l.stream == s)
            .map(|l| l.text.as_str())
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
async fn add_list_and_remove_agents() {
    let data = DataDir::new("flow");
    let out = swarm(&data, &["agent", "list"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("No agents yet"), "{}", out.stdout);

    let out = swarm(&data, &["agent", "add", "claude", "claude-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stdout.contains("It is the orchestrator."),
        "{}",
        out.stdout
    );
    assert!(data.0.join("profiles").join("claude-1").is_dir());

    let out = swarm(
        &data,
        &[
            "agent",
            "add",
            "codex",
            "codex-1",
            "--cap",
            "2",
            "--model",
            "gpt-5",
            "--name",
            "Codex (work)",
        ],
    )
    .await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(!out.stdout.contains("orchestrator"), "{}", out.stdout);

    let out = swarm(&data, &["agent", "list", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["id"], "claude-1");
    assert_eq!(list[0]["orchestrator"], true);
    assert_eq!(list[1]["name"], "Codex (work)");
    assert_eq!(list[1]["concurrency_cap"], 2);
    assert_eq!(list[1]["model"], "gpt-5");

    let out = swarm(&data, &["agent", "list"]).await;
    assert!(out.stdout.starts_with("ID"), "{}", out.stdout);
    assert!(out.stdout.contains("orchestrator"), "{}", out.stdout);

    // Without a terminal to confirm in, removing needs --yes.
    let out = swarm(&data, &["agent", "remove", "codex-1"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("--yes"), "{}", out.stderr);
    assert!(data.0.join("profiles").join("codex-1").is_dir());

    let out = swarm(&data, &["agent", "remove", "codex-1", "--yes"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(!data.0.join("profiles").join("codex-1").exists());

    let out = swarm(&data, &["agent", "remove", "claude-1", "--keep-profile"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("there is none now"), "{}", out.stdout);
    assert!(data.0.join("profiles").join("claude-1").is_dir());

    let out = swarm(&data, &["agent", "list", "--json"]).await;
    assert_eq!(out.stdout.trim(), "[]");
}

#[tokio::test]
async fn bad_input_is_refused() {
    let data = DataDir::new("refuse");
    let out = swarm(&data, &["agent", "add", "claude", "c1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = swarm(&data, &["agent", "add", "codex", "c1"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("already exists"), "{}", out.stderr);

    for args in [
        ["agent", "add", "gemini", "g1"].as_slice(),
        &["agent", "add", "claude", "bad id"],
        &["agent", "add", "claude", "c2", "--cap", "0"],
    ] {
        let out = swarm(&data, args).await;
        assert_ne!(out.code, Some(0), "{args:?}");
    }
    let out = swarm(&data, &["agent", "add", "claude", "c3", "--model", "--x"]).await;
    assert_ne!(out.code, Some(0));
    // A failed add leaves no profile folder behind.
    let out = swarm(&data, &["agent", "add", "claude", "c4", "--cap", "99"]).await;
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(!data.0.join("profiles").join("c4").exists());

    let out = swarm(&data, &["agent", "remove", "ghost", "--yes"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("no agent named"), "{}", out.stderr);
}

#[tokio::test]
async fn a_second_machine_wide_agent_is_refused() {
    let data = DataDir::new("machinewide");
    let out = swarm(&data, &["agent", "add", "agy", "agy-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("per OS user"), "{}", out.stdout);
    let out = swarm(&data, &["agent", "add", "antigravity", "agy-2"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("agy-1"), "{}", out.stderr);
    assert!(!data.0.join("profiles").join("agy-2").exists());
    // Per-profile providers can have several.
    for id in ["cursor-1", "cursor-2"] {
        let out = swarm(&data, &["agent", "add", "cursor", id]).await;
        assert_eq!(out.code, Some(0), "{}", out.stderr);
    }
}

#[tokio::test]
async fn agent_orchestrator_switches_clears_and_refuses_unknown() {
    let data = DataDir::new("orch");
    let out = swarm(&data, &["agent", "add", "claude", "claude-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let out = swarm(&data, &["agent", "add", "codex", "codex-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = swarm(&data, &["agent", "list", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(list[0]["id"], "claude-1");
    assert_eq!(list[0]["orchestrator"], true);
    assert_eq!(list[1]["orchestrator"], false);

    let out = swarm(&data, &["agent", "orchestrator", "codex-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stdout.contains("Orchestrator is now codex-1") && out.stdout.contains("was claude-1"),
        "{}",
        out.stdout
    );

    let out = swarm(&data, &["agent", "list", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let list = list.as_array().unwrap();
    let claude = list.iter().find(|a| a["id"] == "claude-1").unwrap();
    let codex = list.iter().find(|a| a["id"] == "codex-1").unwrap();
    assert_eq!(claude["orchestrator"], false);
    assert_eq!(codex["orchestrator"], true);

    let out = swarm(&data, &["agent", "orchestrator", "--none"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stdout.contains("Cleared the orchestrator") && out.stdout.contains("codex-1"),
        "{}",
        out.stdout
    );

    let out = swarm(&data, &["agent", "list", "--json"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|a| a["orchestrator"] == false),
        "{}",
        out.stdout
    );

    let out = swarm(&data, &["agent", "orchestrator", "ghost"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("no agent named"), "{}", out.stderr);
}

#[tokio::test]
async fn a_data_folder_in_temp_is_refused() {
    let dir = std::env::temp_dir().join(format!("swarm cli temp {}", std::process::id()));
    let spec = ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(60))
        .arg("--data-dir")
        .arg(&dir)
        .args(["agent", "list"]);
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.exit_code, Some(1));
    assert!(lines.iter().any(|l| l.text.contains("temp")), "{lines:?}");
    assert!(!dir.exists());
}

#[tokio::test]
async fn data_remove_previews_without_yes_and_deletes_with_yes() {
    let data = DataDir::new("data-remove");
    let out = swarm(&data, &["agent", "add", "claude", "claude-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let out = swarm(&data, &["agent", "add", "codex", "codex-1"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(data.0.join("swarm.db").is_file());
    assert!(data.0.join("profiles").join("claude-1").is_dir());

    let out = swarm(&data, &["data", "remove"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("Will delete:"), "{}", out.stdout);
    let leaf = data.0.file_name().expect("data dir leaf").to_string_lossy();
    assert!(
        out.stdout.contains(leaf.as_ref()),
        "stdout should include {:?}: {}",
        leaf,
        out.stdout
    );
    assert!(out.stdout.contains("agent profiles: 2"), "{}", out.stdout);
    assert!(out.stdout.contains("Nothing deleted"), "{}", out.stdout);
    assert!(data.0.join("swarm.db").is_file());
    assert!(data.0.join("profiles").join("claude-1").is_dir());

    let out = swarm(&data, &["data", "remove", "--yes"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("Deleted data folder"), "{}", out.stdout);
    assert!(!data.0.exists());
}

#[tokio::test]
async fn data_remove_refuses_a_folder_without_swarm_markers() {
    let data = DataDir::new("data-refuse");
    std::fs::create_dir_all(&data.0).unwrap();
    std::fs::write(data.0.join("notes.txt"), b"not swarm").unwrap();
    let out = swarm(&data, &["data", "remove", "--yes"]).await;
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("does not look like a Swarm data folder"),
        "{}",
        out.stderr
    );
    assert!(data.0.join("notes.txt").is_file());
}
