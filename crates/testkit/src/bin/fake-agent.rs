//! `fake-agent`: a stand-in for a provider CLI in tests. No network, no model.
//!
//! Emits one JSON object per line on stdout (stream-json style), then exits.
//!
//! Flags:
//!   -p, --print <PROMPT>   prompt to "work on" (echoed back in events)
//!   --write <PATH>=<TEXT>  write TEXT to PATH (relative to cwd); repeatable
//!   --sleep-ms <N>         sleep N ms before finishing
//!   --rate-limit           emit a rate-limit error event and exit 2
//!   --exit-code <N>        exit with code N (default 0)
//!   --garbage              emit a non-JSON line first (parsers must cope)
//!   --stdin-echo           read all of stdin and emit it as a `stdin` event
//!   --spam <N>             emit N numbered lines
//!   --long-line <N>        emit one line of N 'x' characters
//!   --stderr <TEXT>        write TEXT as a line on stderr
//!   --spawn-child <MS>     start a copy of itself that sleeps MS ms, emit its pid, don't wait
#![forbid(unsafe_code)]

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    // Ignore broken pipes: the reader may have gone away.
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut prompt = String::new();
    let mut writes: Vec<(String, String)> = Vec::new();
    let mut sleep_ms: u64 = 0;
    let mut rate_limit = false;
    let mut exit_code: u8 = 0;
    let mut garbage = false;
    let mut stdin_echo = false;
    let mut spam: u64 = 0;
    let mut long_line: usize = 0;
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut spawn_child: Option<u64> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--print" => prompt = args.next().unwrap_or_default(),
            "--write" => {
                if let Some((path, text)) = args.next().as_deref().and_then(|s| s.split_once('=')) {
                    writes.push((path.to_owned(), text.to_owned()));
                }
            }
            "--sleep-ms" => sleep_ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--rate-limit" => rate_limit = true,
            "--exit-code" => exit_code = args.next().and_then(|v| v.parse().ok()).unwrap_or(1),
            "--garbage" => garbage = true,
            "--stdin-echo" => stdin_echo = true,
            "--spam" => spam = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--long-line" => long_line = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--stderr" => stderr_lines.push(args.next().unwrap_or_default()),
            "--spawn-child" => spawn_child = args.next().and_then(|v| v.parse().ok()),
            "--version" => {
                emit("fake-agent 0.1.0");
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    if garbage {
        emit("this is not json");
    }
    emit(&format!(
        "{{\"type\":\"start\",\"prompt\":\"{}\"}}",
        json_escape(&prompt)
    ));

    for line in &stderr_lines {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }

    if stdin_echo {
        let mut input = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut input);
        emit(&format!(
            "{{\"type\":\"stdin\",\"text\":\"{}\"}}",
            json_escape(&input)
        ));
    }

    for i in 0..spam {
        emit(&format!("{{\"type\":\"spam\",\"n\":{i}}}"));
    }
    if long_line > 0 {
        emit(&"x".repeat(long_line));
    }

    if let Some(ms) = spawn_child {
        let me = std::env::current_exe();
        let child = me.and_then(|exe| {
            std::process::Command::new(exe)
                .args(["--sleep-ms", &ms.to_string()])
                .spawn()
        });
        match child {
            Ok(c) => emit(&format!("{{\"type\":\"child\",\"pid\":{}}}", c.id())),
            Err(_) => emit("{\"type\":\"child\",\"pid\":null}"),
        }
    }

    if rate_limit {
        emit("{\"type\":\"error\",\"kind\":\"rate_limit\",\"retry_after_s\":60}");
        return ExitCode::from(2);
    }

    for (path, text) in &writes {
        let ok = std::fs::write(path, text).is_ok();
        emit(&format!(
            "{{\"type\":\"file_write\",\"path\":\"{}\",\"ok\":{ok}}}",
            json_escape(path)
        ));
    }

    if sleep_ms > 0 {
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }

    emit(&format!(
        "{{\"type\":\"result\",\"is_error\":{},\"text\":\"done\"}}",
        exit_code != 0
    ));
    ExitCode::from(exit_code)
}
