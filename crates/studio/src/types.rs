//! Launch configuration, MCP tool types and defensive response parsing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StudioError;

/// How to start the Roblox Studio MCP server process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioLaunch {
    /// Executable to run.
    pub program: PathBuf,
    /// Arguments passed to `program`.
    pub args: Vec<OsString>,
    /// Working directory; `None` keeps the current directory.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables set on the child process.
    pub env_set: Vec<(OsString, OsString)>,
}

impl StudioLaunch {
    /// Build a custom launch command (for tests or non-default MCP servers).
    pub fn custom<P, I, S>(program: P, args: I) -> Self
    where
        P: Into<PathBuf>,
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: None,
            env_set: Vec::new(),
        }
    }

    /// Build the default Windows launch command using `%LOCALAPPDATA%\Roblox\mcp.bat`:
    /// `cmd.exe /c "cd /d %LOCALAPPDATA%\Roblox && .\mcp.bat"`.
    pub fn default_windows() -> Result<Self, StudioError> {
        let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
        else {
            return Err(StudioError::LauncherNotFound {
                path: PathBuf::from(r"%LOCALAPPDATA%\Roblox\mcp.bat"),
            });
        };
        Self::default_windows_in(&PathBuf::from(local_app_data))
    }

    /// Like [`Self::default_windows`], but uses the provided `local_app_data` folder.
    pub fn default_windows_in(local_app_data: &Path) -> Result<Self, StudioError> {
        let roblox_dir = local_app_data.join("Roblox");
        let launcher = roblox_dir.join("mcp.bat");
        if !launcher.is_file() {
            return Err(StudioError::LauncherNotFound { path: launcher });
        }
        let cmdline = format!("cd /d {} && .\\mcp.bat", roblox_dir.display());
        Ok(Self {
            program: PathBuf::from("cmd.exe"),
            args: vec![OsString::from("/c"), OsString::from(cmdline)],
            cwd: Some(roblox_dir),
            env_set: Vec::new(),
        })
    }

    /// Set the working directory.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Set an environment variable on the child process.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env_set.push((key.into(), value.into()));
        self
    }
}

/// Metadata for one tool advertised by `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// Tool name (e.g. `list_roblox_studios`, `execute_luau`).
    pub name: String,
    /// Optional human-readable description.
    pub description: Option<String>,
    /// Optional JSON Schema describing tool arguments.
    pub input_schema: Option<Value>,
}

/// Result of a `tools/call` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Whether the tool reported an error (`isError: true`).
    pub is_error: bool,
    /// Text extracted from `content` items of type `"text"`.
    pub text: Vec<String>,
    /// Raw JSON `result` object returned by the server.
    pub raw: Value,
}

impl ToolResult {
    /// Join all text items with newlines.
    pub fn joined_text(&self) -> String {
        self.text.join("\n")
    }
}

/// One connected Roblox Studio session reported by `list_roblox_studios`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioInstance {
    /// Unique Studio identifier passed as `studio_id` to other tools.
    pub id: String,
    /// Human-readable place or window name.
    pub name: String,
    /// Studio mode (e.g. `"Edit"`, `"Play"`), if reported.
    pub mode: Option<String>,
    /// Studio state (e.g. `"Ready"`, `"Running"`), if reported.
    pub state: Option<String>,
}

/// Parse the `tools/list` result defensively, skipping malformed entries.
pub(crate) fn parse_tools(result: &Value) -> Vec<ToolInfo> {
    let Some(items) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let input_schema = item.get("inputSchema").cloned();
            Some(ToolInfo {
                name: name.to_owned(),
                description,
                input_schema,
            })
        })
        .collect()
}

/// Parse the `tools/call` result into [`ToolResult`].
pub(crate) fn parse_tool_result(result: Value) -> ToolResult {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "text")
                })
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    ToolResult {
        is_error,
        text,
        raw: result,
    }
}

/// Parse connected Studio instances from a `list_roblox_studios` [`ToolResult`].
///
/// Exact shapes returned by Roblox's Studio MCP server are treated as unverified: this accepts a
/// JSON array, a wrapper object containing a list (`studios`, `instances`, etc.), or a single
/// studio object, and skips malformed entries rather than failing the whole list.
pub(crate) fn parse_studios(result: &ToolResult) -> Vec<StudioInstance> {
    let mut studios = Vec::new();
    for text in &result.text {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            studios.extend(extract_studio_entries(&parsed));
        }
    }
    if studios.is_empty()
        && let Some(structured) = result.raw.get("structuredContent")
    {
        studios.extend(extract_studio_entries(structured));
    }
    studios
}

fn extract_studio_entries(value: &Value) -> Vec<StudioInstance> {
    match value {
        Value::Array(items) => items.iter().filter_map(parse_one_studio).collect(),
        Value::Object(map) => {
            const LIST_KEYS: &[&str] = &[
                "studios",
                "instances",
                "roblox_studios",
                "items",
                "data",
                "results",
            ];
            for key in LIST_KEYS {
                if let Some(items) = map.get(*key).and_then(Value::as_array) {
                    return items.iter().filter_map(parse_one_studio).collect();
                }
            }
            if let Some(single) = parse_one_studio(value) {
                return vec![single];
            }
            for candidate in map.values() {
                if let Some(items) = candidate.as_array() {
                    let parsed: Vec<_> = items.iter().filter_map(parse_one_studio).collect();
                    if !parsed.is_empty() {
                        return parsed;
                    }
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn parse_one_studio(value: &Value) -> Option<StudioInstance> {
    let obj = value.as_object()?;
    let id = first_id(obj, &["id", "studio_id", "studioId"])?;
    let name = first_string(obj, &["name", "title", "place_name", "placeName"]).unwrap_or_default();
    let mode = first_string(obj, &["mode", "studio_mode", "studioMode"]);
    let state = first_string(obj, &["state", "status"]);
    Some(StudioInstance {
        id,
        name,
        mode,
        state,
    })
}

fn first_id(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match obj.get(*key) {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

fn first_string(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(Value::String(s)) = obj.get(*key) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn default_windows_in_checks_for_mcp_bat() {
        let dir = std::env::temp_dir().join(format!("swarm-studio-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = StudioLaunch::default_windows_in(&dir).unwrap_err();
        assert!(matches!(err, StudioError::LauncherNotFound { .. }));

        let roblox = dir.join("Roblox");
        std::fs::create_dir_all(&roblox).unwrap();
        std::fs::write(roblox.join("mcp.bat"), "@echo off\r\n").unwrap();

        let launch = StudioLaunch::default_windows_in(&dir).unwrap();
        assert_eq!(launch.program, PathBuf::from("cmd.exe"));
        assert_eq!(launch.cwd.as_deref(), Some(roblox.as_path()));
        assert_eq!(launch.args[0], OsString::from("/c"));
        let cmd = launch.args[1].to_string_lossy();
        assert!(cmd.contains("cd /d "));
        assert!(cmd.contains(r".\mcp.bat"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_studios_handles_array_object_and_malformed_entries() {
        let array_res = parse_tool_result(json!({
            "content": [{
                "type": "text",
                "text": r#"[
                    {"id": "s1", "name": "GameA", "mode": "Edit", "state": "Ready"},
                    {"name": "missing-id"},
                    "not-an-object",
                    {"studio_id": 42, "title": "GameB", "status": "Running"}
                ]"#
            }]
        }));
        let studios = parse_studios(&array_res);
        assert_eq!(
            studios,
            vec![
                StudioInstance {
                    id: "s1".into(),
                    name: "GameA".into(),
                    mode: Some("Edit".into()),
                    state: Some("Ready".into()),
                },
                StudioInstance {
                    id: "42".into(),
                    name: "GameB".into(),
                    mode: None,
                    state: Some("Running".into()),
                },
            ]
        );

        let wrapped = parse_tool_result(json!({
            "content": [{
                "type": "text",
                "text": r#"{"studios":[{"id":"x","name":"Place"}]}"#
            }]
        }));
        assert_eq!(parse_studios(&wrapped).len(), 1);

        let junk = parse_tool_result(json!({
            "content": [{"type": "text", "text": "not json at all"}]
        }));
        assert!(parse_studios(&junk).is_empty());
    }
}
