//! Update checks and Windows MSI self-update (M7.5 / M7.8).
//!
//! The engine checks GitHub Releases for the workspace repository and emits an event when a newer
//! stable version is available. On Windows it can download the release MSI + `.sha256`, verify the
//! hash, and launch `msiexec` detached. Network errors during the quiet check are silent to users;
//! install failures are reported.

use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use swarm_platform::process::{self, ProcessSpec};

/// Timeout for one GitHub releases metadata request.
pub const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(8);

/// Timeout for downloading the MSI and its checksum (large assets).
#[cfg(windows)]
pub const UPDATE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Information shown when a newer stable release exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// Version string from the release tag.
    pub version: String,
    /// GitHub release page to open in the browser.
    pub url: String,
    /// Windows MSI asset download URL, when the release publishes one.
    pub msi_url: Option<String>,
    /// Matching `.sha256` asset URL for [`Self::msi_url`].
    pub sha256_url: Option<String>,
}

/// A release asset name + browser download URL from the GitHub API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// File name on the release.
    pub name: String,
    /// `browser_download_url` from GitHub.
    pub browser_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseInfo {
    tag_name: String,
    html_url: String,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

/// Outcome of a successful Windows install launch (caller should close the app).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLaunched {
    /// Absolute path of the MSI that `msiexec` is installing.
    pub msi_path: PathBuf,
}

/// Errors from downloading / verifying / launching an update installer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    /// No Windows MSI (or matching checksum) on the release.
    #[error("{0}")]
    NoAsset(String),
    /// URL host/path is not allowed for this repository.
    #[error("{0}")]
    UrlNotAllowed(String),
    /// Download via curl failed.
    #[error("{0}")]
    Download(String),
    /// Checksum file missing, unreadable, or mismatched.
    #[error("{0}")]
    Hash(String),
    /// Could not start msiexec.
    #[error("{0}")]
    Launch(String),
    /// Temp folder / file IO.
    #[error("{0}")]
    Io(String),
    /// Not applicable on this OS.
    #[error("{0}")]
    Unsupported(String),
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
    match parse_update(&json, current_version, &owner, &repo) {
        Ok(update) => update,
        Err(error) => {
            eprintln!("swarm: debug: update check parse failed: {error}");
            None
        }
    }
}

/// Download the Windows MSI for `update`, verify SHA-256, and launch `msiexec /i` detached.
///
/// Temp files go under `temp_root` (must not be the Swarm data folder). On success the caller
/// should ask the app to exit so the installer can replace binaries.
#[cfg(windows)]
pub async fn install_windows_update(
    update: &AvailableUpdate,
    repository_url: &str,
    temp_root: &Path,
) -> Result<InstallLaunched, UpdateError> {
    let (owner, repo) = repository_slug(repository_url).ok_or_else(|| {
        UpdateError::UrlNotAllowed(format!("unsupported repository URL: {repository_url}"))
    })?;

    let msi_url = update.msi_url.as_deref().ok_or_else(|| {
        UpdateError::NoAsset(
            "this release has no Windows MSI asset; open the release page to update manually"
                .into(),
        )
    })?;
    let sha_url = update.sha256_url.as_deref().ok_or_else(|| {
        UpdateError::NoAsset(
            "this release has no MSI checksum (.sha256); refusing to install without verification"
                .into(),
        )
    })?;

    ensure_allowed_asset_url(msi_url, &owner, &repo)?;
    ensure_allowed_asset_url(sha_url, &owner, &repo)?;

    let work = prepare_update_work_dir(temp_root, &update.version)?;

    let msi_name = asset_file_name(msi_url).unwrap_or_else(|| "swarm-update.msi".into());
    let sha_name = asset_file_name(sha_url).unwrap_or_else(|| format!("{msi_name}.sha256"));
    let msi_path = work.join(&msi_name);
    let sha_path = work.join(&sha_name);

    download_to_file(msi_url, &msi_path).await?;
    download_to_file(sha_url, &sha_path).await?;

    verify_downloaded_msi(&msi_path, &sha_path)?;

    launch_msiexec(&msi_path)?;
    Ok(InstallLaunched { msi_path })
}

/// Non-Windows stub: in-app MSI install is Windows-only.
#[cfg(not(windows))]
pub async fn install_windows_update(
    _update: &AvailableUpdate,
    _repository_url: &str,
    _temp_root: &Path,
) -> Result<InstallLaunched, UpdateError> {
    Err(UpdateError::Unsupported(
        "in-app MSI install is only available on Windows; open the release page instead".into(),
    ))
}

/// Pick the Windows MSI and its `.sha256` companion from a release asset list.
///
/// Prefers assets whose names look like `swarm-…-windows….msi` (not `swarm-cli-…`).
pub fn select_windows_msi_assets(
    assets: &[ReleaseAsset],
) -> Option<(&ReleaseAsset, &ReleaseAsset)> {
    let msi = assets.iter().find(|a| is_preferred_windows_msi(&a.name))?;
    let sha_name_a = format!("{}.sha256", msi.name);
    let sha_name_b = msi
        .name
        .strip_suffix(".msi")
        .map(|stem| format!("{stem}.sha256"));
    let sha = assets
        .iter()
        .find(|a| a.name == sha_name_a || sha_name_b.as_ref().is_some_and(|n| a.name == *n))?;
    Some((msi, sha))
}

/// Whether `url` may be downloaded for release assets of `owner/repo`.
///
/// Rejects path traversal / userinfo / fragment encodings (`..`, `\`, `@`, `#`, `%2e`, `%2f`,
/// whitespace, controls). Host must be exactly `github.com` or `objects.githubusercontent.com`
/// (no suffix/prefix tricks). GitHub paths must start with
/// `{owner}/{repo}/releases/download/`.
pub fn is_allowed_asset_url(url: &str, owner: &str, repo: &str) -> bool {
    let trimmed = url.trim();
    if trimmed != url {
        // Leading/trailing whitespace is already suspicious; reject rather than normalize.
        return false;
    }
    if !trimmed.starts_with("https://") {
        // Require HTTPS only (no http://, ftp://, file://, …).
        return false;
    }
    if url_has_disallowed_chars(trimmed) {
        return false;
    }
    let rest = match trimmed.strip_prefix("https://") {
        Some(r) => r,
        None => return false,
    };
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, path),
        None => return false,
    };
    // Exact host match only (case-sensitive as returned by GitHub).
    if host == "github.com" {
        let prefix = format!("{owner}/{repo}/releases/download/");
        return path.starts_with(&prefix);
    }
    if host == "objects.githubusercontent.com" {
        // GitHub release CDN; browser_download_url normally stays on github.com and redirects here.
        return !path.is_empty();
    }
    false
}

fn url_has_disallowed_chars(url: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return true;
    }
    if url.contains("..") || url.contains('\\') || url.contains('@') || url.contains('#') {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    lower.contains("%2e") || lower.contains("%2f")
}

/// Remove any leftover `swarm-update-<version>` folder, then create a fresh one.
pub fn prepare_update_work_dir(temp_root: &Path, version: &str) -> Result<PathBuf, UpdateError> {
    let work = temp_root.join(format!("swarm-update-{}", sanitize_version(version)));
    if work.exists() {
        std::fs::remove_dir_all(&work).map_err(|e| {
            UpdateError::Io(format!(
                "could not remove previous update folder {}: {e}",
                work.display()
            ))
        })?;
    }
    std::fs::create_dir_all(&work).map_err(|e| {
        UpdateError::Io(format!(
            "could not create temp folder {}: {e}",
            work.display()
        ))
    })?;
    Ok(work)
}

/// Read the `.sha256` file next to a downloaded MSI, verify the digest, and delete the MSI on
/// mismatch / unreadable checksum (so a bad download is not left for a later msiexec).
pub fn verify_downloaded_msi(msi_path: &Path, sha_path: &Path) -> Result<(), UpdateError> {
    let expected = match std::fs::read_to_string(sha_path) {
        Ok(text) => text,
        Err(e) => {
            let _ = std::fs::remove_file(msi_path);
            return Err(UpdateError::Hash(format!(
                "could not read checksum file {}: {e}",
                sha_path.display()
            )));
        }
    };
    let expected_hex = match parse_sha256_file(&expected) {
        Ok(hex) => hex,
        Err(e) => {
            let _ = std::fs::remove_file(msi_path);
            return Err(UpdateError::Hash(e));
        }
    };
    let bytes = match std::fs::read(msi_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Err(UpdateError::Io(format!(
                "could not read downloaded MSI {}: {e}",
                msi_path.display()
            )));
        }
    };
    if let Err(e) = verify_sha256(&bytes, &expected_hex) {
        let _ = std::fs::remove_file(msi_path);
        return Err(UpdateError::Hash(e));
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_allowed_asset_url(url: &str, owner: &str, repo: &str) -> Result<(), UpdateError> {
    if is_allowed_asset_url(url, owner, repo) {
        Ok(())
    } else {
        Err(UpdateError::UrlNotAllowed(format!(
            "refusing download from disallowed URL (need github.com/{owner}/{repo}/… or objects.githubusercontent.com): {url}"
        )))
    }
}

/// Read the hex digest from a cargo-dist / sha256sum-style checksum file.
pub fn parse_sha256_file(contents: &str) -> Result<String, String> {
    let line = contents
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "checksum file is empty".to_owned())?;
    let hex = line
        .split_whitespace()
        .next()
        .ok_or_else(|| "checksum file has no hex digest".to_owned())?;
    let hex = hex.to_ascii_lowercase();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("checksum is not a 64-char hex SHA-256: {hex}"));
    }
    Ok(hex)
}

/// Compare `file_bytes` to an expected lowercase hex SHA-256 digest.
pub fn verify_sha256(file_bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid expected SHA-256: {expected}"));
    }
    let actual = hex_encode(&Sha256::digest(file_bytes));
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn is_preferred_windows_msi(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".msi") {
        return false;
    }
    if lower.starts_with("swarm-cli") {
        return false;
    }
    lower.starts_with("swarm")
        && (lower.contains("windows") || lower.contains("pc-windows") || lower.contains("msvc"))
}

#[cfg(windows)]
fn asset_file_name(url: &str) -> Option<String> {
    let path = url.split('?').next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or("");
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn sanitize_version(version: &str) -> String {
    version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    fn nibble(n: u8) -> char {
        match n & 0xf {
            0 => '0',
            1 => '1',
            2 => '2',
            3 => '3',
            4 => '4',
            5 => '5',
            6 => '6',
            7 => '7',
            8 => '8',
            9 => '9',
            10 => 'a',
            11 => 'b',
            12 => 'c',
            13 => 'd',
            14 => 'e',
            _ => 'f',
        }
    }
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        out.push(nibble(b >> 4));
        out.push(nibble(b));
    }
    out
}

#[cfg(windows)]
fn launch_msiexec(msi_path: &Path) -> Result<(), UpdateError> {
    let path = dunce::simplified(msi_path).to_path_buf();
    let path_str = path.to_string_lossy().into_owned();
    if !path.is_file() {
        return Err(UpdateError::Launch(format!(
            "MSI missing after download: {}",
            path.display()
        )));
    }
    process::spawn_detached("msiexec.exe", ["/i", &path_str]).map_err(|e| {
        UpdateError::Launch(format!(
            "could not start msiexec for {}: {e}",
            path.display()
        ))
    })
}

#[cfg(windows)]
async fn download_to_file(url: &str, dest: &Path) -> Result<(), UpdateError> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let dest_str = dest.to_string_lossy().into_owned();
    let spec = ProcessSpec::new(curl, UPDATE_DOWNLOAD_TIMEOUT).args([
        "--silent",
        "--show-error",
        "--location",
        "--fail",
        "--output",
        &dest_str,
        "--header",
        "Accept: application/octet-stream",
        "--header",
        "User-Agent: project-swarm-update",
        url,
    ]);
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .map_err(|e| UpdateError::Download(e.to_string()))?;
    if !outcome.success() {
        let err_tail = lines
            .iter()
            .filter(|l| l.stream == process::Stream::Stderr)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(UpdateError::Download(format!(
            "curl failed for {url} (exit {:?}): {err_tail}",
            outcome.exit_code
        )));
    }
    if !dest.is_file() {
        return Err(UpdateError::Download(format!(
            "download finished but file missing: {}",
            dest.display()
        )));
    }
    Ok(())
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

fn parse_update(
    json: &str,
    current_version: &str,
    owner: &str,
    repo: &str,
) -> Result<Option<AvailableUpdate>, String> {
    let release = parse_release_json(json)?;
    if release.prerelease {
        return Ok(None);
    }
    let latest =
        parse_release_tag(&release.tag_name).ok_or_else(|| "invalid tag_name".to_owned())?;
    if !(latest.pre.is_empty() && is_newer_stable(current_version, &latest.to_string())) {
        return Ok(None);
    }
    let (msi_url, sha256_url) = match select_windows_msi_assets(&release.assets) {
        Some((msi, sha)) => {
            let msi_ok = is_allowed_asset_url(&msi.browser_download_url, owner, repo);
            let sha_ok = is_allowed_asset_url(&sha.browser_download_url, owner, repo);
            if msi_ok && sha_ok {
                (
                    Some(msi.browser_download_url.clone()),
                    Some(sha.browser_download_url.clone()),
                )
            } else {
                (None, None)
            }
        }
        None => (None, None),
    };
    Ok(Some(AvailableUpdate {
        version: latest.to_string(),
        url: release.html_url,
        msi_url,
        sha256_url,
    }))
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
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_owned();
                    let browser_download_url =
                        item.get("browser_download_url")?.as_str()?.to_owned();
                    Some(ReleaseAsset {
                        name,
                        browser_download_url,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ReleaseInfo {
        tag_name,
        html_url,
        prerelease,
        assets,
    })
}

fn parse_release_tag(tag: &str) -> Option<Version> {
    let raw = tag.trim();
    let clean = raw.strip_prefix('v').unwrap_or(raw);
    Version::parse(clean).ok()
}

/// Whether `latest_version` is a newer stable release than `current_version`.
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
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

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
        assert!(release.assets.is_empty());
        assert!(parse_release_json(r#"{"tag_name":"v1.2.3"}"#).is_err());
        assert!(parse_release_json(r#"{"html_url":"https://x"}"#).is_err());
        assert!(parse_release_json("not json").is_err());
    }

    #[test]
    fn parse_update_skips_prerelease_and_older() {
        let newer = r#"{"tag_name":"v0.2.0","html_url":"https://github.com/o/r/releases/v0.2.0","prerelease":false,"assets":[]}"#;
        let pre = r#"{"tag_name":"v0.2.0-rc.1","html_url":"https://github.com/o/r/releases/v0.2.0-rc.1","prerelease":true}"#;
        let older = r#"{"tag_name":"v0.0.9","html_url":"https://github.com/o/r/releases/v0.0.9","prerelease":false}"#;
        let update = parse_update(newer, "0.1.0", "o", "r").unwrap().unwrap();
        assert_eq!(update.version, "0.2.0");
        assert!(update.msi_url.is_none());
        assert!(parse_update(pre, "0.1.0", "o", "r").unwrap().is_none());
        assert!(parse_update(older, "0.1.0", "o", "r").unwrap().is_none());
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

    #[test]
    fn select_windows_msi_prefers_swarm_over_cli() {
        let assets = vec![
            ReleaseAsset {
                name: "swarm-cli-x86_64-pc-windows-msvc.msi".into(),
                browser_download_url: "https://github.com/o/r/releases/download/v0.2.0/swarm-cli-x86_64-pc-windows-msvc.msi".into(),
            },
            ReleaseAsset {
                name: "swarm-x86_64-pc-windows-msvc.msi".into(),
                browser_download_url: "https://github.com/o/r/releases/download/v0.2.0/swarm-x86_64-pc-windows-msvc.msi".into(),
            },
            ReleaseAsset {
                name: "swarm-x86_64-pc-windows-msvc.msi.sha256".into(),
                browser_download_url: "https://github.com/o/r/releases/download/v0.2.0/swarm-x86_64-pc-windows-msvc.msi.sha256".into(),
            },
        ];
        let (msi, sha) = select_windows_msi_assets(&assets).unwrap();
        assert_eq!(msi.name, "swarm-x86_64-pc-windows-msvc.msi");
        assert_eq!(sha.name, "swarm-x86_64-pc-windows-msvc.msi.sha256");
    }

    #[test]
    fn select_windows_msi_requires_checksum() {
        let assets = vec![ReleaseAsset {
            name: "swarm-x86_64-pc-windows-msvc.msi".into(),
            browser_download_url: "https://github.com/o/r/releases/download/v1/swarm.msi".into(),
        }];
        assert!(select_windows_msi_assets(&assets).is_none());
    }

    #[test]
    fn url_allow_list_accepts_github_release_and_cdn() {
        assert!(is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(is_allowed_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123/abc",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/evil/swarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://evil.example/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "ftp://github.com/shrx74/swarm/x",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_dot_dot() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/../evil/swarm.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_backslash() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0\\swarm.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_at_sign() {
        assert!(!is_allowed_asset_url(
            "https://evil@github.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_hash_fragment() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi#frag",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_encoded_dot() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/%2e%2e/evil.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/%2E%2E/evil.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_encoded_slash() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74%2fswarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74%2Fswarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_whitespace() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi ",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0/sw arm.msi",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_rejects_control_characters() {
        assert!(!is_allowed_asset_url(
            "https://github.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi\n",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn url_allow_list_requires_exact_host() {
        assert!(!is_allowed_asset_url(
            "https://github.com.evil/shrx74/swarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://notgithub.com/shrx74/swarm/releases/download/v0.2.0/swarm.msi",
            "shrx74",
            "swarm"
        ));
        assert!(!is_allowed_asset_url(
            "https://objects.githubusercontent.com.evil/asset",
            "shrx74",
            "swarm"
        ));
    }

    #[test]
    fn prepare_update_work_dir_removes_stale_folder() {
        let root = std::env::temp_dir().join(format!("swarm-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stale = root.join("swarm-update-1.2.3");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("old.bin"), b"stale").unwrap();
        let work = prepare_update_work_dir(&root, "1.2.3").unwrap();
        assert_eq!(work, stale);
        assert!(work.is_dir());
        assert!(!work.join("old.bin").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_downloaded_msi_deletes_file_on_hash_mismatch() {
        let root = std::env::temp_dir().join(format!("swarm-hash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let msi = root.join("fixture.msi");
        let sha = root.join("fixture.msi.sha256");
        std::fs::write(&msi, b"not-the-right-bytes").unwrap();
        // SHA-256 of empty string — will not match the MSI bytes.
        std::fs::write(
            &sha,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
        )
        .unwrap();
        let err = verify_downloaded_msi(&msi, &sha).unwrap_err();
        assert!(matches!(err, UpdateError::Hash(_)));
        assert!(
            !msi.exists(),
            "MSI must be deleted after a checksum mismatch"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_downloaded_msi_accepts_matching_fixture() {
        let root = std::env::temp_dir().join(format!("swarm-hash-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let msi = root.join("fixture.msi");
        let sha = root.join("fixture.msi.sha256");
        let bytes = b"hello swarm fixture";
        std::fs::write(&msi, bytes).unwrap();
        let digest = hex_encode(&Sha256::digest(bytes));
        std::fs::write(&sha, format!("{digest}\n")).unwrap();
        verify_downloaded_msi(&msi, &sha).unwrap();
        assert!(msi.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_sha256_file_reads_dist_and_sha256sum_formats() {
        assert_eq!(
            parse_sha256_file("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\n")
                .unwrap(),
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        );
        assert_eq!(
            parse_sha256_file(
                "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789  swarm.msi\n"
            )
            .unwrap(),
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        );
        assert!(parse_sha256_file("").is_err());
        assert!(parse_sha256_file("not-a-hash\n").is_err());
    }

    #[test]
    fn verify_sha256_accepts_match_and_rejects_mismatch() {
        let data = b"hello swarm";
        let digest = hex_encode(&Sha256::digest(data));
        verify_sha256(data, &digest).unwrap();
        assert!(verify_sha256(data, &"0".repeat(64)).is_err());
        assert!(verify_sha256(data, "short").is_err());
    }

    #[test]
    fn parse_update_fills_msi_urls_from_assets() {
        let json = r#"{
            "tag_name":"v0.2.0",
            "html_url":"https://github.com/o/r/releases/tag/v0.2.0",
            "prerelease":false,
            "assets":[
                {
                    "name":"swarm-x86_64-pc-windows-msvc.msi",
                    "browser_download_url":"https://github.com/o/r/releases/download/v0.2.0/swarm-x86_64-pc-windows-msvc.msi"
                },
                {
                    "name":"swarm-x86_64-pc-windows-msvc.msi.sha256",
                    "browser_download_url":"https://github.com/o/r/releases/download/v0.2.0/swarm-x86_64-pc-windows-msvc.msi.sha256"
                }
            ]
        }"#;
        let update = parse_update(json, "0.1.0", "o", "r").unwrap().unwrap();
        assert_eq!(
            update.msi_url.as_deref(),
            Some(
                "https://github.com/o/r/releases/download/v0.2.0/swarm-x86_64-pc-windows-msvc.msi"
            )
        );
        assert!(update.sha256_url.is_some());
    }

    #[test]
    fn hex_encode_matches_known_vector() {
        // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        assert_eq!(
            hex_encode(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
