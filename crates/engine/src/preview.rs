//! Optional per-task Rojo preview ports and preview project files.
//!
//! Only the main checkout runs `rojo serve` into the user's primary Roblox Studio session. When a
//! user wants to preview an in-flight task worktree in a separate Studio place, this module
//! assigns a dedicated localhost port, writes a temporary `.swarm-preview.project.json` with
//! `servePort` overridden, and builds the `rojo serve` command for `swarm_platform::process`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, TcpListener};
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};

use swarm_core::TaskId;

/// First port in the default Rojo preview range (one above Rojo's default `34872`).
pub const DEFAULT_PORT_START: u16 = 34873;

/// Last port (inclusive) in the default Rojo preview range.
pub const DEFAULT_PORT_END: u16 = 34899;

/// Name of the temporary Rojo project file written into a task worktree.
pub const PREVIEW_PROJECT_FILE: &str = ".swarm-preview.project.json";

/// Why a preview port could not be allocated or a preview project file could not be written.
#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    /// Every port in the configured range is either allocated or already bound on localhost.
    #[error("no free preview port in range {start}..={end}")]
    NoFreePort {
        /// First port in the pool range.
        start: u16,
        /// Last port (inclusive) in the pool range.
        end: u16,
    },
    /// `project_file` is empty, absolute, or escapes the worktree.
    #[error("invalid Rojo project file path {path:?}: {reason}")]
    InvalidProjectFile {
        /// The rejected project file argument.
        path: PathBuf,
        /// Why the path was rejected.
        reason: &'static str,
    },
    /// Reading the source Rojo project file failed (including when it does not exist).
    #[error("could not read Rojo project file {path:?}: {source}")]
    ReadProject {
        /// Path to the project file that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The source Rojo project file is not valid JSON.
    #[error("invalid JSON in Rojo project file {path:?}: {source}")]
    InvalidJson {
        /// Path to the project file that failed to parse.
        path: PathBuf,
        /// JSON parse error.
        #[source]
        source: serde_json::Error,
    },
    /// The source Rojo project file's top-level JSON value is not an object.
    #[error("Rojo project file {path:?} must have a JSON object at the top level")]
    NotAnObject {
        /// Path to the project file whose root was not an object.
        path: PathBuf,
    },
    /// Writing the generated preview project file failed.
    #[error("could not write preview project file {path:?}: {source}")]
    WriteProject {
        /// Destination preview project file path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

/// Allocates localhost preview ports to tasks from a configurable inclusive range.
#[derive(Debug, Clone)]
pub struct PortPool {
    range: RangeInclusive<u16>,
    by_task: BTreeMap<TaskId, u16>,
    in_use: BTreeSet<u16>,
}

impl Default for PortPool {
    fn default() -> Self {
        Self::new(DEFAULT_PORT_START..=DEFAULT_PORT_END)
    }
}

impl PortPool {
    /// Create a pool that allocates ports from `range`.
    pub fn new(range: RangeInclusive<u16>) -> Self {
        Self {
            range,
            by_task: BTreeMap::new(),
            in_use: BTreeSet::new(),
        }
    }

    /// The configured inclusive port range.
    pub fn range(&self) -> RangeInclusive<u16> {
        self.range.clone()
    }

    /// Return the port already assigned to `task`, or allocate the first free port in the range.
    ///
    /// Ports already handed out to other tasks and ports currently bound on `127.0.0.1` are
    /// skipped. Returns [`PreviewError::NoFreePort`] if no port in the range is available.
    pub fn allocate(&mut self, task: TaskId) -> Result<u16, PreviewError> {
        if let Some(&port) = self.by_task.get(&task) {
            return Ok(port);
        }
        for port in self.range.clone() {
            if port == 0 || self.in_use.contains(&port) {
                continue;
            }
            if is_port_free(port) {
                self.by_task.insert(task, port);
                self.in_use.insert(port);
                return Ok(port);
            }
        }
        Err(PreviewError::NoFreePort {
            start: *self.range.start(),
            end: *self.range.end(),
        })
    }

    /// Release any port currently assigned to `task`.
    pub fn release(&mut self, task: TaskId) {
        if let Some(port) = self.by_task.remove(&task) {
            self.in_use.remove(&port);
        }
    }

    /// Return the port currently assigned to `task`, if any.
    pub fn port_of(&self, task: TaskId) -> Option<u16> {
        self.by_task.get(&task).copied()
    }
}

fn is_port_free(port: u16) -> bool {
    match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(listener) => {
            drop(listener);
            true
        }
        Err(_) => false,
    }
}

/// Read `project_file` from `worktree`, override its top-level `servePort` with `port`, and write
/// the result to `.swarm-preview.project.json` in `worktree`.
///
/// `project_file` must be a plain relative path inside `worktree`; absolute paths and any `..`
/// component are rejected.
pub fn write_preview_project(
    worktree: &Path,
    project_file: &str,
    port: u16,
) -> Result<PathBuf, PreviewError> {
    let rel = validate_project_file(project_file)?;
    let source_path = worktree.join(rel);
    let raw =
        std::fs::read_to_string(&source_path).map_err(|source| PreviewError::ReadProject {
            path: source_path.clone(),
            source,
        })?;
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|source| PreviewError::InvalidJson {
            path: source_path.clone(),
            source,
        })?;
    let Some(obj) = value.as_object_mut() else {
        return Err(PreviewError::NotAnObject { path: source_path });
    };
    obj.insert("servePort".to_owned(), serde_json::Value::from(port));

    let dest_path = worktree.join(PREVIEW_PROJECT_FILE);
    let mut rendered =
        serde_json::to_string_pretty(&value).map_err(|source| PreviewError::WriteProject {
            path: dest_path.clone(),
            source: std::io::Error::other(source),
        })?;
    rendered.push('\n');
    std::fs::write(&dest_path, rendered).map_err(|source| PreviewError::WriteProject {
        path: dest_path.clone(),
        source,
    })?;
    Ok(dest_path)
}

fn validate_project_file(project_file: &str) -> Result<&Path, PreviewError> {
    let path = Path::new(project_file);
    if project_file.is_empty() {
        return Err(PreviewError::InvalidProjectFile {
            path: path.to_path_buf(),
            reason: "path must not be empty",
        });
    }
    if path.is_absolute() {
        return Err(PreviewError::InvalidProjectFile {
            path: path.to_path_buf(),
            reason: "path must be relative to the worktree",
        });
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(PreviewError::InvalidProjectFile {
                    path: path.to_path_buf(),
                    reason: "path must be relative to the worktree",
                });
            }
            Component::ParentDir => {
                return Err(PreviewError::InvalidProjectFile {
                    path: path.to_path_buf(),
                    reason: "path must not contain '..'",
                });
            }
            Component::CurDir => {}
            Component::Normal(_) => {
                has_normal = true;
            }
        }
    }
    if !has_normal {
        return Err(PreviewError::InvalidProjectFile {
            path: path.to_path_buf(),
            reason: "path must name a file inside the worktree",
        });
    }
    Ok(path)
}

/// Build the `(program, args)` pair to serve a worktree's preview project with Rojo.
///
/// The caller is expected to run the returned command through `swarm_platform::process`.
pub fn serve_command(preview_file: &Path) -> (String, Vec<String>) {
    (
        "rojo".to_owned(),
        vec![
            "serve".to_owned(),
            preview_file.to_string_lossy().into_owned(),
        ],
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::net::{Ipv4Addr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use swarm_core::TaskId;

    use super::{
        DEFAULT_PORT_END, DEFAULT_PORT_START, PREVIEW_PROJECT_FILE, PortPool, PreviewError,
        serve_command, write_preview_project,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("swarm-preview-test-{name}-{pid}-{seq}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn bind_ephemeral() -> (TcpListener, u16) {
        for _ in 0..32 {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            if port <= u16::MAX - 20 {
                return (listener, port);
            }
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[test]
    fn the_preview_file_is_one_git_never_commits() {
        assert!(swarm_git::SWARM_SCRATCH_FILES.contains(&PREVIEW_PROJECT_FILE));
    }

    #[test]
    fn default_pool_uses_expected_range() {
        let pool = PortPool::default();
        assert_eq!(pool.range(), DEFAULT_PORT_START..=DEFAULT_PORT_END);
        assert_eq!(pool.range(), 34873..=34899);
    }

    #[test]
    fn same_task_gets_same_port() {
        let (probe, base) = bind_ephemeral();
        drop(probe);
        let mut pool = PortPool::new(base..=base.saturating_add(16));

        let first = pool.allocate(TaskId(1)).unwrap();
        let second = pool.allocate(TaskId(1)).unwrap();
        assert_eq!(first, second);
        assert_eq!(pool.port_of(TaskId(1)), Some(first));
    }

    #[test]
    fn two_tasks_get_different_ports() {
        let (probe, base) = bind_ephemeral();
        drop(probe);
        let mut pool = PortPool::new(base..=base.saturating_add(16));

        let p1 = pool.allocate(TaskId(1)).unwrap();
        let p2 = pool.allocate(TaskId(2)).unwrap();
        assert_ne!(p1, p2);
        assert_eq!(pool.port_of(TaskId(1)), Some(p1));
        assert_eq!(pool.port_of(TaskId(2)), Some(p2));
    }

    #[test]
    fn busy_port_is_skipped() {
        let (occupied, busy_port) = bind_ephemeral();
        let end = busy_port.saturating_add(20);
        let mut pool = PortPool::new(busy_port..=end);

        let allocated = pool.allocate(TaskId(7)).unwrap();
        assert_ne!(allocated, busy_port);
        assert!((busy_port..=end).contains(&allocated));
        assert_eq!(pool.port_of(TaskId(7)), Some(allocated));
        drop(occupied);
    }

    #[test]
    fn exhausted_pool_returns_no_free_port() {
        let (occupied, busy_port) = bind_ephemeral();
        let mut pool = PortPool::new(busy_port..=busy_port);

        let err = pool.allocate(TaskId(1)).unwrap_err();
        assert!(matches!(
            err,
            PreviewError::NoFreePort { start, end } if start == busy_port && end == busy_port
        ));
        drop(occupied);
    }

    #[test]
    fn release_frees_port_for_reuse() {
        let (probe, port) = bind_ephemeral();
        drop(probe);
        let mut pool = PortPool::new(port..=port);

        let first = pool.allocate(TaskId(1)).unwrap();
        assert_eq!(first, port);
        assert!(matches!(
            pool.allocate(TaskId(2)),
            Err(PreviewError::NoFreePort { .. })
        ));

        pool.release(TaskId(1));
        assert_eq!(pool.port_of(TaskId(1)), None);

        let reused = pool.allocate(TaskId(2)).unwrap();
        assert_eq!(reused, port);
        assert_eq!(pool.port_of(TaskId(2)), Some(port));
    }

    #[test]
    fn write_preview_project_sets_serve_port_and_keeps_other_fields() {
        let dir = TempDir::new("ok");
        let original = r#"{
  "name": "my-roblox-game",
  "servePort": 34872,
  "globIgnorePaths": ["**/*.spec.luau"],
  "tree": {
    "$className": "DataModel",
    "ReplicatedStorage": {
      "$path": "src/shared"
    }
  }
}
"#;
        std::fs::write(dir.path().join("default.project.json"), original).unwrap();

        let preview_path =
            write_preview_project(dir.path(), "default.project.json", 34875).unwrap();
        assert_eq!(preview_path, dir.path().join(PREVIEW_PROJECT_FILE));

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&preview_path).unwrap()).unwrap();
        assert_eq!(parsed["servePort"], serde_json::json!(34875));
        assert_eq!(parsed["name"], serde_json::json!("my-roblox-game"));
        assert_eq!(
            parsed["globIgnorePaths"],
            serde_json::json!(["**/*.spec.luau"])
        );
        assert_eq!(
            parsed["tree"]["ReplicatedStorage"]["$path"],
            serde_json::json!("src/shared")
        );

        let untouched = std::fs::read_to_string(dir.path().join("default.project.json")).unwrap();
        assert_eq!(untouched, original);
    }

    #[test]
    fn write_preview_project_rejects_missing_file() {
        let dir = TempDir::new("missing");
        let err = write_preview_project(dir.path(), "default.project.json", 34875).unwrap_err();
        assert!(matches!(
            err,
            PreviewError::ReadProject { path, .. }
                if path == dir.path().join("default.project.json")
        ));
    }

    #[test]
    fn write_preview_project_rejects_invalid_json() {
        let dir = TempDir::new("bad-json");
        std::fs::write(dir.path().join("default.project.json"), "{ not json").unwrap();

        let err = write_preview_project(dir.path(), "default.project.json", 34875).unwrap_err();
        assert!(matches!(
            err,
            PreviewError::InvalidJson { path, .. }
                if path == dir.path().join("default.project.json")
        ));
    }

    #[test]
    fn write_preview_project_rejects_non_object_top_level() {
        let dir = TempDir::new("non-object");
        std::fs::write(dir.path().join("default.project.json"), "[1, 2, 3]").unwrap();

        let err = write_preview_project(dir.path(), "default.project.json", 34875).unwrap_err();
        assert!(matches!(
            err,
            PreviewError::NotAnObject { path }
                if path == dir.path().join("default.project.json")
        ));
    }

    #[test]
    fn write_preview_project_rejects_parent_dir_and_absolute_paths() {
        let dir = TempDir::new("bad-paths");
        let abs = dir
            .path()
            .join("default.project.json")
            .to_string_lossy()
            .into_owned();
        let bad_paths = [
            "",
            ".",
            "..",
            "../default.project.json",
            "sub/../default.project.json",
            "/default.project.json",
            abs.as_str(),
        ];

        for bad in bad_paths {
            let err = write_preview_project(dir.path(), bad, 34875).unwrap_err();
            assert!(
                matches!(err, PreviewError::InvalidProjectFile { .. }),
                "expected InvalidProjectFile for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn serve_command_builds_rojo_serve_invocation() {
        let preview = Path::new("C:\\swarm-wt\\t1\\.swarm-preview.project.json");
        let (program, args) = serve_command(preview);
        assert_eq!(program, "rojo");
        assert_eq!(
            args,
            vec![
                "serve".to_owned(),
                "C:\\swarm-wt\\t1\\.swarm-preview.project.json".to_owned(),
            ]
        );
    }
}
