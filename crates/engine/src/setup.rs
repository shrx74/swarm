//! First-run wizard persistence (`wizard.json`), profile discovery, and repo inspection.
//!
//! All filesystem and git work happens in the engine, never on the UI thread.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use swarm_platform::fs::write_atomic;

use crate::preview::DEFAULT_PROJECT_FILE;

/// File name of the first-run wizard settings inside Swarm's data folder.
pub const WIZARD_FILE: &str = "wizard.json";

/// Current format version of [`WizardSettings`].
pub const WIZARD_SETTINGS_VERSION: u32 = 1;

fn default_version() -> u32 {
    WIZARD_SETTINGS_VERSION
}

/// Persisted first-run wizard settings (`<data_dir>/wizard.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WizardSettings {
    /// Format version; see [`WIZARD_SETTINGS_VERSION`].
    #[serde(default = "default_version")]
    pub version: u32,
    /// Chosen game repository folder, if any.
    pub repo: Option<PathBuf>,
    /// Chosen project profile name or path, if any.
    pub profile: Option<String>,
    /// Whether the user finished or skipped the first-run wizard.
    pub first_run_done: bool,
}

impl Default for WizardSettings {
    fn default() -> Self {
        Self {
            version: WIZARD_SETTINGS_VERSION,
            repo: None,
            profile: None,
            first_run_done: false,
        }
    }
}

/// Load `wizard.json` from `data_dir`, returning [`WizardSettings::default`] when absent.
pub fn load_wizard_settings(data_dir: &Path) -> Result<WizardSettings, String> {
    let path = data_dir.join(WIZARD_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WizardSettings::default());
        }
        Err(err) => {
            return Err(format!(
                "could not read wizard settings {}: {err}",
                path.display()
            ));
        }
    };

    #[derive(Deserialize)]
    struct VersionOnly {
        #[serde(default = "default_version")]
        version: u32,
    }
    let header: VersionOnly = serde_json::from_slice(&bytes)
        .map_err(|err| format!("could not parse wizard settings {}: {err}", path.display()))?;
    if header.version > WIZARD_SETTINGS_VERSION {
        return Err(format!(
            "wizard settings {} were written by a newer Swarm (version {}, this build reads {})",
            path.display(),
            header.version,
            WIZARD_SETTINGS_VERSION
        ));
    }

    serde_json::from_slice::<WizardSettings>(&bytes)
        .map_err(|err| format!("could not parse wizard settings {}: {err}", path.display()))
}

/// Atomically persist `wizard.json` inside `data_dir`.
pub fn save_wizard_settings(data_dir: &Path, settings: &WizardSettings) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|err| {
        format!(
            "could not create the data folder {}: {err}",
            data_dir.display()
        )
    })?;
    let mut to_write = settings.clone();
    to_write.version = WIZARD_SETTINGS_VERSION;
    let json = serde_json::to_vec_pretty(&to_write)
        .map_err(|err| format!("could not encode wizard settings: {err}"))?;
    let path = data_dir.join(WIZARD_FILE);
    write_atomic(&path, &json)
        .map_err(|err| format!("could not write wizard settings {}: {err}", path.display()))
}

/// Candidate directories that may contain shipped project profiles (`*.toml`).
pub fn profile_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.join("profiles"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join("profiles");
        if !dirs.iter().any(|d| d == &candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// Discover available project profile names (`*.toml` stems) from the default search folders.
pub fn discover_profiles() -> Vec<String> {
    discover_profiles_in(&profile_search_dirs())
}

/// Discover available project profile names (`*.toml` stems) in `dirs`, sorted and unique.
pub fn discover_profiles_in(dirs: &[PathBuf]) -> Vec<String> {
    let mut names = BTreeSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !stem.trim().is_empty()
            {
                names.insert(stem.to_owned());
            }
        }
    }
    names.into_iter().collect()
}

/// Resolve a profile path or bare profile name (e.g. `"roblox"`) against the shipped profile dirs.
pub fn resolve_profile_path(path: &Path) -> PathBuf {
    resolve_profile_path_in(path, &profile_search_dirs())
}

/// Resolve a profile path or bare profile name against `dirs`.
pub fn resolve_profile_path_in(path: &Path, dirs: &[PathBuf]) -> PathBuf {
    if path.is_file() {
        return path.to_path_buf();
    }
    // Only look up bare names (no directory component) in the shipped profiles folders.
    if path.components().count() == 1
        && let Some(raw) = path.file_name().and_then(|n| n.to_str())
    {
        let file_name = if raw.ends_with(".toml") {
            raw.to_owned()
        } else {
            format!("{raw}.toml")
        };
        for dir in dirs {
            let candidate = dir.join(&file_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    path.to_path_buf()
}

/// Result of inspecting a candidate game repository folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInspection {
    /// Inspected folder path.
    pub path: PathBuf,
    /// Whether `git` recognises this folder as a repository.
    pub is_git_repo: bool,
    /// Whether `default.project.json` exists directly in this folder.
    pub has_rojo_project: bool,
    /// Human-readable summary for the UI.
    pub message: String,
}

/// Check whether `path` is a Git repository and contains a Rojo `default.project.json`.
pub async fn inspect_repo(path: PathBuf) -> RepoInspection {
    if !path.is_dir() {
        let message = format!("Folder does not exist: {}", path.display());
        return RepoInspection {
            path,
            is_git_repo: false,
            has_rojo_project: false,
            message,
        };
    }

    let is_git_repo = swarm_git::common_git_dir(&path).await.is_ok();
    let has_rojo_project = path.join(DEFAULT_PROJECT_FILE).is_file();
    let message = match (is_git_repo, has_rojo_project) {
        (true, true) => {
            format!("Git repository with Rojo project ({DEFAULT_PROJECT_FILE}).")
        }
        (true, false) => {
            format!("Git repository (no {DEFAULT_PROJECT_FILE} found).")
        }
        (false, true) => {
            format!("Not a Git repository ({DEFAULT_PROJECT_FILE} found).")
        }
        (false, false) => "Not a Git repository.".into(),
    };
    RepoInspection {
        path,
        is_git_repo,
        has_rojo_project,
        message,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::time::Instant;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "swarm-setup-{tag}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wizard_settings_round_trip_and_missing_is_default() {
        let dir = temp_dir("round-trip");
        let missing = load_wizard_settings(&dir).unwrap();
        assert_eq!(missing, WizardSettings::default());
        assert!(!missing.first_run_done);

        let saved = WizardSettings {
            version: WIZARD_SETTINGS_VERSION,
            repo: Some(PathBuf::from(r"C:\my-game")),
            profile: Some("roblox".into()),
            first_run_done: true,
        };
        save_wizard_settings(&dir, &saved).unwrap();
        let loaded = load_wizard_settings(&dir).unwrap();
        assert_eq!(loaded, saved);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wizard_settings_rejects_newer_version() {
        let dir = temp_dir("newer-version");
        std::fs::write(
            dir.join(WIZARD_FILE),
            r#"{"version": 99, "repo": null, "profile": null, "first_run_done": false}"#,
        )
        .unwrap();
        let err = load_wizard_settings(&dir).unwrap_err();
        assert!(err.contains("newer Swarm"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_profiles_finds_toml_stems_sorted_and_unique() {
        let dir = temp_dir("profiles");
        let first = dir.join("a");
        let second = dir.join("b");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("roblox.toml"), "").unwrap();
        std::fs::write(first.join("readme.md"), "").unwrap();
        std::fs::write(second.join("custom.toml"), "").unwrap();
        std::fs::write(second.join("roblox.toml"), "").unwrap();

        let found = discover_profiles_in(&[first, second]);
        assert_eq!(found, vec!["custom".to_owned(), "roblox".to_owned()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_profile_path_finds_named_profile_in_dir() {
        let dir = temp_dir("resolve-profile");
        let file = dir.join("roblox.toml");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            resolve_profile_path_in(Path::new("roblox"), std::slice::from_ref(&dir)),
            file
        );
        assert_eq!(
            resolve_profile_path_in(Path::new("roblox.toml"), std::slice::from_ref(&dir)),
            file
        );
        assert_eq!(resolve_profile_path_in(&file, &[]), file);
        assert_eq!(
            resolve_profile_path_in(Path::new("missing"), std::slice::from_ref(&dir)),
            PathBuf::from("missing")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
