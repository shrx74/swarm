//! `fake-agent`: a stand-in for a provider CLI in tests. No network, no model.
//!
//! Emits one JSON object per line on stdout (stream-json style), then exits.
//!
//! Flags:
//!   -p, --print <PROMPT>   prompt to "work on" (echoed back in events)
//!   --write <PATH>=<TEXT>  write TEXT to PATH (relative to cwd); repeatable
//!   --sleep-ms <N>         sleep N ms before finishing
//!   --rate-limit           emit a rate-limit error event and exit 2
//!   --rate-limit-at-ms <N> emit a rate limit with an absolute Unix millisecond reset time
//!   --rate-limit-if <TEXT> emit a rate limit without a reset time if the prompt contains TEXT
//!   --exit-code <N>        exit with code N (default 0)
//!   --garbage              emit a non-JSON line first (parsers must cope)
//!   --stdin-echo           read all of stdin and emit it as a `stdin` event
//!   --spam <N>             emit N numbered lines
//!   --long-line <N>        emit one line of N 'x' characters
//!   --stderr <TEXT>        write TEXT as a line on stderr
//!   --spawn-child <MS>     start a copy of itself that sleeps MS ms, emit its pid, don't wait
//!   --prompt-stdin         read the prompt from stdin instead of `-p`
//!   --session <ID>         emit a `session` event with this conversation id
//!   --say <TEXT>           emit a `text` event (repeatable)
//!   --cat <PATH>           emit a `text` event with the file's contents (`<unreadable>` if not)
//!   --usage <IN>,<OUT>     emit a `usage` event before the result
//!   --structured <JSON>    put this raw JSON value in the result as `structured`
//!   --structured-if <NEEDLE>=<JSON>
//!                          like `--structured` when the prompt contains NEEDLE; the first
//!                          match wins over `--structured` (repeatable)
//!   --write-if <NEEDLE>::<PATH>=<TEXT>
//!                          like `--write` when the prompt contains NEEDLE (repeatable)
//!   --remove-if <NEEDLE>::<PATH>
//!                          delete PATH when the prompt contains NEEDLE (repeatable)
//!   --exit-code-if <NEEDLE>=<N>
//!                          like `--exit-code` when the prompt contains NEEDLE (first wins)
//!   --login-status         print whether `$FAKE_AGENT_HOME/logged-in` exists, then exit
//!   --usage-json <JSON>    print JSON and exit when followed by `usage --json` (agy status)
//!   --record-argv <FILE>  append the received argv as one JSON line
//!   --echo-prompt          use the prompt as the result text
//!   --result-from-file <PATH> use the file's initial contents as the result text
//!   --crash                exit with code 3 right after the session/text events, no result
//!   --login                create `$FAKE_AGENT_HOME/logged-in`, then exit
//!   --login-interactive    print `tty=<bool>` and `Paste the code:`, read a line; `letmein`
//!                          logs in (exit 0), anything else exits 1 (needs a terminal to matter)
//!   serve <PROJECT>       accept Rojo arguments. A JSON project with `fakeAgentSleepMs`
//!                         binds `servePort` on localhost and stays up for that many ms.
//!   run <FILE>            accept Lune arguments (`lune run <file>`). Emits `run <file>` and
//!                         exits 1 (with stderr) if the file contains `FAIL`, or if a
//!                         `-- FAIL_IF <path> contains <needle>` directive matches.
//!   jest [FLAGS]          fake Jest runner: `--stdout <LINE>`, `--stderr <LINE>`,
//!                         `--exit-code <N>`, `--write <PATH>=<TEXT>` (prints raw lines, no JSON).
//!   mcp [FLAGS]           run a fake Roblox Studio MCP server over stdio (JSON-RPC 2.0).
//!                         Flags (or `FAKE_MCP_MODE`): `--exit-immediately` (`exit`),
//!                         `--exit-after-init` (`exit-after-init`), `--junk-first` (`junk`),
//!                         `--never-answer` (`hang`), `--empty-studios`.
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
    let argv: Vec<_> = std::env::args().skip(1).collect();
    let mut args = argv.iter().cloned();
    let mut prompt = String::new();
    let mut writes: Vec<(String, String)> = Vec::new();
    let mut sleep_ms: u64 = 0;
    let mut rate_limit = false;
    let mut rate_limit_at = None::<u64>;
    let mut rate_limit_if = None;
    let mut exit_code: u8 = 0;
    let mut garbage = false;
    let mut stdin_echo = false;
    let mut spam: u64 = 0;
    let mut long_line: usize = 0;
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut spawn_child: Option<u64> = None;
    let mut prompt_stdin = false;
    let mut session: Option<String> = None;
    let mut say: Vec<String> = Vec::new();
    let mut usage: Option<String> = None;
    let mut usage_json: Option<String> = None;
    let mut structured: Option<String> = None;
    let mut crash = false;
    let mut echo_prompt = false;
    let mut result_from_file = None;
    let mut structured_if: Vec<(String, String)> = Vec::new();
    let mut write_if: Vec<(String, String, String)> = Vec::new();
    let mut remove_if: Vec<(String, String)> = Vec::new();
    let mut exit_code_if: Vec<(String, u8)> = Vec::new();
    let mut preview_listener = None;
    // Deferred so `--sleep-ms` applies to login status/create (M5.2b slow-check tests).
    let mut login_mode: Option<&'static str> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--print" => prompt = args.next().unwrap_or_default(),
            "--write" => {
                if let Some((path, text)) = args.next().as_deref().and_then(|s| s.split_once('=')) {
                    writes.push((path.to_owned(), text.to_owned()));
                }
            }
            "--structured-if" => {
                if let Some((needle, json)) = args.next().as_deref().and_then(|s| s.split_once('='))
                {
                    structured_if.push((needle.to_owned(), json.to_owned()));
                }
            }
            "--remove-if" => {
                if let Some((needle, path)) =
                    args.next().as_deref().and_then(|s| s.split_once("::"))
                {
                    remove_if.push((needle.to_owned(), path.to_owned()));
                }
            }
            "--exit-code-if" => {
                if let Some((needle, code)) =
                    args.next().as_deref().and_then(|s| s.rsplit_once('='))
                    && let Ok(code) = code.parse()
                {
                    exit_code_if.push((needle.to_owned(), code));
                }
            }
            "--write-if" => {
                if let Some((needle, write)) =
                    args.next().as_deref().and_then(|s| s.split_once("::"))
                    && let Some((path, text)) = write.split_once('=')
                {
                    write_if.push((needle.to_owned(), path.to_owned(), text.to_owned()));
                }
            }
            "--sleep-ms" => sleep_ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--rate-limit" => rate_limit = true,
            "--rate-limit-at-ms" => rate_limit_at = args.next().and_then(|v| v.parse().ok()),
            "--rate-limit-if" => rate_limit_if = args.next(),
            "--exit-code" => exit_code = args.next().and_then(|v| v.parse().ok()).unwrap_or(1),
            "--garbage" => garbage = true,
            "--stdin-echo" => stdin_echo = true,
            "--spam" => spam = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--long-line" => long_line = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--stderr" => stderr_lines.push(args.next().unwrap_or_default()),
            "--spawn-child" => spawn_child = args.next().and_then(|v| v.parse().ok()),
            "--prompt-stdin" => prompt_stdin = true,
            "--session" => session = args.next(),
            "--say" => say.push(args.next().unwrap_or_default()),
            "--cat" => say.push(
                args.next()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .unwrap_or_else(|| "<unreadable>".into()),
            ),
            "--usage" => usage = args.next(),
            "--usage-json" => usage_json = args.next(),
            "serve" => {
                let project = args
                    .next()
                    .and_then(|path| std::fs::read_to_string(path).ok());
                let project: Option<serde_json::Value> =
                    project.and_then(|json| serde_json::from_str(&json).ok());
                if let Some(project) = project
                    && let Some(ms) = project
                        .get("fakeAgentSleepMs")
                        .and_then(serde_json::Value::as_u64)
                    && let Some(port) = project.get("servePort").and_then(serde_json::Value::as_u64)
                    && let Ok(port) = u16::try_from(port)
                {
                    match std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)) {
                        Ok(listener) => preview_listener = Some(listener),
                        Err(err) => {
                            eprintln!("fake-agent could not bind preview port {port}: {err}");
                            return ExitCode::FAILURE;
                        }
                    }
                    sleep_ms = ms;
                }
            }
            "run" => {
                if let Some(path) = args.next() {
                    let contents = std::fs::read_to_string(&path).unwrap_or_default();
                    say.push(format!("run {path}"));
                    // `-- FAIL_IF <path> contains <needle>` fails when that file's body
                    // contains the needle (for !bug proof tests). Plain `FAIL` still fails
                    // when no FAIL_IF directives are present.
                    let mut saw_directive = false;
                    for line in contents.lines() {
                        let Some(rest) = line.trim().strip_prefix("-- FAIL_IF ") else {
                            continue;
                        };
                        saw_directive = true;
                        let Some((dep, needle)) = rest.split_once(" contains ") else {
                            continue;
                        };
                        let body = std::fs::read_to_string(dep.trim()).unwrap_or_default();
                        if body.contains(needle.trim()) {
                            stderr_lines.push(format!(
                                "failed {path}: {} contains {}",
                                dep.trim(),
                                needle.trim()
                            ));
                            exit_code = 1;
                        }
                    }
                    if !saw_directive && contents.contains("FAIL") {
                        stderr_lines.push(format!("failed {path}"));
                        exit_code = 1;
                    }
                }
            }
            "jest" => return run_jest(&mut args),
            "mcp" => return mcp_server(args),
            "usage" => {
                if let Some(json) = &usage_json
                    && args.next().as_deref() == Some("--json")
                {
                    emit(json);
                    return ExitCode::SUCCESS;
                }
            }
            "--structured" => structured = args.next(),
            "--crash" => crash = true,
            "--echo-prompt" => echo_prompt = true,
            "--record-argv" => {
                let result = args
                    .next()
                    .ok_or_else(|| std::io::Error::other("missing argv file"))
                    .and_then(|path| {
                        std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                    })
                    .and_then(|mut file| {
                        let line = format!("{}\n", serde_json::json!(argv));
                        file.write_all(line.as_bytes())
                    });
                if let Err(err) = result {
                    let _ = writeln!(std::io::stderr().lock(), "could not record argv: {err}");
                    return ExitCode::from(1);
                }
            }
            "--result-from-file" => {
                result_from_file = args
                    .next()
                    .and_then(|path| std::fs::read_to_string(path).ok());
            }
            "--login-interactive" => return interactive_login(),
            "--login-status" => login_mode = Some("status"),
            "--login" => login_mode = Some("create"),
            "--version" => {
                emit("fake-agent 0.1.0");
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    let _preview_listener = preview_listener;

    if let Some(mode) = login_mode {
        if sleep_ms > 0 {
            std::thread::sleep(Duration::from_millis(sleep_ms));
        }
        let marker = std::env::var_os("FAKE_AGENT_HOME")
            .map(|h| std::path::PathBuf::from(h).join("logged-in"));
        let Some(marker) = marker else {
            let _ = writeln!(std::io::stderr().lock(), "FAKE_AGENT_HOME is not set");
            return ExitCode::from(1);
        };
        return if mode == "create" {
            match std::fs::write(&marker, "yes") {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(1),
            }
        } else {
            emit(&format!(
                "{{\"type\":\"login\",\"logged_in\":{}}}",
                marker.exists()
            ));
            ExitCode::SUCCESS
        };
    }

    if prompt_stdin {
        let _ = std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut prompt);
    }

    for (needle, path, text) in &write_if {
        if prompt.contains(needle.as_str()) {
            writes.push((path.clone(), text.clone()));
        }
    }
    if let Some((_, code)) = exit_code_if
        .iter()
        .find(|(needle, _)| prompt.contains(needle.as_str()))
    {
        exit_code = *code;
    }
    for (needle, path) in &remove_if {
        if prompt.contains(needle.as_str()) {
            let ok = std::fs::remove_file(path).is_ok();
            emit(&format!(
                "{{\"type\":\"file_remove\",\"path\":\"{}\",\"ok\":{ok}}}",
                json_escape(path)
            ));
        }
    }
    if let Some((_, json)) = structured_if
        .iter()
        .find(|(needle, _)| prompt.contains(needle.as_str()))
    {
        structured = Some(json.clone());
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

    if let Some(id) = &session {
        emit(&format!(
            "{{\"type\":\"session\",\"id\":\"{}\"}}",
            json_escape(id)
        ));
    }
    for text in &say {
        emit(&format!(
            "{{\"type\":\"text\",\"text\":\"{}\"}}",
            json_escape(text)
        ));
    }

    if crash {
        return ExitCode::from(3);
    }

    if let Some(at) = rate_limit_at {
        emit(&format!(
            "{{\"type\":\"error\",\"kind\":\"rate_limit\",\"reset_at_ms\":{at}}}"
        ));
        emit("{\"type\":\"result\",\"is_error\":true}");
        return ExitCode::from(2);
    }
    if rate_limit_if.is_some_and(|needle| prompt.contains(&needle)) {
        emit("{\"type\":\"error\",\"kind\":\"rate_limit\"}");
        return ExitCode::from(2);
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

    if let Some((input, output)) = usage.as_deref().and_then(|u| u.split_once(',')) {
        let input: u64 = input.trim().parse().unwrap_or(0);
        let output: u64 = output.trim().parse().unwrap_or(0);
        emit(&format!(
            "{{\"type\":\"usage\",\"input_tokens\":{input},\"output_tokens\":{output}}}"
        ));
    }

    let result_text = if echo_prompt {
        json_escape(&prompt)
    } else if let Some(text) = result_from_file {
        json_escape(&text)
    } else {
        "done".to_owned()
    };
    match &structured {
        Some(raw) => emit(&format!(
            "{{\"type\":\"result\",\"is_error\":{},\"text\":\"{result_text}\",\"structured\":{raw}}}",
            exit_code != 0
        )),
        None => emit(&format!(
            "{{\"type\":\"result\",\"is_error\":{},\"text\":\"{result_text}\"}}",
            exit_code != 0
        )),
    }
    ExitCode::from(exit_code)
}

fn run_jest(args: &mut impl Iterator<Item = String>) -> ExitCode {
    let mut stdout_lines: Vec<String> = Vec::new();
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut writes: Vec<(String, String)> = Vec::new();
    let mut exit_code: u8 = 0;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdout" => stdout_lines.push(args.next().unwrap_or_default()),
            "--stderr" => stderr_lines.push(args.next().unwrap_or_default()),
            "--exit-code" => {
                exit_code = args.next().and_then(|v| v.parse().ok()).unwrap_or(1);
            }
            "--write" => {
                if let Some((path, text)) = args.next().as_deref().and_then(|s| s.split_once('=')) {
                    writes.push((path.to_owned(), text.to_owned()));
                }
            }
            _ => {}
        }
    }

    for (path, text) in &writes {
        let _ = std::fs::write(path, text);
    }
    for line in &stdout_lines {
        emit(line);
    }
    for line in &stderr_lines {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    ExitCode::from(exit_code)
}

fn interactive_login() -> ExitCode {
    use std::io::IsTerminal;
    let Some(home) = std::env::var_os("FAKE_AGENT_HOME") else {
        let _ = writeln!(std::io::stderr().lock(), "FAKE_AGENT_HOME is not set");
        return ExitCode::from(1);
    };
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "tty={}", std::io::stdin().is_terminal());
        let _ = write!(out, "Paste the code: ");
        let _ = out.flush();
    }
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    let mut out = std::io::stdout().lock();
    if line.trim() == "letmein" {
        if std::fs::write(std::path::PathBuf::from(home).join("logged-in"), "yes").is_err() {
            return ExitCode::from(1);
        }
        let _ = writeln!(out, "Logged in.");
        let _ = out.flush();
        ExitCode::SUCCESS
    } else {
        let _ = writeln!(out, "Wrong code.");
        let _ = out.flush();
        ExitCode::from(1)
    }
}

fn mcp_server(mut args: impl Iterator<Item = String>) -> ExitCode {
    use std::io::BufRead as _;

    let env_mode = std::env::var("FAKE_MCP_MODE").unwrap_or_default();
    let mut exit_immediately = env_mode == "exit";
    let mut exit_after_init = env_mode == "exit-after-init";
    let mut junk_first = env_mode == "junk";
    let mut never_answer = env_mode == "hang";
    let mut empty_studios = false;

    for arg in &mut args {
        match arg.as_str() {
            "--exit-immediately" => exit_immediately = true,
            "--exit-after-init" => exit_after_init = true,
            "--junk-first" => junk_first = true,
            "--never-answer" => never_answer = true,
            "--empty-studios" => empty_studios = true,
            _ => {}
        }
    }

    if exit_immediately {
        let _ = writeln!(std::io::stderr().lock(), "fake mcp server exiting early");
        return ExitCode::from(1);
    }

    if junk_first {
        emit("Studio MCP Proxy starting (not json)");
    }

    let stdin = std::io::stdin();
    let mut initialized = false;
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if never_answer {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            // Notification: no response.
            continue;
        };
        if id.is_null() {
            continue;
        }

        let method = msg
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();

        if exit_after_init && initialized {
            let _ = writeln!(
                std::io::stderr().lock(),
                "fake mcp server exited after init"
            );
            return ExitCode::from(1);
        }

        if junk_first {
            emit("debug: handling request (not json)");
            emit(r#"{"jsonrpc":"2.0","method":"notifications/message","params":{"text":"hi"}}"#);
        }

        let response = match method {
            "initialize" => {
                initialized = true;
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "fake-studio-mcp",
                            "version": "0.1.0"
                        }
                    }
                })
            }
            "tools/list" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        { "name": "list_roblox_studios", "description": "List connected Studio instances" },
                        { "name": "execute_luau", "description": "Execute Luau in a Studio instance" },
                        { "name": "start_stop_play", "description": "Start or stop playtest" },
                        { "name": "get_console_output", "description": "Read Studio console output" },
                        { "name": "screen_capture", "description": "Capture Studio viewport screenshot" },
                        { "name": "get_studio_state", "description": "Get Studio mode and state" }
                    ]
                }
            }),
            "tools/call" => mcp_handle_tool_call(&id, msg.get("params"), empty_studios),
            other => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("method not found: {other}")
                }
            }),
        };

        if let Ok(encoded) = serde_json::to_string(&response) {
            emit(&encoded);
        }
    }

    ExitCode::SUCCESS
}

fn mcp_handle_tool_call(
    id: &serde_json::Value,
    params: Option<&serde_json::Value>,
    empty_studios: bool,
) -> serde_json::Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .and_then(|p| p.get("arguments"))
        .and_then(serde_json::Value::as_object);

    match name {
        "list_roblox_studios" => {
            let studios = if empty_studios {
                serde_json::json!([])
            } else {
                serde_json::json!([
                    {
                        "id": "studio-1",
                        "name": "MyGame.rbxl",
                        "mode": "Edit",
                        "state": "Ready"
                    },
                    {
                        "id": "studio-2",
                        "name": "TestPlace.rbxl",
                        "mode": "Play",
                        "state": "Running"
                    }
                ])
            };
            let text = serde_json::to_string(&studios).unwrap_or_else(|_| "[]".into());
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }
            })
        }
        "execute_luau" => {
            let studio_id = arguments
                .and_then(|a| a.get("studio_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if studio_id.is_none() {
                return serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": "missing required argument: studio_id"
                    }
                });
            }
            let code = arguments
                .and_then(|a| a.get("code"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": code }],
                    "isError": false
                }
            })
        }
        other => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("unknown tool: {other}")
            }
        }),
    }
}
