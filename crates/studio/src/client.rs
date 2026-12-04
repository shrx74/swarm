//! Async stdio JSON-RPC 2.0 client for the Roblox Studio MCP server.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use swarm_platform::process::{PipedChild, ProcessSpec, read_line_capped, spawn_piped};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::time::Instant;

use crate::error::StudioError;
use crate::types::{
    StudioInstance, StudioLaunch, ToolInfo, ToolResult, parse_studios, parse_tool_result,
    parse_tools,
};

/// MCP protocol version sent in `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Default maximum response line length (8 MiB) to bound memory use.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

const MAX_STDERR_LINES: usize = 20;
const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

/// Client connected to a Roblox Studio MCP server over stdio.
///
/// Dropping the client kills the server process tree via `swarm-platform`'s job-object /
/// process-group supervision. Call [`Self::close`] for an explicit async shutdown.
pub struct StudioClient {
    child: Option<PipedChild>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<BufReader<tokio::process::ChildStdout>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    stderr_recent: Arc<Mutex<VecDeque<String>>>,
    next_id: u64,
    request_timeout: Duration,
    max_line_bytes: usize,
    server_info: Option<Value>,
}

impl std::fmt::Debug for StudioClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StudioClient")
            .field("pid", &self.pid())
            .field("next_id", &self.next_id)
            .field("request_timeout", &self.request_timeout)
            .field("server_info", &self.server_info)
            .finish_non_exhaustive()
    }
}

impl Drop for StudioClient {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        // `self.child` drops next, which triggers `KillOnDrop` + Windows JobObject / Unix
        // ProcessGroup termination of the whole server process tree.
    }
}

impl StudioClient {
    /// Start the MCP server and complete the `initialize` / `notifications/initialized` handshake.
    pub async fn connect(launch: StudioLaunch, timeout: Duration) -> Result<Self, StudioError> {
        let mut spec = ProcessSpec::new(&launch.program, timeout).args(&launch.args);
        if let Some(dir) = &launch.cwd {
            spec = spec.cwd(dir);
        }
        for (key, value) in &launch.env_set {
            spec = spec.env(key, value);
        }

        let mut child = spawn_piped(&spec)?;
        let stdin = child
            .take_stdin()
            .ok_or_else(|| StudioError::Protocol("MCP server stdin pipe unavailable".into()))?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| StudioError::Protocol("MCP server stdout pipe unavailable".into()))?;

        let stderr_recent = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let stderr_task = child.take_stderr().map(|stderr| {
            let recent = Arc::clone(&stderr_recent);
            tokio::spawn(async move {
                drain_stderr(stderr, recent).await;
            })
        });

        let mut client = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
            stderr_task,
            stderr_recent,
            next_id: 1,
            request_timeout: timeout,
            max_line_bytes: MAX_LINE_BYTES,
            server_info: None,
        };

        let init_params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "swarm",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let init_result = client.request("initialize", init_params).await?;
        client.server_info = init_result.get("serverInfo").cloned();
        client.notify("notifications/initialized", None).await?;
        Ok(client)
    }

    /// OS process id of the MCP server child, if still running.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(PipedChild::id)
    }

    /// Server metadata returned by `initialize`, if any.
    pub fn server_info(&self) -> Option<&Value> {
        self.server_info.as_ref()
    }

    /// Update the per-request timeout used for subsequent calls.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }

    /// List tools exposed by the Studio MCP server (`tools/list`).
    pub async fn list_tools(&mut self) -> Result<Vec<ToolInfo>, StudioError> {
        let result = self.request("tools/list", json!({})).await?;
        Ok(parse_tools(&result))
    }

    /// Invoke an MCP tool by name (`tools/call`).
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<ToolResult, StudioError> {
        let params = json!({
            "name": name,
            "arguments": arguments,
        });
        match self.request("tools/call", params).await {
            Ok(result) => Ok(parse_tool_result(result)),
            Err(StudioError::Rpc { code, message, .. }) => Err(StudioError::Tool {
                tool: name.to_owned(),
                code: Some(code),
                message,
            }),
            Err(other) => Err(other),
        }
    }

    /// List Roblox Studio instances connected to the server (`list_roblox_studios`).
    pub async fn list_studios(&mut self) -> Result<Vec<StudioInstance>, StudioError> {
        let result = self.call_tool("list_roblox_studios", json!({})).await?;
        if result.is_error {
            let message = result.joined_text();
            return Err(StudioError::Tool {
                tool: "list_roblox_studios".into(),
                code: None,
                message: if message.is_empty() {
                    "server reported an error".into()
                } else {
                    message
                },
            });
        }
        Ok(parse_studios(&result))
    }

    /// Invoke a tool targeted at a specific Studio instance by inserting `studio_id` into `args`.
    pub async fn call_on(
        &mut self,
        studio_id: &str,
        tool: &str,
        mut args: Value,
    ) -> Result<ToolResult, StudioError> {
        if args.is_null() {
            args = json!({});
        }
        let Some(map) = args.as_object_mut() else {
            return Err(StudioError::Tool {
                tool: tool.to_owned(),
                code: None,
                message: "tool arguments must be a JSON object".into(),
            });
        };
        map.insert("studio_id".into(), Value::String(studio_id.to_owned()));
        self.call_tool(tool, args).await
    }

    /// Kill the MCP server process tree and close all pipes.
    pub async fn close(&mut self) {
        self.stdin = None;
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), StudioError> {
        let msg = match params {
            Some(p) => json!({ "jsonrpc": "2.0", "method": method, "params": p }),
            None => json!({ "jsonrpc": "2.0", "method": method }),
        };
        let deadline = Instant::now() + self.request_timeout;
        self.write_json_line(&msg, method, deadline).await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, StudioError> {
        if self.stdin.is_none() || self.stdout.is_none() {
            return Err(StudioError::Closed);
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let deadline = Instant::now() + self.request_timeout;
        self.write_json_line(&msg, method, deadline).await?;
        self.read_response(id, method, deadline).await
    }

    async fn write_json_line(
        &mut self,
        msg: &Value,
        method: &str,
        deadline: Instant,
    ) -> Result<(), StudioError> {
        let mut line = serde_json::to_string(msg)
            .map_err(|e| StudioError::Protocol(format!("could not encode request: {e}")))?;
        line.push('\n');

        let Some(stdin) = self.stdin.as_mut() else {
            return Err(StudioError::Closed);
        };
        let write_res = tokio::time::timeout_at(deadline, async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        })
        .await;

        match write_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                Err(self.server_closed().await)
            }
            Ok(Err(e)) => Err(StudioError::Io(e)),
            Err(_) => Err(StudioError::Timeout {
                method: method.to_owned(),
                timeout: self.request_timeout,
            }),
        }
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        method: &str,
        deadline: Instant,
    ) -> Result<Value, StudioError> {
        loop {
            let max_line = self.max_line_bytes;
            let Some(stdout) = self.stdout.as_mut() else {
                return Err(StudioError::Closed);
            };
            let read_res =
                tokio::time::timeout_at(deadline, read_line_capped(stdout, max_line)).await;

            let (line, truncated) = match read_res {
                Ok(Ok(Some(pair))) => pair,
                Ok(Ok(None)) => return Err(self.server_closed().await),
                Ok(Err(e)) => return Err(StudioError::Io(e)),
                Err(_) => {
                    return Err(StudioError::Timeout {
                        method: method.to_owned(),
                        timeout: self.request_timeout,
                    });
                }
            };

            if truncated {
                return Err(StudioError::Protocol(format!(
                    "server response line exceeded {} bytes",
                    self.max_line_bytes
                )));
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                // Skip non-JSON lines (e.g. startup banners or debug prints) before the answer.
                continue;
            };
            let Some(obj) = value.as_object() else {
                continue;
            };
            // Ignore notifications (no id) and server-initiated requests (have `method`).
            if obj.contains_key("method") {
                continue;
            }
            let Some(resp_id) = obj.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if resp_id != expected_id {
                continue;
            }

            if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown JSON-RPC error")
                    .to_owned();
                let data = err.get("data").cloned();
                return Err(StudioError::Rpc {
                    code,
                    message,
                    data,
                });
            }
            if let Some(result) = obj.get("result") {
                return Ok(result.clone());
            }
            return Err(StudioError::Protocol(
                "JSON-RPC response missing both `result` and `error`".into(),
            ));
        }
    }

    async fn server_closed(&self) -> StudioError {
        // Yield briefly so the stderr drainer can capture any final message printed before exit.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let lines: Vec<String> = {
            let guard = self
                .stderr_recent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.iter().cloned().collect()
        };
        let detail = if lines.is_empty() {
            String::new()
        } else {
            format!(" (stderr: {})", lines.join(" | "))
        };
        StudioError::ServerClosed { detail }
    }
}

async fn drain_stderr(stderr: tokio::process::ChildStderr, recent: Arc<Mutex<VecDeque<String>>>) {
    let mut reader = BufReader::new(stderr);
    while let Ok(Some((line, _))) = read_line_capped(&mut reader, MAX_STDERR_LINE_BYTES).await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut guard = recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_STDERR_LINES {
            let _ = guard.pop_front();
        }
        guard.push_back(trimmed.to_owned());
    }
}
