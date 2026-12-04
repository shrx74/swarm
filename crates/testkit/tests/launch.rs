//! M1.3: resolving CLIs (npm and Cursor shims on Windows) and running them from paths with
//! spaces, with arguments that a shell would mangle.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
use swarm_platform::process::Stream;
use swarm_platform::process::{ProcessSpec, run_collect};
use swarm_platform::program::{ResolveError, resolve_in};
use tokio_util::sync::CancellationToken;

/// Arguments that `cmd.exe` or PowerShell would re-interpret.
#[cfg(windows)]
const HOSTILE_ARGS: &[&str] = &[
    "two words",
    "\"quoted\"",
    "%PATH%",
    "^&|<>",
    "trailing\\",
    "",
    "ünïcødé — ✓",
    "$env:HOME `tick`",
];

/// A fresh folder whose path contains spaces.
fn spaced_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("swarm launch {tag} {}", std::process::id()))
        .join("Program Files");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(windows)]
fn path_with(first: &Path) -> OsString {
    let mut dirs = vec![first.to_path_buf()];
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(dirs).unwrap()
}

fn copy_fake_agent(to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_fake-agent"), to).unwrap();
}

#[tokio::test]
async fn runs_exe_from_path_with_spaces_and_keeps_args_intact() {
    let dir = spaced_dir("exe");
    let exe = dir.join(format!("fake agent{}", std::env::consts::EXE_SUFFIX));
    copy_fake_agent(&exe);

    let launch = resolve_in(exe.to_str().unwrap(), &OsString::new()).unwrap();
    assert_eq!(launch.program, exe);
    assert!(launch.prefix_args.is_empty());

    let prompt = "fix \"the\" button & %PATH% ^| trailing\\";
    let spec = ProcessSpec::from_launch(launch, Duration::from_secs(30))
        .cwd(&dir)
        .args(["-p", prompt]);
    let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
    assert!(outcome.success(), "{outcome:?}");
    assert_eq!(
        lines[0].text,
        r#"{"type":"start","prompt":"fix \"the\" button & %PATH% ^| trailing\\"}"#
    );
}

#[test]
fn missing_program_is_not_found() {
    let err = resolve_in("swarm-no-such-cli", &OsString::new()).unwrap_err();
    assert!(matches!(err, ResolveError::NotFound { .. }), "{err}");
}

#[cfg(windows)]
mod windows {
    use super::*;

    const NPM_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@swarm\\echo cli\\bin\\cli.js\" %*\r\n";

    const ECHO_JS: &str = r#"let input = "";
process.stdin.on("data", (d) => (input += d));
process.stdin.on("end", () => {
  console.log(JSON.stringify({ argv: process.argv.slice(2), stdin: input }));
});
"#;

    const CURSOR_SHIM: &str = "@echo off\r\nsetlocal enabledelayedexpansion\r\nset \"CURSOR_INVOKED_AS=%~nx0\"\r\nset \"SCRIPT_DIR=%~dp0\"\r\n%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"%SCRIPT_DIR%\\cursor-agent.ps1\" %*\r\n";

    fn make_npm_cli(bin: &Path) {
        std::fs::write(bin.join("echocli.cmd"), NPM_SHIM).unwrap();
        let script_dir = bin.join(r"node_modules\@swarm\echo cli\bin");
        std::fs::create_dir_all(&script_dir).unwrap();
        std::fs::write(script_dir.join("cli.js"), ECHO_JS).unwrap();
    }

    #[tokio::test]
    async fn npm_shim_runs_node_directly_with_exact_args_and_stdin() {
        let bin = spaced_dir("npm");
        make_npm_cli(&bin);

        let launch = resolve_in("echocli", &path_with(&bin)).unwrap();
        assert_eq!(launch.found, bin.join("echocli.cmd"));
        assert!(
            launch
                .program
                .file_name()
                .unwrap()
                .eq_ignore_ascii_case("node.exe"),
            "{:?}",
            launch.program
        );
        assert_eq!(
            launch.prefix_args,
            [bin.join(r"node_modules\@swarm\echo cli\bin\cli.js")
                .into_os_string()]
        );

        let stdin = "prompt with \"quotes\"\nand a second line — ü";
        let spec = ProcessSpec::from_launch(launch, Duration::from_secs(60))
            .args(HOSTILE_ARGS.iter().copied())
            .stdin_bytes(stdin);
        let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
        let err: Vec<_> = lines
            .iter()
            .filter(|l| l.stream == Stream::Stderr)
            .collect();
        assert!(outcome.success(), "{outcome:?} {err:?}");

        let stdout: Vec<_> = lines
            .iter()
            .filter(|l| l.stream == Stream::Stdout)
            .collect();
        let expected = format!(
            "{{\"argv\":[{}],\"stdin\":{}}}",
            HOSTILE_ARGS
                .iter()
                .map(|a| json_string(a))
                .collect::<Vec<_>>()
                .join(","),
            json_string(stdin)
        );
        assert_eq!(stdout[0].text, expected);
    }

    #[test]
    fn npm_shim_prefers_node_exe_next_to_it() {
        let bin = spaced_dir("npm local node");
        make_npm_cli(&bin);
        std::fs::write(bin.join("node.exe"), b"").unwrap();
        let launch = resolve_in("echocli", &path_with(&bin)).unwrap();
        assert_eq!(launch.program, bin.join("node.exe"));
    }

    #[test]
    fn npm_shim_with_missing_script_is_broken() {
        let bin = spaced_dir("npm broken");
        std::fs::write(bin.join("echocli.cmd"), NPM_SHIM).unwrap();
        let err = resolve_in("echocli", &path_with(&bin)).unwrap_err();
        assert!(matches!(err, ResolveError::BrokenShim { .. }), "{err}");
    }

    #[test]
    fn unknown_batch_file_is_refused() {
        let bin = spaced_dir("unknown");
        std::fs::write(bin.join("mystery.cmd"), "@echo off\r\nsomething.exe %*\r\n").unwrap();
        let err = resolve_in("mystery", &path_with(&bin)).unwrap_err();
        assert!(matches!(err, ResolveError::UnsupportedShim { .. }), "{err}");
    }

    #[tokio::test]
    async fn cursor_launcher_picks_newest_version_and_skips_powershell() {
        let root = spaced_dir("cursor");
        std::fs::write(root.join("cursor-agent.cmd"), CURSOR_SHIM).unwrap();
        // fake-agent stands in for node.exe; it ignores the index.js argument.
        for v in [
            "2026.11.30-abc123",
            "2026.12.02-8b70b6c",
            "2026.12.02-09-30-00-ff00",
        ] {
            let dir = root.join("versions").join(v);
            copy_fake_agent(&dir.join("node.exe"));
            std::fs::write(dir.join("index.js"), "").unwrap();
        }
        std::fs::create_dir_all(root.join(r"versions\not-a-version")).unwrap();

        let launch = resolve_in("cursor-agent", &path_with(&root)).unwrap();
        let newest = root.join(r"versions\2026.12.02-09-30-00-ff00");
        assert_eq!(launch.program, newest.join("node.exe"));
        assert_eq!(
            launch.prefix_args,
            [newest.join("index.js").into_os_string()]
        );
        assert_eq!(
            launch.env,
            [(
                OsString::from("CURSOR_INVOKED_AS"),
                OsString::from("cursor-agent.cmd")
            )]
        );

        let spec =
            ProcessSpec::from_launch(launch, Duration::from_secs(30)).args(["-p", "hi \"x\""]);
        let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
        assert!(outcome.success(), "{outcome:?}");
        assert_eq!(lines[0].text, r#"{"type":"start","prompt":"hi \"x\""}"#);
    }

    #[test]
    fn cursor_launcher_without_versions_is_broken() {
        let root = spaced_dir("cursor empty");
        std::fs::write(root.join("cursor-agent.cmd"), CURSOR_SHIM).unwrap();
        let err = resolve_in("cursor-agent", &path_with(&root)).unwrap_err();
        assert!(matches!(err, ResolveError::BrokenShim { .. }), "{err}");
    }

    #[test]
    fn exe_wins_over_cmd_in_the_same_folder() {
        let bin = spaced_dir("exe first");
        copy_fake_agent(&bin.join("tool.exe"));
        std::fs::write(bin.join("tool.cmd"), "@echo off\r\n").unwrap();
        assert_eq!(
            resolve_in("tool", &path_with(&bin)).unwrap().program,
            bin.join("tool.exe")
        );
    }

    fn json_string(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
}

/// Opt-in check against the CLIs installed on this machine (`cargo test -- --ignored`). Runs only
/// `--version`: no prompt, no login, no network use by Swarm.
#[tokio::test]
#[ignore = "needs the real provider CLIs installed"]
async fn real_clis_resolve_and_report_a_version() {
    for name in ["claude", "codex", "cursor-agent"] {
        let launch =
            swarm_platform::program::resolve(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        let shown = format!("{:?} {:?}", launch.program, launch.prefix_args);
        let spec = ProcessSpec::from_launch(launch, Duration::from_secs(60)).arg("--version");
        let (outcome, lines) = run_collect(spec, CancellationToken::new()).await.unwrap();
        let text: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
        println!("{name}: {shown} -> {outcome:?} {text:?}");
        assert!(outcome.success(), "{name}: {outcome:?} {text:?}");
        assert!(!text.is_empty(), "{name} printed nothing");
    }
}
