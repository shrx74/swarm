//! Task previews use fake-agent as Rojo. The fixture can listen on the generated servePort.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_cli::{Cli, preview};
use swarm_core::{AgentId, ProviderKind, TaskId, TaskState};
use swarm_engine::preview::{DEFAULT_PROJECT_FILE, PREVIEW_PROJECT_FILE, STALE_PREVIEW_REMOVED};
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_store::{NewAgent, TaskRun};
use tokio_util::sync::CancellationToken;

struct Fixture {
    cli: Cli,
    worktree: PathBuf,
    id: TaskId,
    // Dropped after the SQLite connection closes.
    root: TempDir,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("task preview {tag} {}", std::process::id()));
        let worktree = root.join("worktree");
        let app = AppDirs::new(root.join("data"), &root.join("temp")).unwrap();
        let cli = Cli::open(app, swarm_cli::real_providers()).unwrap();
        let id = cli.store.add_task("edit the shop").unwrap().id;
        Self {
            root: TempDir(root),
            worktree,
            cli,
            id,
        }
    }

    fn record_run(&mut self) {
        let agent = AgentId::new("worker").unwrap();
        self.cli
            .store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
            .unwrap();
        self.cli
            .store
            .transition_task(self.id, TaskState::Running)
            .unwrap();
        self.cli
            .store
            .set_task_run(&TaskRun {
                task: self.id,
                agent,
                worktree: self.worktree.clone(),
                branch: "swarm/task-preview".into(),
                session_id: None,
            })
            .unwrap();
    }

    fn preview_events(&self) -> Vec<String> {
        self.cli
            .store
            .events_for_task(self.id)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "preview")
            .map(|event| event.message)
            .collect()
    }
}

fn fake_rojo() -> String {
    swarm_testkit::fake_agent_exe()
        .expect("build swarm-testkit's fake-agent")
        .into_os_string()
        .into_string()
        .unwrap()
}

/// Bind a loopback port below 32768, outside the OS ephemeral range (Linux 32768–60999,
/// Windows 49152–65535). Ports from `bind(0)` come from that range, and the connect-polling
/// loops of tests running in parallel use it for their source ports, which can briefly
/// occupy "our" port and make the preview report it busy.
fn bind_low_port() -> TcpListener {
    // Spread parallel tests (and test binaries) over the range by process id and a counter.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let salt = std::process::id().wrapping_mul(7919);
    // Falls back to an ephemeral port only if the whole low range is taken.
    for _ in 0..2000 {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let port = 20_000 + (salt.wrapping_add(n.wrapping_mul(97)) % 12_000) as u16;
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            return listener;
        }
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("no free loopback port at all")
}

/// Wait (up to 10 s) until `port` can be bound on loopback again.
async fn wait_until_port_free(port: u16) {
    for _ in 0..500 {
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn refuses_a_task_without_a_worktree() {
    let mut fixture = Fixture::new("missing");
    let opts = preview::PreviewOptions {
        rojo: "rojo".into(),
        project: DEFAULT_PROJECT_FILE.into(),
        port: None,
    };
    let mut out = Vec::new();
    let err = preview::run(
        &fixture.cli,
        fixture.id,
        &opts,
        CancellationToken::new(),
        &mut out,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("task {} has no worktree", fixture.id)
    );

    fixture.record_run();
    let err = preview::run(
        &fixture.cli,
        fixture.id,
        &opts,
        CancellationToken::new(),
        &mut out,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("worktree folder is missing"));
    assert!(out.is_empty());
    assert!(fixture.preview_events().is_empty());
}

#[tokio::test]
async fn serves_a_custom_project_and_cleans_up_when_cancelled() {
    let mut fixture = Fixture::new("cancel");
    fixture.record_run();
    let project = "game files/custom.project.json";
    let dir = fixture.worktree.join("game files");
    std::fs::create_dir_all(&dir).unwrap();
    let original = r#"{"name":"demo","tree":{"$path":"src"},"fakeAgentSleepMs":60000}"#;
    std::fs::write(fixture.worktree.join(project), original).unwrap();
    let generated = dir.join(PREVIEW_PROJECT_FILE);
    let occupied = bind_low_port();
    let port = occupied.local_addr().unwrap().port();
    let opts = preview::PreviewOptions {
        rojo: fake_rojo(),
        project: project.into(),
        port: Some(port),
    };
    let cancel = CancellationToken::new();
    let mut out = Vec::new();
    let err = preview::run(&fixture.cli, fixture.id, &opts, cancel.clone(), &mut out)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("no free preview port in range {port}..={port}"))
    );
    assert!(!generated.exists());
    drop(occupied);
    // On Linux a process another test is spawning right now can briefly hold a copy of the
    // listener (fork before exec closes it), so the port is not free the instant we drop it.
    wait_until_port_free(port).await;

    let inspect = async {
        // A connect alone is not proof the server is up: on Linux a connect to a free
        // loopback port can occasionally reach itself (TCP self-connect).
        while !generated.exists() || TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&generated).unwrap()).unwrap();
        assert_eq!(json["servePort"], port);
        assert_eq!(json["tree"]["$path"], "src");
        assert_eq!(
            fixture.preview_events(),
            [format!("serving on port {port}")]
        );
        cancel.cancel();
    };
    let serving = preview::run(&fixture.cli, fixture.id, &opts, cancel.clone(), &mut out);
    // If the preview ends before the server is seen (for example the fake Rojo could not bind
    // the port), fail with its error and output instead of waiting for the timeout.
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::pin!(serving);
        tokio::pin!(inspect);
        let mut inspected = false;
        loop {
            tokio::select! {
                result = &mut serving => {
                    assert!(
                        inspected,
                        "preview ended before the server was seen: {result:?}; events: {:?}",
                        fixture.preview_events()
                    );
                    break result;
                }
                () = &mut inspect, if !inspected => inspected = true,
            }
        }
    })
    .await
    .expect("fake Rojo did not start or stop in time");
    result.unwrap();
    assert!(!generated.exists());
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join(project)).unwrap(),
        original
    );
    assert_eq!(
        fixture.preview_events(),
        [format!("serving on port {port}"), "stopped".into()]
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "Serving {} on localhost:{port} — in Studio, connect the Rojo plugin to this port. Ctrl+C stops.\nStopped.\n",
            fixture.id
        )
    );
}

#[tokio::test]
async fn cli_reports_an_unexpected_exit_with_its_output_and_cleans_up() {
    let mut fixture = Fixture::new("exit");
    fixture.record_run();
    std::fs::create_dir_all(&fixture.worktree).unwrap();
    std::fs::write(
        fixture.worktree.join(DEFAULT_PROJECT_FILE),
        r#"{"name":"demo","tree":{}}"#,
    )
    .unwrap();
    // Without fakeAgentSleepMs, fake-agent ignores the remaining Rojo arguments and exits.
    let spec = ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(10))
        .arg("--data-dir")
        .arg(fixture.root.0.join("data"))
        .args(["task", "preview"])
        .arg(fixture.id.to_string())
        .arg("--rojo")
        .arg(fake_rojo());
    let (result, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(1), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.stream == Stream::Stdout && line.text.contains(r#""type":"result""#)),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.stream == Stream::Stderr && line.text.contains("exited on port")),
        "{lines:?}"
    );
    assert!(!fixture.worktree.join(PREVIEW_PROJECT_FILE).exists());
    let events = fixture.preview_events();
    assert!(events.first().unwrap().starts_with("serving on port "));
    assert_eq!(events.last().unwrap(), "stopped");
}

#[tokio::test]
async fn removes_a_leftover_preview_file_and_continues() {
    let mut fixture = Fixture::new("stale");
    fixture.record_run();
    std::fs::create_dir_all(&fixture.worktree).unwrap();
    std::fs::write(
        fixture.worktree.join(DEFAULT_PROJECT_FILE),
        r#"{"name":"demo","tree":{},"fakeAgentSleepMs":60000}"#,
    )
    .unwrap();
    let leftover = fixture.worktree.join(PREVIEW_PROJECT_FILE);
    std::fs::write(&leftover, r#"{"name":"old","servePort":9,"tree":{}}"#).unwrap();

    let occupied = bind_low_port();
    let port = occupied.local_addr().unwrap().port();
    drop(occupied);
    wait_until_port_free(port).await;
    let opts = preview::PreviewOptions {
        rojo: fake_rojo(),
        project: DEFAULT_PROJECT_FILE.into(),
        port: Some(port),
    };
    let cancel = CancellationToken::new();
    let mut out = Vec::new();
    let inspect = async {
        while !leftover.exists() || TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let warnings: Vec<_> = fixture
            .cli
            .store
            .events_for_task(fixture.id)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "warning")
            .map(|e| e.message)
            .collect();
        assert_eq!(warnings, [STALE_PREVIEW_REMOVED.to_owned()]);
        cancel.cancel();
    };
    let serving = preview::run(&fixture.cli, fixture.id, &opts, cancel.clone(), &mut out);
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serving, inspect)
    })
    .await
    .expect("stale preview did not start or stop in time");
    result.unwrap();
    assert!(!leftover.exists());
}
