//! Where Swarm keeps its data, and one profile folder per agent.
//!
//! Each agent gets `<data>/profiles/<agent-id>/`. The provider CLI is pointed at that folder
//! (e.g. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or `HOME`/`USERPROFILE`) and keeps its own login
//! there, so two accounts of one provider never share credentials. Swarm itself never reads the
//! files inside, except its own marker file `.swarm-profile.json`.
//!
//! The data folder is, in order: `SWARM_HOME` if set, else the per-user local data folder
//! (`%LOCALAPPDATA%\Swarm` on Windows, `~/Library/Application Support/Swarm` on macOS,
//! `$XDG_DATA_HOME/swarm` or `~/.local/share/swarm` on Linux). On first start without an
//! override, an existing legacy folder (`Project Swarm` / `project-swarm`) is renamed into the
//! new location when possible — see [`resolve_data_root`]. It is never allowed inside the temp
//! folder: Codex refuses to work there and temp folders get cleaned.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use swarm_core::{AgentId, ProviderKind};

/// Environment variable that overrides the data folder.
pub const SWARM_HOME_VAR: &str = "SWARM_HOME";

/// Current default data-folder leaf name (Windows / macOS).
#[cfg(any(windows, target_os = "macos"))]
pub const DATA_DIR_NAME: &str = "Swarm";

/// Current default data-folder leaf name (Linux / other Unix).
#[cfg(not(any(windows, target_os = "macos")))]
pub const DATA_DIR_NAME: &str = "swarm";

/// Pre-M7.2 data-folder leaf name (Windows / macOS).
#[cfg(any(windows, target_os = "macos"))]
pub const LEGACY_DATA_DIR_NAME: &str = "Project Swarm";

/// Pre-M7.2 data-folder leaf name (Linux / other Unix).
#[cfg(not(any(windows, target_os = "macos")))]
pub const LEGACY_DATA_DIR_NAME: &str = "project-swarm";

/// Name of Swarm's own marker file inside each profile folder.
pub const MARKER_FILE: &str = ".swarm-profile.json";

/// Current version of the marker file format.
pub const MARKER_VERSION: u32 = 1;

/// Well-known database file name inside the data folder (must match `swarm_store::DB_FILE`).
pub const DATA_DB_FILE: &str = "swarm.db";

/// One-time notice from resolving / migrating the data folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataDirNotice {
    /// Renamed the legacy folder onto the new default path.
    Migrated {
        /// Legacy path that was renamed away.
        from: PathBuf,
        /// New path now in use.
        to: PathBuf,
    },
    /// Rename failed; Swarm keeps using the legacy folder.
    MigrationFailed {
        /// Legacy path still in use.
        from: PathBuf,
        /// Intended new path.
        to: PathBuf,
        /// Underlying rename error.
        error: String,
    },
    /// Both folders exist; Swarm uses the new one and leaves the old alone.
    LegacyStillPresent {
        /// Legacy path still on disk.
        legacy: PathBuf,
        /// Path Swarm is using.
        current: PathBuf,
    },
}

impl fmt::Display for DataDirNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Migrated { from, to } => write!(
                f,
                "moved data folder from {} to {}",
                from.display(),
                to.display()
            ),
            Self::MigrationFailed { from, to, error } => write!(
                f,
                "could not move data folder from {} to {} ({error}); still using the old location. Close any programs using files there, then move the folder by hand (or set {SWARM_HOME_VAR})",
                from.display(),
                to.display()
            ),
            Self::LegacyStillPresent { legacy, current } => write!(
                f,
                "using {} (new default); legacy data folder {} is still present and was not touched — delete it by hand if you no longer need it",
                current.display(),
                legacy.display()
            ),
        }
    }
}

/// Errors locating or managing data and profile folders.
#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    /// The OS did not report a per-user data folder and `SWARM_HOME` is not set.
    #[error("could not find a per-user data folder; set {SWARM_HOME_VAR}")]
    NoDataDir,
    /// The data folder is relative; it must be absolute so it does not depend on the cwd.
    #[error("data folder {0:?} must be an absolute path")]
    NotAbsolute(PathBuf),
    /// The data folder is inside the temp folder.
    #[error("data folder {path:?} is inside the temp folder {temp:?}; choose another location")]
    UnderTemp {
        /// The rejected data folder.
        path: PathBuf,
        /// The temp folder it is inside.
        temp: PathBuf,
    },
    /// The folder exists but is not a Swarm profile for this agent; it is left untouched.
    #[error("{path:?} is not a Swarm profile for agent {agent}; refusing to touch it")]
    NotAProfile {
        /// The folder.
        path: PathBuf,
        /// The agent it was expected to belong to.
        agent: AgentId,
    },
    /// The marker file is from a newer Swarm.
    #[error(
        "{path:?} was written by a newer Swarm (marker version {found}, this build reads {MARKER_VERSION})"
    )]
    NewerMarker {
        /// The marker file.
        path: PathBuf,
        /// Version found in it.
        found: u32,
    },
    /// A filesystem operation failed.
    #[error("{action} {path:?}: {source}")]
    Io {
        /// What was being done.
        action: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The path is not a Swarm data folder (no database and no agent profiles).
    #[error(
        "{path:?} does not look like a Swarm data folder (no {DATA_DB_FILE} and no agent profiles); refusing to delete it"
    )]
    NotSwarmData {
        /// The rejected path.
        path: PathBuf,
    },
    /// The path is a drive root, the user's home, or otherwise too dangerous to delete.
    #[error("refusing to delete {path:?}: {reason}")]
    ForbiddenDataPath {
        /// The rejected path.
        path: PathBuf,
        /// Why it was refused.
        reason: &'static str,
    },
    /// The data folder itself is a symlink or junction; deleting through it is refused.
    #[error("{path:?} is a symbolic link or junction; refusing to delete through it")]
    DataPathIsLink {
        /// The rejected path.
        path: PathBuf,
    },
    /// One or more paths could not be removed (others may have been).
    #[error("could not fully delete the data folder {path}: {summary}")]
    DataRemoveFailed {
        /// Root that was being deleted.
        path: PathBuf,
        /// Short summary of failures.
        summary: String,
        /// Every path that failed, with its error.
        failures: Vec<(PathBuf, String)>,
    },
}

/// What `swarm-cli data remove` would delete (or did delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRemovalPlan {
    /// Absolute data folder path.
    pub root: PathBuf,
    /// Number of agent profile folders with a valid marker.
    pub profile_count: usize,
    /// Whether `swarm.db` is present.
    pub has_database: bool,
}

/// Contents of `.swarm-profile.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMarker {
    /// Format version; see [`MARKER_VERSION`].
    pub version: u32,
    /// Agent the folder belongs to.
    pub agent: AgentId,
    /// Provider CLI the folder is for.
    pub provider: ProviderKind,
}

/// One agent's profile folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Agent it belongs to.
    pub agent: AgentId,
    /// Provider it is for.
    pub provider: ProviderKind,
    /// The folder (absolute, without a `\\?\` prefix).
    pub dir: PathBuf,
}

/// Swarm's data folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDirs {
    root: PathBuf,
}

impl AppDirs {
    /// Locate the data folder from `SWARM_HOME` or the OS default, migrating a legacy folder
    /// when needed, and check it is not in temp. Notices are printed to stderr.
    pub fn from_env() -> Result<Self, ProfileError> {
        let (dirs, notices) = Self::from_env_with_notices()?;
        for notice in notices {
            eprintln!("swarm: {notice}");
        }
        Ok(dirs)
    }

    /// Like [`Self::from_env`], but returns migration notices instead of printing them.
    pub fn from_env_with_notices() -> Result<(Self, Vec<DataDirNotice>), ProfileError> {
        let override_dir = std::env::var_os(SWARM_HOME_VAR)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let (root, notices) = if let Some(custom) = override_dir.as_deref() {
            (custom.to_path_buf(), Vec::new())
        } else {
            let preferred = default_root().ok_or(ProfileError::NoDataDir)?;
            let legacy = legacy_root().ok_or(ProfileError::NoDataDir)?;
            resolve_data_root(&preferred, &legacy, None, rename_dir)
        };
        let dirs = Self::new(root, &std::env::temp_dir())?;
        Ok((dirs, notices))
    }

    /// Use `root` as the data folder. `temp` is the temp folder it must not be inside (a
    /// parameter so tests can use their own temp folders). Skips legacy migration — callers that
    /// pass `--data-dir` or a test root already chose the path.
    pub fn new(root: PathBuf, temp: &Path) -> Result<Self, ProfileError> {
        if !root.is_absolute() {
            return Err(ProfileError::NotAbsolute(root));
        }
        let root = clean(&root);
        let temp_clean = clean(temp);
        if is_inside(&root, &temp_clean) {
            return Err(ProfileError::UnderTemp {
                path: root,
                temp: temp_clean,
            });
        }
        Ok(Self { root })
    }

    /// The data folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Folder holding all profiles.
    pub fn profiles_dir(&self) -> PathBuf {
        self.root.join("profiles")
    }

    /// Folder for one agent's profile (may not exist yet).
    pub fn profile_dir(&self, agent: &AgentId) -> PathBuf {
        self.profiles_dir().join(agent.as_str())
    }

    /// Create the agent's profile folder with its marker, or open it if it already exists and
    /// belongs to this agent and provider.
    pub fn ensure_profile(
        &self,
        agent: &AgentId,
        provider: ProviderKind,
    ) -> Result<Profile, ProfileError> {
        let dir = self.profile_dir(agent);
        let marker_path = dir.join(MARKER_FILE);
        if dir.exists() {
            let marker = self.read_marker(agent)?;
            if marker.provider != provider {
                return Err(ProfileError::NotAProfile {
                    path: dir,
                    agent: agent.clone(),
                });
            }
        } else {
            std::fs::create_dir_all(&dir).map_err(|source| ProfileError::Io {
                action: "create",
                path: dir.clone(),
                source,
            })?;
            let marker = ProfileMarker {
                version: MARKER_VERSION,
                agent: agent.clone(),
                provider,
            };
            let json = serde_json::to_vec_pretty(&marker).unwrap_or_default();
            crate::fs::write_atomic(&marker_path, &json).map_err(|source| ProfileError::Io {
                action: "write",
                path: marker_path,
                source,
            })?;
        }
        Ok(Profile {
            agent: agent.clone(),
            provider,
            dir: clean(&dir),
        })
    }

    /// Read and check the marker of an agent's profile folder.
    pub fn read_marker(&self, agent: &AgentId) -> Result<ProfileMarker, ProfileError> {
        let dir = self.profile_dir(agent);
        let path = dir.join(MARKER_FILE);
        let not_profile = || ProfileError::NotAProfile {
            path: dir.clone(),
            agent: agent.clone(),
        };
        let bytes = std::fs::read(&path).map_err(|_| not_profile())?;
        // Read the version first so a newer format gets a clear error, not a parse error.
        #[derive(Deserialize)]
        struct VersionOnly {
            version: u32,
        }
        let version = serde_json::from_slice::<VersionOnly>(&bytes)
            .map_err(|_| not_profile())?
            .version;
        if version > MARKER_VERSION {
            return Err(ProfileError::NewerMarker {
                path,
                found: version,
            });
        }
        let marker: ProfileMarker = serde_json::from_slice(&bytes).map_err(|_| not_profile())?;
        if &marker.agent != agent {
            return Err(not_profile());
        }
        Ok(marker)
    }

    /// List the profiles that have a valid marker. Other folders are skipped.
    pub fn list_profiles(&self) -> Result<Vec<Profile>, ProfileError> {
        let dir = self.profiles_dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(ProfileError::Io {
                    action: "list",
                    path: dir,
                    source,
                });
            }
        };
        let mut out: Vec<Profile> = entries
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|name| AgentId::new(name).ok())
            .filter_map(|agent| {
                let marker = self.read_marker(&agent).ok()?;
                Some(Profile {
                    dir: clean(&self.profile_dir(&agent)),
                    agent,
                    provider: marker.provider,
                })
            })
            .collect();
        out.sort_by(|a, b| a.agent.cmp(&b.agent));
        Ok(out)
    }

    /// Delete an agent's profile folder, including the provider's login inside it. Refuses
    /// anything that is not a real folder carrying this agent's marker (for example a symlink or
    /// junction pointing elsewhere). Returns `false` if there was nothing to delete.
    pub fn remove_profile(&self, agent: &AgentId) -> Result<bool, ProfileError> {
        let dir = self.profile_dir(agent);
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(ProfileError::Io {
                    action: "inspect",
                    path: dir,
                    source,
                });
            }
        };
        if !meta.is_dir() || is_link(&dir, &meta) {
            return Err(ProfileError::NotAProfile {
                path: dir,
                agent: agent.clone(),
            });
        }
        self.read_marker(agent)?;
        std::fs::remove_dir_all(&dir).map_err(|source| ProfileError::Io {
            action: "remove",
            path: dir,
            source,
        })?;
        Ok(true)
    }

    /// Plan a full data-folder wipe for [`prepare_data_removal`].
    pub fn prepare_data_removal(&self) -> Result<DataRemovalPlan, ProfileError> {
        prepare_data_removal(self.root())
    }

    /// Delete this data folder without following junctions or symlinks. See
    /// [`remove_data_folder`].
    pub fn remove_data_folder(&self) -> Result<DataRemovalPlan, ProfileError> {
        remove_data_folder(self.root())
    }
}

/// Inspect `root` for `swarm-cli data remove`: refuse unsafe or non-Swarm paths, else return
/// what would be deleted. Does not create or modify anything.
pub fn prepare_data_removal(root: &Path) -> Result<DataRemovalPlan, ProfileError> {
    let root = clean(root);
    refuse_dangerous_data_path(&root)?;
    let meta = match std::fs::symlink_metadata(&root) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ProfileError::Io {
                action: "inspect",
                path: root,
                source: e,
            });
        }
        Err(source) => {
            return Err(ProfileError::Io {
                action: "inspect",
                path: root,
                source,
            });
        }
    };
    if !meta.is_dir() {
        return Err(ProfileError::ForbiddenDataPath {
            path: root,
            reason: "not a directory",
        });
    }
    if is_link(&root, &meta) {
        return Err(ProfileError::DataPathIsLink { path: root });
    }
    let has_database = root.join(DATA_DB_FILE).is_file();
    let profile_count = count_profile_markers(&root)?;
    if !has_database && profile_count == 0 {
        return Err(ProfileError::NotSwarmData { path: root });
    }
    Ok(DataRemovalPlan {
        root,
        profile_count,
        has_database,
    })
}

/// Delete a Swarm data folder after [`prepare_data_removal`]. Never follows junctions or
/// symlinks (a reparse point is removed as a link, not descended into). Reports every path
/// that could not be removed.
pub fn remove_data_folder(root: &Path) -> Result<DataRemovalPlan, ProfileError> {
    let plan = prepare_data_removal(root)?;
    let mut failures = Vec::new();
    remove_tree_no_follow(&plan.root, &mut failures);
    if !failures.is_empty() {
        let summary = failures
            .iter()
            .map(|(path, err)| format!("{} ({err})", path.display()))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(ProfileError::DataRemoveFailed {
            path: plan.root,
            summary,
            failures,
        });
    }
    Ok(plan)
}

fn refuse_dangerous_data_path(root: &Path) -> Result<(), ProfileError> {
    if is_fs_or_drive_root(root) {
        return Err(ProfileError::ForbiddenDataPath {
            path: root.to_path_buf(),
            reason: "path is a drive or filesystem root",
        });
    }
    if let Some(home) = dirs::home_dir() {
        let home = clean(&home);
        if paths_equal(root, &home) {
            return Err(ProfileError::ForbiddenDataPath {
                path: root.to_path_buf(),
                reason: "path is the user home directory",
            });
        }
    }
    Ok(())
}

fn is_fs_or_drive_root(path: &Path) -> bool {
    use std::path::Component;
    let mut saw_root = false;
    for c in path.components() {
        match c {
            Component::Prefix(_) => {}
            Component::RootDir => saw_root = true,
            _ => return false,
        }
    }
    saw_root
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().into_owned();
                if cfg!(any(windows, target_os = "macos")) {
                    s.to_lowercase()
                } else {
                    s
                }
            })
            .collect()
    };
    norm(a) == norm(b)
}

fn count_profile_markers(root: &Path) -> Result<usize, ProfileError> {
    let dir = root.join("profiles");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(ProfileError::Io {
                action: "list",
                path: dir,
                source,
            });
        }
    };
    let mut count = 0;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.is_dir() || is_link(&path, &meta) {
            continue;
        }
        if path.join(MARKER_FILE).is_file() {
            count += 1;
        }
    }
    Ok(count)
}

/// Recursively delete `path` without following reparse points. Failures are appended to
/// `failures`; the function keeps going so every problem is reported.
fn remove_tree_no_follow(path: &Path, failures: &mut Vec<(PathBuf, String)>) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            failures.push((path.to_path_buf(), e.to_string()));
            return;
        }
    };

    if is_link(path, &meta) {
        // Remove the link/junction itself; never descend into the target.
        // A Windows directory symlink reports `is_dir() == false` from symlink_metadata, yet
        // must be removed with `remove_dir`; check the directory attribute instead.
        let result = if link_is_dir(&meta) {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        if let Err(e) = result {
            failures.push((path.to_path_buf(), e.to_string()));
        }
        return;
    }

    if meta.is_dir() {
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) => {
                failures.push((path.to_path_buf(), e.to_string()));
                return;
            }
        };
        for entry in entries.filter_map(Result::ok) {
            remove_tree_no_follow(&entry.path(), failures);
        }
        if let Err(e) = std::fs::remove_dir(path) {
            failures.push((path.to_path_buf(), e.to_string()));
        }
        return;
    }

    if let Err(e) = std::fs::remove_file(path) {
        failures.push((path.to_path_buf(), e.to_string()));
    }
}

fn default_root() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join(DATA_DIR_NAME))
}

fn legacy_root() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join(LEGACY_DATA_DIR_NAME))
}

/// Pick the data-folder path, optionally renaming a legacy folder onto the new default.
///
/// - `override_dir` set (`SWARM_HOME` / `--data-dir`) → use it; no migration.
/// - only `preferred` exists (or neither) → use `preferred`.
/// - only `legacy` exists → try `rename_fn(legacy, preferred)`; on failure keep `legacy`.
/// - both exist → use `preferred` and warn that `legacy` is still there.
/// - rename-only migration: never copy, never delete, never merge two folders.
///
/// `rename_fn` is injectable so tests can force a rename failure without holding real locks.
pub fn resolve_data_root(
    preferred: &Path,
    legacy: &Path,
    override_dir: Option<&Path>,
    rename_fn: fn(&Path, &Path) -> std::io::Result<()>,
) -> (PathBuf, Vec<DataDirNotice>) {
    if let Some(custom) = override_dir {
        return (custom.to_path_buf(), Vec::new());
    }

    let preferred_exists = preferred.exists();
    let legacy_exists = legacy.exists();

    if preferred_exists && legacy_exists {
        return (
            preferred.to_path_buf(),
            vec![DataDirNotice::LegacyStillPresent {
                legacy: legacy.to_path_buf(),
                current: preferred.to_path_buf(),
            }],
        );
    }

    if preferred_exists || !legacy_exists {
        return (preferred.to_path_buf(), Vec::new());
    }

    match rename_fn(legacy, preferred) {
        Ok(()) => (
            preferred.to_path_buf(),
            vec![DataDirNotice::Migrated {
                from: legacy.to_path_buf(),
                to: preferred.to_path_buf(),
            }],
        ),
        Err(error) => (
            legacy.to_path_buf(),
            vec![DataDirNotice::MigrationFailed {
                from: legacy.to_path_buf(),
                to: preferred.to_path_buf(),
                error: error.to_string(),
            }],
        ),
    }
}

fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Absolute path without `\\?\` and with `.`/`..` resolved where the folder exists. Missing
/// folders are cleaned lexically.
fn clean(path: &Path) -> PathBuf {
    if let Ok(real) = dunce::canonicalize(path) {
        return real;
    }
    // Canonicalize the longest existing ancestor, then re-append the rest.
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
    let base = dunce::canonicalize(&existing).unwrap_or(existing);
    rest.into_iter().rev().fold(base, |p, n| p.join(n))
}

/// Whether `path` is `dir` or inside it. Case-insensitive on Windows and macOS.
fn is_inside(path: &Path, dir: &Path) -> bool {
    let norm = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().into_owned();
                if cfg!(any(windows, target_os = "macos")) {
                    s.to_lowercase()
                } else {
                    s
                }
            })
            .filter(|s| s != "\\" && s != "/" && !s.is_empty())
            .collect()
    };
    let (p, d) = (norm(path), norm(dir));
    !d.is_empty() && p.len() >= d.len() && p.iter().zip(&d).all(|(a, b)| a == b)
}

/// Symlinks and, on Windows, junctions/other reparse points.
fn is_link(_path: &Path, meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || is_reparse_point(meta)
}

/// Junctions and other reparse points (Windows only).
#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Whether a link (from `symlink_metadata`) is a directory link (junction or dir symlink).
#[cfg(windows)]
fn link_is_dir(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}

/// On Unix a symlink is always removed with `remove_file`.
#[cfg(not(windows))]
fn link_is_dir(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn inside_check_is_component_wise() {
        assert!(is_inside(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(is_inside(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_inside(Path::new("/a/bc"), Path::new("/a/b")));
        assert!(!is_inside(Path::new("/a"), Path::new("/a/b")));
    }

    #[cfg(windows)]
    #[test]
    fn inside_check_ignores_case_on_windows() {
        assert!(is_inside(
            Path::new(r"C:\Users\Me\AppData\Local\Temp\x"),
            Path::new(r"c:\users\me\appdata\local\temp")
        ));
    }

    #[test]
    fn default_root_is_named_for_the_platform() {
        if let Some(root) = default_root() {
            let name = root
                .file_name()
                .expect("leaf")
                .to_string_lossy()
                .into_owned();
            assert_eq!(name, DATA_DIR_NAME, "{name}");
        }
        if let Some(root) = legacy_root() {
            let name = root
                .file_name()
                .expect("leaf")
                .to_string_lossy()
                .into_owned();
            assert_eq!(name, LEGACY_DATA_DIR_NAME, "{name}");
        }
    }

    fn temp_pair(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir()
            .join("swarm-data-dir-tests")
            .join(format!(
                "{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let preferred = base.join("Swarm");
        let legacy = base.join("Project Swarm");
        (base, preferred, legacy)
    }

    fn ok_rename(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn fail_rename(_from: &Path, _to: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "simulated rename failure",
        ))
    }

    #[test]
    fn resolve_new_only_uses_preferred() {
        let (_base, preferred, legacy) = temp_pair("new-only");
        std::fs::create_dir_all(&preferred).unwrap();
        std::fs::write(preferred.join("marker.txt"), b"ok").unwrap();
        let (root, notices) = resolve_data_root(&preferred, &legacy, None, ok_rename);
        assert_eq!(root, preferred);
        assert!(notices.is_empty());
    }

    #[test]
    fn resolve_neither_uses_preferred() {
        let (_base, preferred, legacy) = temp_pair("neither");
        let (root, notices) = resolve_data_root(&preferred, &legacy, None, ok_rename);
        assert_eq!(root, preferred);
        assert!(notices.is_empty());
        assert!(!preferred.exists());
    }

    #[test]
    fn resolve_old_only_renames_to_new() {
        let (_base, preferred, legacy) = temp_pair("old-only");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("db.sqlite"), b"data").unwrap();
        let profiles = legacy.join("profiles").join("claude-1");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("login.json"), b"{}").unwrap();

        let (root, notices) = resolve_data_root(&preferred, &legacy, None, ok_rename);
        assert_eq!(root, preferred);
        assert_eq!(
            notices,
            vec![DataDirNotice::Migrated {
                from: legacy.clone(),
                to: preferred.clone(),
            }]
        );
        assert!(preferred.join("db.sqlite").is_file());
        assert!(
            preferred
                .join("profiles")
                .join("claude-1")
                .join("login.json")
                .is_file()
        );
        assert!(!legacy.exists());
    }

    #[test]
    fn resolve_both_uses_new_and_warns() {
        let (_base, preferred, legacy) = temp_pair("both");
        std::fs::create_dir_all(&preferred).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(preferred.join("new.txt"), b"n").unwrap();
        std::fs::write(legacy.join("old.txt"), b"o").unwrap();

        let (root, notices) = resolve_data_root(&preferred, &legacy, None, ok_rename);
        assert_eq!(root, preferred);
        assert_eq!(
            notices,
            vec![DataDirNotice::LegacyStillPresent {
                legacy: legacy.clone(),
                current: preferred.clone(),
            }]
        );
        assert!(legacy.join("old.txt").is_file());
        assert!(preferred.join("new.txt").is_file());
    }

    #[test]
    fn resolve_override_skips_migration() {
        let (base, preferred, legacy) = temp_pair("override");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("keep.txt"), b"k").unwrap();
        let custom = base.join("custom-home");
        std::fs::create_dir_all(&custom).unwrap();

        let (root, notices) = resolve_data_root(&preferred, &legacy, Some(&custom), ok_rename);
        assert_eq!(root, custom);
        assert!(notices.is_empty());
        assert!(legacy.join("keep.txt").is_file());
        assert!(!preferred.exists());
    }

    #[test]
    fn resolve_rename_failure_keeps_legacy() {
        let (_base, preferred, legacy) = temp_pair("rename-fail");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("db.sqlite"), b"data").unwrap();

        let (root, notices) = resolve_data_root(&preferred, &legacy, None, fail_rename);
        assert_eq!(root, legacy);
        assert_eq!(notices.len(), 1);
        match notices.first() {
            Some(DataDirNotice::MigrationFailed { from, to, error }) => {
                assert_eq!(from, &legacy);
                assert_eq!(to, &preferred);
                assert!(error.contains("simulated"), "{error}");
            }
            other => panic!("expected MigrationFailed, got {other:?}"),
        }
        assert!(legacy.join("db.sqlite").is_file());
        assert!(!preferred.exists());
    }

    fn data_remove_temp(tag: &str) -> PathBuf {
        let base = std::env::temp_dir()
            .join("swarm-data-remove-tests")
            .join(format!(
                "{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_marker(profile_dir: &Path, agent: &str) {
        std::fs::create_dir_all(profile_dir).unwrap();
        let marker = format!(
            "{{\n  \"version\": 1,\n  \"agent\": \"{agent}\",\n  \"provider\": \"claude\"\n}}\n"
        );
        std::fs::write(profile_dir.join(MARKER_FILE), marker).unwrap();
    }

    #[test]
    fn prepare_data_removal_requires_db_or_profiles() {
        let root = data_remove_temp("empty");
        std::fs::create_dir_all(&root).unwrap();
        let err = prepare_data_removal(&root).unwrap_err();
        assert!(matches!(err, ProfileError::NotSwarmData { .. }), "{err:?}");
    }

    #[test]
    fn prepare_data_removal_accepts_database_only() {
        let root = data_remove_temp("db-only");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(DATA_DB_FILE), b"sqlite").unwrap();
        let plan = prepare_data_removal(&root).unwrap();
        assert_eq!(plan.profile_count, 0);
        assert!(plan.has_database);
    }

    #[test]
    fn prepare_data_removal_counts_profile_markers() {
        let root = data_remove_temp("profiles");
        write_marker(&root.join("profiles").join("claude-1"), "claude-1");
        write_marker(&root.join("profiles").join("codex-1"), "codex-1");
        // Folder without a marker is ignored.
        std::fs::create_dir_all(root.join("profiles").join("junk")).unwrap();
        let plan = prepare_data_removal(&root).unwrap();
        assert_eq!(plan.profile_count, 2);
        assert!(!plan.has_database);
    }

    #[test]
    fn remove_data_folder_deletes_contents() {
        let root = data_remove_temp("wipe");
        std::fs::write(root.join(DATA_DB_FILE), b"sqlite").unwrap();
        write_marker(&root.join("profiles").join("claude-1"), "claude-1");
        std::fs::write(root.join("wizard.json"), b"{}").unwrap();

        let plan = remove_data_folder(&root).unwrap();
        assert_eq!(plan.profile_count, 1);
        assert!(!root.exists());
    }

    #[test]
    fn remove_data_folder_refuses_drive_root() {
        #[cfg(windows)]
        let root = PathBuf::from(r"C:\");
        #[cfg(not(windows))]
        let root = PathBuf::from("/");
        let err = prepare_data_removal(&root).unwrap_err();
        assert!(
            matches!(err, ProfileError::ForbiddenDataPath { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn remove_data_folder_refuses_home_directory() {
        let home = dirs::home_dir().expect("home");
        let err = prepare_data_removal(&home).unwrap_err();
        assert!(
            matches!(err, ProfileError::ForbiddenDataPath { reason, .. } if reason.contains("home")),
            "{err:?}"
        );
    }

    #[test]
    fn remove_data_folder_does_not_follow_symlink_child() {
        let root = data_remove_temp("symlink");
        std::fs::write(root.join(DATA_DB_FILE), b"sqlite").unwrap();
        let outside = data_remove_temp("symlink-target");
        let keep = outside.join("keep.txt");
        std::fs::write(&keep, b"safe").unwrap();
        let link = root.join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        {
            // Directory symlink; may require privilege — skip if the OS refuses.
            if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
                let _ = std::fs::remove_dir_all(&root);
                let _ = std::fs::remove_dir_all(&outside);
                return;
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (root, outside, keep, link);
            return;
        }

        remove_data_folder(&root).unwrap();
        assert!(!root.exists());
        assert!(keep.is_file(), "delete must not follow the symlink target");
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// Junctions need no privilege, so this runs on every Windows machine (the symlink test
    /// above skips without Developer Mode). Regression: a directory link was removed with
    /// `remove_file` and failed with "Access is denied".
    #[cfg(windows)]
    #[test]
    fn remove_data_folder_does_not_follow_junction_child() {
        let root = data_remove_temp("junction");
        std::fs::write(root.join(DATA_DB_FILE), b"sqlite").unwrap();
        let outside = data_remove_temp("junction-target");
        let keep = outside.join("keep.txt");
        std::fs::write(&keep, b"safe").unwrap();
        let link = root.join("linked");
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");

        remove_data_folder(&root).unwrap();
        assert!(!root.exists());
        assert!(keep.is_file(), "delete must not follow the junction target");
        let _ = std::fs::remove_dir_all(&outside);
    }
}
