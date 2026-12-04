//! M1.2: `platform::process` against the real `fake-agent` binary.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::time::Duration;

use swarm_platform::process::{
    EndReason, OutputLimit, OutputLine, ProcessError, ProcessSpec, Stream, run, run_collect,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn fake(timeout: Duration) -> ProcessSpec {
    ProcessSpec::new(env!("CARGO_BIN_EXE_fake-agent"), timeout)
}

fn stdout_texts(lines: &[OutputLine]) -> Vec<&str> {
    lines
        .iter()
        .filter(|l| l.stream == Stream::Stdout)
        .map(|l| l.text.as_str())
        .collect()
}

/// Whether a process with this pid is still running. Test-only, so it uses std directly.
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
async fn runs_and_collects_stdout() {
    let spec = fake(Duration::from_secs(30)).args(["-p", "hello"]);
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(outcome.success(), "{outcome:?}");
    assert_eq!(
        stdout_texts(&lines),
        [
            r#"{"type":"start","prompt":"hello"}"#,
            r#"{"type":"result","is_error":false,"text":"done"}"#
        ]
    );
    assert!(outcome.pid.is_some());
    assert!(!outcome.output_capped);
}

#[tokio::test]
async fn sends_stdin_bytes_then_closes() {
    // Quotes, newlines and non-ASCII: exactly what breaks argv quoting on Windows.
    let prompt = "fix \"the\" button\nsecond line — ü";
    let spec = fake(Duration::from_secs(30))
        .arg("--stdin-echo")
        .stdin_bytes(prompt);
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(outcome.success());
    let echoed = lines
        .iter()
        .find(|l| l.text.contains(r#""type":"stdin""#))
        .unwrap();
    assert_eq!(
        echoed.text,
        r#"{"type":"stdin","text":"fix \"the\" button\nsecond line — ü"}"#
    );
}

#[tokio::test]
async fn closed_stdin_reads_eof_immediately() {
    let spec = fake(Duration::from_secs(10)).arg("--stdin-echo");
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(outcome.success(), "child must not hang waiting for input");
    assert!(stdout_texts(&lines).contains(&r#"{"type":"stdin","text":""}"#));
}

#[tokio::test]
async fn stderr_is_kept_separate() {
    let spec = fake(Duration::from_secs(30)).args(["--stderr", "warning: careful"]);
    let (_, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    let err: Vec<_> = lines
        .iter()
        .filter(|l| l.stream == Stream::Stderr)
        .collect();
    assert_eq!(err.len(), 1);
    assert_eq!(err[0].text, "warning: careful");
}

#[tokio::test]
async fn reports_exit_code() {
    let spec = fake(Duration::from_secs(30)).args(["--exit-code", "3"]);
    let (outcome, _) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert_eq!(outcome.end, EndReason::Exited);
    assert_eq!(outcome.exit_code, Some(3));
    assert!(!outcome.success());
}

#[tokio::test]
async fn timeout_kills_the_process() {
    let spec = fake(Duration::from_millis(500)).args(["--sleep-ms", "60000"]);
    let (outcome, _) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert_eq!(outcome.end, EndReason::TimedOut);
    assert!(
        outcome.elapsed < Duration::from_secs(10),
        "{:?}",
        outcome.elapsed
    );
    assert!(wait_until_dead(outcome.pid.unwrap()).await);
}

#[tokio::test]
async fn cancel_kills_the_process() {
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        trigger.cancel();
    });
    let spec = fake(Duration::from_secs(60)).args(["--sleep-ms", "60000"]);
    let (outcome, _) = run_collect(spec, cancel).await.unwrap();
    assert_eq!(outcome.end, EndReason::Cancelled);
    assert!(outcome.elapsed < Duration::from_secs(10));
}

#[tokio::test]
async fn cancel_kills_grandchildren_too() {
    let (tx, mut rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let spec =
        fake(Duration::from_secs(60)).args(["--spawn-child", "60000", "--sleep-ms", "60000"]);
    let task = tokio::spawn(run(spec, tx, cancel.clone()));

    let mut grandchild = None;
    while let Some(line) = rx.recv().await {
        if let Some(rest) = line.text.strip_prefix(r#"{"type":"child","pid":"#) {
            grandchild = rest.trim_end_matches('}').parse::<u32>().ok();
            break;
        }
    }
    let grandchild = grandchild.expect("fake agent reported its child pid");
    assert!(pid_alive(grandchild));

    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("run returns promptly after cancel")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.end, EndReason::Cancelled);
    assert!(
        wait_until_dead(grandchild).await,
        "grandchild {grandchild} survived"
    );
}

#[tokio::test]
async fn run_waits_for_the_whole_tree_then_times_out() {
    // The direct child exits at once but leaves a grandchild: the run must not report a clean
    // exit while the grandchild lives, and the deadline must kill it.
    let spec = fake(Duration::from_secs(2)).args(["--spawn-child", "60000"]);
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert_eq!(outcome.end, EndReason::TimedOut, "{outcome:?}");
    let pid = lines
        .iter()
        .find_map(|l| l.text.strip_prefix(r#"{"type":"child","pid":"#))
        .and_then(|r| r.trim_end_matches('}').parse::<u32>().ok())
        .unwrap();
    assert!(wait_until_dead(pid).await, "grandchild {pid} survived");
}

#[tokio::test]
async fn output_cap_drops_lines_but_keeps_draining() {
    let limit = OutputLimit {
        max_total_bytes: 1_000,
        max_line_bytes: 1_000,
    };
    let spec = fake(Duration::from_secs(60))
        .args(["--spam", "20000"])
        .output_limit(limit);
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(
        outcome.success(),
        "child must not block on a full pipe: {outcome:?}"
    );
    assert!(outcome.output_capped);
    assert!(outcome.lines_dropped > 19_000);
    let kept: usize = lines.iter().map(|l| l.text.len()).sum();
    assert!(kept <= 1_000, "kept {kept} bytes");
}

#[tokio::test]
async fn long_lines_are_cut() {
    let limit = OutputLimit {
        max_total_bytes: 1_000_000,
        max_line_bytes: 100,
    };
    let spec = fake(Duration::from_secs(30))
        .args(["--long-line", "50000"])
        .output_limit(limit);
    let (_, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    let long = lines.iter().find(|l| l.text.starts_with('x')).unwrap();
    assert!(long.truncated);
    assert_eq!(long.text.len(), 100);
}

#[tokio::test]
async fn dropped_receiver_does_not_hang() {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let spec = fake(Duration::from_secs(60)).args(["--spam", "5000"]);
    let outcome = run(spec, tx, CancellationToken::new()).await.unwrap();
    assert!(outcome.success());
}

#[tokio::test]
async fn cwd_is_applied() {
    let dir = std::env::temp_dir().join(format!("swarm process cwd {}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let spec = fake(Duration::from_secs(30))
        .cwd(&dir)
        .args(["--write", "here.txt=ok"]);
    let (outcome, _) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(outcome.success());
    assert_eq!(std::fs::read_to_string(dir.join("here.txt")).unwrap(), "ok");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn missing_program_is_a_spawn_error() {
    let spec = ProcessSpec::new("swarm-definitely-not-a-program", Duration::from_secs(5));
    let err = run_collect(spec, CancellationToken::new())
        .await
        .unwrap_err();
    match err {
        ProcessError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound)
        }
        other => panic!("expected spawn error, got {other:?}"),
    }
}
