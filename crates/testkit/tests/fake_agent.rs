//! End-to-end checks of the fake agent binary.
//! Tests may use `std::process::Command` directly; production code must use `platform::process`.

use std::process::Command;

fn fake() -> Command {
    Command::new(env!("CARGO_BIN_EXE_fake-agent"))
}

#[test]
fn emits_start_and_result() {
    let out = fake().args(["-p", "fix \"the\" button"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0],
        r#"{"type":"start","prompt":"fix \"the\" button"}"#
    );
    assert_eq!(
        lines[1],
        r#"{"type":"result","is_error":false,"text":"done"}"#
    );
}

#[test]
fn writes_files_in_cwd() {
    let dir = std::env::temp_dir().join(format!("swarm fake agent {}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = fake()
        .current_dir(&dir)
        .args(["-p", "x", "--write", "out.txt=hello"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "hello"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rate_limit_exits_2() {
    let out = fake().arg("--rate-limit").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("rate_limit"));
}

#[test]
fn custom_exit_code_marks_error() {
    let out = fake()
        .args(["--exit-code", "3", "--garbage"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("this is not json\n"));
    assert!(stdout.contains(r#""is_error":true"#));
}
