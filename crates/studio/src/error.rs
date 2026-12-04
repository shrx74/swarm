//! Error types for the Roblox Studio MCP client.

use std::path::PathBuf;
use std::time::Duration;

use swarm_platform::process::ProcessError;

/// Errors returned by [`crate::StudioClient`] and [`crate::StudioLaunch`].
#[derive(Debug, thiserror::Error)]
pub enum StudioError {
    /// The Roblox Studio MCP launcher (`mcp.bat`) was not found.
    #[error(
        "Roblox Studio's MCP server was not found at {path:?}; \
         open Studio once with the MCP plugin enabled"
    )]
    LauncherNotFound {
        /// Expected launcher path.
        path: PathBuf,
    },
    /// Starting or supervising the MCP server process failed.
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// Reading from or writing to the MCP server's stdio pipes failed.
    #[error("MCP server I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The MCP server closed stdout or exited before answering.
    #[error("MCP server exited unexpectedly{detail}")]
    ServerClosed {
        /// Optional stderr context collected before exit.
        detail: String,
    },
    /// A request did not receive a matching response before the timeout.
    #[error("MCP request `{method}` timed out after {timeout:?}")]
    Timeout {
        /// JSON-RPC method name that timed out.
        method: String,
        /// Timeout duration that elapsed.
        timeout: Duration,
    },
    /// The server returned a JSON-RPC error for a non-tool method.
    #[error("MCP RPC error ({code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Error message from the server.
        message: String,
        /// Optional structured error data.
        data: Option<serde_json::Value>,
    },
    /// A tool call failed (JSON-RPC error, `isError: true`, or invalid arguments).
    #[error("Studio tool `{tool}` failed: {message}")]
    Tool {
        /// Name of the tool that failed.
        tool: String,
        /// JSON-RPC error code, if the failure came from a JSON-RPC error response.
        code: Option<i64>,
        /// Human-readable error message.
        message: String,
    },
    /// Malformed MCP message or a response line exceeding the line-length cap.
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    /// The client has already been closed.
    #[error("Studio MCP client is closed")]
    Closed,
}
