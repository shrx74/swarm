//! Where Swarm keeps its data, and one profile folder per agent.
//!
//! Each agent gets `<data>/profiles/<agent-id>/`. The provider CLI is pointed at that folder
//! (e.g. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or `HOME`/`USERPROFILE`) and keeps its own login
//! there, so two accounts of one provider never share credentials. Swarm itself never reads the
//! files inside, except its own marker file `.swarm-profile.json`.
//!
//! The data folder is, in order: `SWARM_HOME` if set, else the per-user local data folder
//! (`%LOCALAPPDATA%\Project Swarm` on Windows, `~/Library/Application Support/Project Swarm` on
//! macOS, `$XDG_DATA_HOME/project-swarm` or `~/.local/share/project-swarm` on Linux). It is never
//! allowed inside the temp folder: Codex refuses to work there and temp folders get cleaned.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use swarm_core::{AgentId, ProviderKind};

/// Environment variable that overrides the data folder.
pub const SWARM_HOME_VAR: &str = "SWARM_HOME";

/// Name of Swarm's own marker file inside each profile folder.
pub const MARKER_FILE: &str = ".swarm-profile.json";

/// Current version of the marker file format.
pub const MARKER_VERSION: u32 = 1;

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
    /// Locate the data folder from `SWARM_HOME` or the OS default, and check it is not in temp.
    pub fn from_env() -> Result<Self, ProfileError> {
        let root = match std::env::var_os(SWARM_HOME_VAR).filter(|v| !v.is_empty()) {
            Some(custom) => PathBuf::from(custom),
            None => default_root().ok_or(ProfileError::NoDataDir)?,
        };
        Self::new(root, &std::env::temp_dir())
    }

    /// Use `root` as the data folder. `temp` is the temp folder it must not be inside (a
    /// parameter so tests can use their own temp folders).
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
}

fn default_root() -> Option<PathBuf> {
    let base = dirs::data_local_dir()?;
    let name = if cfg!(any(windows, target_os = "macos")) {
        "Project Swarm"
    } else {
        "project-swarm"
    };
    Some(base.join(name))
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

#[cfg(test)]
mod tests {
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
            let name = root.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name == "Project Swarm" || name == "project-swarm", "{name}");
        }
    }
}
