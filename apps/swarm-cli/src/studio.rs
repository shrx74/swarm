//! `swarm-cli studio ...`: inspect connected Roblox Studio instances via MCP.

use std::io::Write;
use std::time::Duration;

use anyhow::bail;
#[cfg(windows)]
use swarm_studio::StudioError;
use swarm_studio::{StudioClient, StudioInstance, StudioLaunch};

/// Default timeout for connecting to the Studio MCP server and listing instances.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(windows)]
const MISSING_LAUNCHER_MSG: &str =
    "Roblox Studio's MCP server was not found; open Studio once with the MCP plugin enabled";

/// Resolve how to start the Studio MCP server from `--command` or the platform default.
pub fn resolve_launch(command: &[String]) -> anyhow::Result<StudioLaunch> {
    if let Some((program, args)) = command.split_first() {
        return Ok(StudioLaunch::custom(program, args));
    }

    #[cfg(windows)]
    {
        match StudioLaunch::default_windows() {
            Ok(launch) => Ok(launch),
            Err(StudioError::LauncherNotFound { .. }) => bail!("{MISSING_LAUNCHER_MSG}"),
            Err(err) => Err(err.into()),
        }
    }

    #[cfg(not(windows))]
    {
        bail!(
            "Roblox Studio's MCP server is Windows/Mac only; pass --command <program> [args...] \
             to use a custom MCP server"
        );
    }
}

/// Connect to the Studio MCP server, list connected Studio instances, and print them as a table
/// or JSON.
pub async fn list(
    launch: StudioLaunch,
    as_json: bool,
    timeout: Duration,
    out: &mut dyn Write,
) -> anyhow::Result<Vec<StudioInstance>> {
    let mut client = StudioClient::connect(launch, timeout).await?;
    let studios_res = client.list_studios().await;
    client.close().await;
    let studios = studios_res?;

    if as_json {
        writeln!(out, "{}", serde_json::to_string_pretty(&studios)?)?;
        return Ok(studios);
    }

    if studios.is_empty() {
        writeln!(
            out,
            "No Roblox Studio instances connected. Open a place in Studio with the MCP plugin \
             enabled."
        )?;
        return Ok(studios);
    }

    let rows: Vec<Vec<String>> = studios
        .iter()
        .map(|s| {
            vec![
                s.id.clone(),
                if s.name.is_empty() {
                    "-".into()
                } else {
                    s.name.clone()
                },
                s.mode.clone().unwrap_or_else(|| "-".into()),
                s.state.clone().unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    crate::agent::table(out, &["ID", "NAME", "MODE", "STATE"], &rows)?;
    Ok(studios)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn resolve_launch_accepts_custom_command() {
        let launch = resolve_launch(&["my-mcp".into(), "--flag".into()]).unwrap();
        assert_eq!(launch.program, std::path::PathBuf::from("my-mcp"));
        assert_eq!(launch.args, vec![std::ffi::OsString::from("--flag")]);
    }

    #[tokio::test]
    async fn list_prints_table_and_json_against_fake_agent() {
        let Some(exe) = swarm_testkit::fake_agent_exe() else {
            return;
        };
        let launch = StudioLaunch::custom(&exe, ["mcp"]);
        let mut buf = Vec::new();
        let studios = list(launch, false, Duration::from_secs(10), &mut buf)
            .await
            .unwrap();
        assert_eq!(studios.len(), 2);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("ID"), "{text}");
        assert!(text.contains("NAME"), "{text}");
        assert!(text.contains("MODE"), "{text}");
        assert!(text.contains("STATE"), "{text}");
        assert!(text.contains("studio-1"), "{text}");
        assert!(text.contains("MyGame.rbxl"), "{text}");

        let launch_json = StudioLaunch::custom(&exe, ["mcp"]);
        let mut json_buf = Vec::new();
        list(launch_json, true, Duration::from_secs(10), &mut json_buf)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 2);

        let launch_empty = StudioLaunch::custom(&exe, ["mcp", "--empty-studios"]);
        let mut empty_buf = Vec::new();
        let empty = list(launch_empty, false, Duration::from_secs(10), &mut empty_buf)
            .await
            .unwrap();
        assert!(empty.is_empty());
        let empty_text = String::from_utf8(empty_buf).unwrap();
        assert!(
            empty_text.contains("No Roblox Studio instances connected"),
            "{empty_text}"
        );
    }
}
