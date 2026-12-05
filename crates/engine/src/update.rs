//! Update checks for desktop app startup (M7.5).
//!
//! The engine checks GitHub Releases for the workspace repository and emits an event when a newer
//! stable version is available. Network errors are silent to users.

use std::time::Duration;

use semver::Version;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use swarm_platform::process::{self, ProcessSpec};

/// Timeout for one GitHub releases request.
pub const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(8);

/// Information shown when a newer stable release exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// Version string from the release tag.
    pub version: String,
    /// GitHub release page to open in the browser.
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseInfo {
    tag_name: String,
    html_url: String,
    prerelease: bool,
}

/// Check for a newer stable release of `repository_url` than `current_version`.
pub async fn check_for_update(
    current_version: &str,
    repository_url: &str,
) -> Option<AvailableUpdate> {
    let (owner, repo) = match repository_slug(repository_url) {
        Some(slug) => slug,
        None => return None,
    };
    let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let json = match fetch_release_json(&url).await {
        Ok(json) => json,
        Err(error) => {
            eprintln!("swarm: debug: update check request failed: {error}");
            return None;
        }
    };
    match parse_update(&json, current_version) {
        Ok(update) => update,
        Err(error) => {
            eprintln!("swarm: debug: update check parse failed: {error}");
            None
        }
    }
}

async fn fetch_release_json(url: &str) -> Result<String, String> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let spec = ProcessSpec::new(curl, UPDATE_CHECK_TIMEOUT).args([
        "--silent",
        "--show-error",
        "--location",
        "--fail",
        "--header",
        "Accept: application/vnd.github+json",
        "--header",
        "User-Agent: project-swarm-update-check",
        url,
    ]);
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .map_err(|e| e.to_string())?;
    if !outcome.success() {
        return Err(format!("curl exited {:?}", outcome.exit_code));
    }
    let body = lines
        .iter()
        .filter(|line| line.stream == process::Stream::Stdout)
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if body.trim().is_empty() {
        return Err("empty response body".into());
    }
    Ok(body)
}

fn parse_update(json: &str, current_version: &str) -> Result<Option<AvailableUpdate>, String> {
    let release = parse_release_json(json)?;
    if release.prerelease {
        return Ok(None);
    }
    let latest =
        parse_release_tag(&release.tag_name).ok_or_else(|| "invalid tag_name".to_owned())?;
    if latest.pre.is_empty() && is_newer_stable(current_version, &latest.to_string()) {
        Ok(Some(AvailableUpdate {
            version: latest.to_string(),
            url: release.html_url,
        }))
    } else {
        Ok(None)
    }
}

fn parse_release_json(json: &str) -> Result<ReleaseInfo, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let tag_name = value
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing tag_name".to_owned())?
        .to_owned();
    let html_url = value
        .get("html_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing html_url".to_owned())?
        .to_owned();
    let prerelease = value
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ReleaseInfo {
        tag_name,
        html_url,
        prerelease,
    })
}

fn parse_release_tag(tag: &str) -> Option<Version> {
    let raw = tag.trim();
    let clean = raw.strip_prefix('v').unwrap_or(raw);
    Version::parse(clean).ok()
}

pub fn is_newer_stable(current_version: &str, latest_version: &str) -> bool {
    let Some(current) = parse_release_tag(current_version) else {
        return false;
    };
    let Some(latest) = parse_release_tag(latest_version) else {
        return false;
    };
    if !current.pre.is_empty() || !latest.pre.is_empty() {
        return false;
    }
    latest > current
}

fn repository_slug(repository_url: &str) -> Option<(String, String)> {
    let clean = repository_url.trim().trim_end_matches('/');
    let without_git = clean.strip_suffix(".git").unwrap_or(clean);
    let rest = without_git
        .strip_prefix("https://github.com/")
        .or_else(|| without_git.strip_prefix("http://github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner.to_owned(), repo.to_owned()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn version_compare_ignores_prerelease() {
        assert!(is_newer_stable("0.1.0", "0.2.0"));
        assert!(!is_newer_stable("0.2.0", "0.1.0"));
        assert!(!is_newer_stable("0.1.0", "0.1.0-beta.1"));
        assert!(!is_newer_stable("0.1.0-beta.1", "0.2.0"));
        assert!(!is_newer_stable("not-semver", "0.2.0"));
    }

    #[test]
    fn parse_release_json_is_defensive() {
        let json = r#"{"tag_name":"v1.2.3","html_url":"https://github.com/x/y/releases/tag/v1.2.3","prerelease":false}"#;
        let release = parse_release_json(json).unwrap();
        assert_eq!(release.tag_name, "v1.2.3");
        assert_eq!(
            release.html_url,
            "https://github.com/x/y/releases/tag/v1.2.3"
        );
        assert!(!release.prerelease);
        assert!(parse_release_json(r#"{"tag_name":"v1.2.3"}"#).is_err());
        assert!(parse_release_json(r#"{"html_url":"https://x"}"#).is_err());
        assert!(parse_release_json("not json").is_err());
    }

    #[test]
    fn parse_update_skips_prerelease_and_older() {
        let newer = r#"{"tag_name":"v0.2.0","html_url":"https://example/releases/v0.2.0","prerelease":false}"#;
        let pre = r#"{"tag_name":"v0.2.0-rc.1","html_url":"https://example/releases/v0.2.0-rc.1","prerelease":true}"#;
        let older = r#"{"tag_name":"v0.0.9","html_url":"https://example/releases/v0.0.9","prerelease":false}"#;
        let update = parse_update(newer, "0.1.0").unwrap().unwrap();
        assert_eq!(update.version, "0.2.0");
        assert!(parse_update(pre, "0.1.0").unwrap().is_none());
        assert!(parse_update(older, "0.1.0").unwrap().is_none());
    }

    #[test]
    fn repository_slug_reads_github_urls() {
        assert_eq!(
            repository_slug("https://github.com/shrx74/swarm/"),
            Some(("shrx74".into(), "swarm".into()))
        );
        assert_eq!(
            repository_slug("https://github.com/shrx74/swarm.git"),
            Some(("shrx74".into(), "swarm".into()))
        );
        assert_eq!(repository_slug("https://example.com/x/y"), None);
    }
}
