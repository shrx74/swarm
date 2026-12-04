//! Installation checks for Git, Roblox project tools and the supported agent CLIs.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use swarm_platform::process::{self, EndReason, OutputLimit, ProcessSpec, Stream};
use swarm_platform::program::{self, ResolveError};
use swarm_providers::{
    AntigravityProvider, ClaudeProvider, CodexProvider, CursorProvider, Provider,
};
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_LIMIT: OutputLimit = OutputLimit {
    max_total_bytes: 8 * 1024,
    max_line_bytes: 2 * 1024,
};

/// Result of checking a single tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DoctorStatus {
    /// The tool reported a usable version.
    Ok,
    /// The tool is installed but its version or folder setup could not be confirmed.
    Warn,
    /// The tool was not found on PATH.
    Missing,
    /// The tool cannot run or is too old.
    Fail,
}

/// One tool in the installation report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorItem {
    pub name: String,
    pub status: DoctorStatus,
    pub version: Option<String>,
    pub detail: String,
    pub install_hint: String,
}

/// Installation report in display order, with Git first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub items: Vec<DoctorItem>,
}

impl DoctorReport {
    /// Number of checks with a warning, missing tool or failure.
    pub fn problem_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.status != DoctorStatus::Ok)
            .count()
    }

    /// Git is the only required tool for the doctor's exit status.
    pub fn git_failed(&self) -> bool {
        self.items.iter().any(|item| {
            item.name == "git" && matches!(item.status, DoctorStatus::Missing | DoctorStatus::Fail)
        })
    }
}

/// Check installed versions. Roblox tools use `repo` as their working directory when supplied.
/// All checks use the current PATH and require no Swarm database or agent profiles.
pub async fn run_doctor(repo: Option<&Path>, cancel: CancellationToken) -> DoctorReport {
    let claude = ClaudeProvider::default();
    let codex = CodexProvider { model: None };
    let cursor = CursorProvider { model: None };
    let agy = AntigravityProvider { model: None };
    let (git, rojo, selene, stylua, claude, codex, cursor, agy) = tokio::join!(
        check("git", "https://git-scm.com/downloads", None, &cancel),
        check("rojo", "rokit add rojo-rbx/rojo", repo, &cancel),
        check("selene", "rokit add Kampfkarren/selene", repo, &cancel),
        check("stylua", "rokit add JohnnyMorganz/StyLua", repo, &cancel),
        check(
            claude.executable(),
            "https://code.claude.com/docs/en/setup",
            None,
            &cancel
        ),
        check(
            codex.executable(),
            "npm install -g @openai/codex",
            None,
            &cancel
        ),
        check(
            cursor.executable(),
            "https://cursor.com/docs/cli/installation",
            None,
            &cancel
        ),
        check(
            agy.executable(),
            "https://antigravity.google/cli",
            None,
            &cancel
        ),
    );
    DoctorReport {
        items: vec![git, rojo, selene, stylua, claude, codex, cursor, agy],
    }
}

async fn check(
    name: &str,
    install_hint: &str,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> DoctorItem {
    let mut item = DoctorItem {
        name: name.into(),
        status: DoctorStatus::Fail,
        version: None,
        detail: String::new(),
        install_hint: install_hint.into(),
    };
    // The agent driver uses the same resolver, including Windows npm and Cursor launchers.
    let launch = match program::resolve(name) {
        Ok(launch) => launch,
        Err(error) => {
            if matches!(error, ResolveError::NotFound { .. }) {
                item.status = DoctorStatus::Missing;
            }
            item.detail = error.to_string();
            return item;
        }
    };
    let mut spec = ProcessSpec::from_launch(launch, TIMEOUT)
        .arg("--version")
        .output_limit(OUTPUT_LIMIT);
    if let Some(cwd) = cwd {
        spec = spec.cwd(cwd);
    }
    let (outcome, lines) = match process::run_collect(spec, cancel.clone()).await {
        Ok(result) => result,
        Err(error) => {
            item.detail = error.to_string();
            return item;
        }
    };
    if outcome.end == EndReason::Exited
        && matches!(name, "rojo" | "selene" | "stylua")
        && let Some((status, detail)) = lines.iter().find_map(|line| rokit_issue(&line.text))
    {
        item.status = status;
        item.detail = detail.into();
        return item;
    }
    item.detail = match outcome.end {
        EndReason::TimedOut => "Version check timed out after 10 seconds.".into(),
        EndReason::Cancelled => "Version check cancelled.".into(),
        EndReason::Exited if outcome.success() => {
            let version = [Stream::Stdout, Stream::Stderr]
                .into_iter()
                .find_map(|stream| {
                    lines
                        .iter()
                        .filter(|line| line.stream == stream && !line.truncated)
                        .find_map(|line| parse_version(name, &line.text))
                });
            let (status, detail) = version_status(name, version);
            item.status = status;
            item.version = version.map(|(text, _, _)| text.to_owned());
            detail.into()
        }
        EndReason::Exited => match outcome.exit_code {
            Some(code) => format!("Version check exited with code {code}."),
            None => "Version check ended without an exit code.".into(),
        },
    };
    item
}

fn rokit_issue(line: &str) -> Option<(DoctorStatus, &'static str)> {
    if line.contains("Failed to find tool ") && line.contains(" in any project manifest file") {
        return Some((
            DoctorStatus::Warn,
            "Installed through Rokit but not set up for this folder (add it to the game's rokit.toml).",
        ));
    }
    if line.contains("home directory not found") {
        return Some((
            DoctorStatus::Fail,
            "Rokit could not find the home directory.",
        ));
    }
    None
}

fn version_status(name: &str, version: Option<(&str, u32, u32)>) -> (DoctorStatus, &'static str) {
    match version {
        None => (DoctorStatus::Warn, "Found, but could not read its version."),
        Some((_, major, minor)) if name == "git" && (major, minor) < (2, 38) => (
            DoctorStatus::Fail,
            "Git 2.38 or newer is required for git merge-tree --write-tree.",
        ),
        Some(_) => (DoctorStatus::Ok, "Found on PATH."),
    }
}

fn parse_version<'a>(name: &str, line: &'a str) -> Option<(&'a str, u32, u32)> {
    let line = line.trim();
    let mut words = line.split_ascii_whitespace();
    let first = words.next()?;
    let candidate = if name == "git" {
        line.strip_prefix("git version ")?
            .split_ascii_whitespace()
            .next()?
    } else if first.eq_ignore_ascii_case(name) || (name == "codex" && first == "codex-cli") {
        let next = words.next()?;
        if next == "version" {
            words.next()?
        } else {
            next
        }
    } else {
        first
    };
    let numeric = candidate.strip_prefix('v').unwrap_or(candidate);
    if numeric.len() > 64 {
        return None;
    }
    let (major, remainder) = numeric.split_once('.')?;
    let minor_end = remainder
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(remainder.len());
    let (minor, suffix) = remainder.split_at(minor_end);
    if major.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || (!suffix.is_empty()
            && (suffix.len() == 1
                || !suffix.starts_with(['.', '-', '+'])
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))))
    {
        return None;
    }
    Some((candidate, major.parse().ok()?, minor.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_git_versions_and_enforces_the_minimum() {
        let modern = parse_version("git", "git version 2.55.0.windows.3");
        assert_eq!(modern, Some(("2.55.0.windows.3", 2, 55)));
        assert_eq!(version_status("git", modern).0, DoctorStatus::Ok);
        for (version, status) in [
            ("git version 2.37", DoctorStatus::Fail),
            ("git version 2.38", DoctorStatus::Ok),
            ("git version 3.0", DoctorStatus::Ok),
            ("junk", DoctorStatus::Warn),
            ("git version 4294967296.1", DoctorStatus::Warn),
            ("git version 2.5oops", DoctorStatus::Warn),
        ] {
            assert_eq!(
                version_status("git", parse_version("git", version)).0,
                status
            );
        }
    }

    #[test]
    fn reads_tool_versions_and_recognizes_rokit_setup_errors() {
        for (name, output, expected) in [
            ("claude", "2.1.336 (Claude Code)", "2.1.336"),
            ("codex", "codex-cli 0.174.0", "0.174.0"),
            ("cursor-agent", "2026.12.02-8b70b6c", "2026.12.02-8b70b6c"),
            ("agy", "1.5.24", "1.5.24"),
            ("rojo", "Rojo 7.6.0", "7.6.0"),
            ("selene", "selene 0.29.0", "0.29.0"),
            ("stylua", "stylua 2.4.0", "2.4.0"),
        ] {
            assert_eq!(
                parse_version(name, output).map(|(text, _, _)| text),
                Some(expected)
            );
        }
        let error = "Failed to find tool rojo in any project manifest file";
        let (status, detail) = rokit_issue(error).unwrap();
        assert_eq!(status, DoctorStatus::Warn);
        assert!(detail.contains("rokit.toml"));
        assert_eq!(
            rokit_issue("ERROR home directory not found"),
            Some((
                DoctorStatus::Fail,
                "Rokit could not find the home directory."
            ))
        );
        assert_eq!(rokit_issue("unknown error"), None);
        assert_eq!(parse_version("rojo", error), None);
        assert_eq!(parse_version("agy", "\x1b[0m1.5.24"), None);
    }

    #[tokio::test]
    async fn missing_program_is_reported_in_json() {
        let name = "swarm-doctor-test-nonexistent-tool-f15c0";
        let item = check(name, "install hint", None, &CancellationToken::new()).await;
        let report = DoctorReport { items: vec![item] };
        assert_eq!(report.problem_count(), 1);
        assert!(!report.git_failed());
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::json!({
                "items": [{
                    "name": name,
                    "status": "Missing",
                    "version": null,
                    "detail": format!("{name:?} was not found on PATH"),
                    "install_hint": "install hint"
                }]
            })
        );
    }
}
