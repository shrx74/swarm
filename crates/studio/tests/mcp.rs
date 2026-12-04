//! M11.1: `swarm-studio` MCP client against `fake-agent mcp`.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use swarm_studio::{StudioClient, StudioError, StudioInstance, StudioLaunch};

fn fake_agent() -> PathBuf {
    swarm_testkit::fake_agent_exe()
        .expect("fake-agent binary not found; build swarm-testkit or run `cargo test --workspace`")
}

fn launch(extra_args: &[&str]) -> StudioLaunch {
    let mut args = vec!["mcp"];
    args.extend_from_slice(extra_args);
    StudioLaunch::custom(fake_agent(), args)
}

/// Whether a process with this pid is still running. Test-only, mirrors `testkit/tests/process.rs`.
fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

async fn wait_until_dead(pid: u32) -> bool {
    for _ in 0..50 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn handshake_and_list_tools() {
    let mut client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let info = client.server_info().expect("serverInfo returned");
    assert_eq!(
        info.get("name").and_then(|v| v.as_str()),
        Some("fake-studio-mcp")
    );

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"list_roblox_studios"), "{names:?}");
    assert!(names.contains(&"execute_luau"), "{names:?}");
    assert!(names.contains(&"start_stop_play"), "{names:?}");
    assert!(names.contains(&"get_console_output"), "{names:?}");
    assert!(names.contains(&"screen_capture"), "{names:?}");
    assert!(names.contains(&"get_studio_state"), "{names:?}");

    client.close().await;
}

#[tokio::test]
async fn list_studios_returns_both() {
    let mut client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let studios = client.list_studios().await.unwrap();
    assert_eq!(
        studios,
        vec![
            StudioInstance {
                id: "studio-1".into(),
                name: "MyGame.rbxl".into(),
                mode: Some("Edit".into()),
                state: Some("Ready".into()),
            },
            StudioInstance {
                id: "studio-2".into(),
                name: "TestPlace.rbxl".into(),
                mode: Some("Play".into()),
                state: Some("Running".into()),
            },
        ]
    );
    client.close().await;
}

#[tokio::test]
async fn call_on_passes_studio_id() {
    let mut client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let result = client
        .call_on(
            "studio-1",
            "execute_luau",
            json!({ "code": "return 2 + 2" }),
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.text, vec!["return 2 + 2"]);
    client.close().await;
}

#[tokio::test]
async fn missing_studio_id_surfaces_as_tool_error() {
    let mut client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let err = client
        .call_tool("execute_luau", json!({ "code": "return 1" }))
        .await
        .unwrap_err();
    match err {
        StudioError::Tool {
            tool,
            code,
            message,
        } => {
            assert_eq!(tool, "execute_luau");
            assert_eq!(code, Some(-32602));
            assert!(message.contains("studio_id"), "{message}");
        }
        other => panic!("expected StudioError::Tool, got {other:?}"),
    }
    client.close().await;
}

#[tokio::test]
async fn junk_line_before_answer_is_skipped() {
    let mut client = StudioClient::connect(launch(&["--junk-first"]), Duration::from_secs(10))
        .await
        .unwrap();
    let studios = client.list_studios().await.unwrap();
    assert_eq!(studios.len(), 2);
    client.close().await;
}

#[tokio::test]
async fn server_exit_gives_clear_error() {
    let err = StudioClient::connect(launch(&["--exit-immediately"]), Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StudioError::ServerClosed { .. }),
        "expected ServerClosed, got {err:?}"
    );
    assert!(err.to_string().contains("exited"), "{err}");

    let mut client = StudioClient::connect(launch(&["--exit-after-init"]), Duration::from_secs(10))
        .await
        .unwrap();
    let err = client.list_studios().await.unwrap_err();
    assert!(
        matches!(err, StudioError::ServerClosed { .. }),
        "expected ServerClosed, got {err:?}"
    );
}

#[tokio::test]
async fn no_answer_times_out() {
    let started = Instant::now();
    let err = StudioClient::connect(launch(&["--never-answer"]), Duration::from_millis(250))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StudioError::Timeout { ref method, .. } if method == "initialize"),
        "expected Timeout on initialize, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn dropping_client_kills_server() {
    let client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let pid = client.pid().expect("server pid");
    assert!(pid_alive(pid), "server {pid} should be running before drop");

    drop(client);
    assert!(
        wait_until_dead(pid).await,
        "server {pid} survived dropping StudioClient"
    );
}

#[tokio::test]
async fn close_kills_server_and_rejects_further_calls() {
    let mut client = StudioClient::connect(launch(&[]), Duration::from_secs(10))
        .await
        .unwrap();
    let pid = client.pid().expect("server pid");
    assert!(pid_alive(pid));

    client.close().await;
    assert!(wait_until_dead(pid).await, "server {pid} survived close()");

    let err = client.list_tools().await.unwrap_err();
    assert!(matches!(err, StudioError::Closed), "{err:?}");
}
