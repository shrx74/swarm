//! Optional per-task Rojo preview ports and preview project files.
//!
//! Only the main checkout runs `rojo serve` into the user's primary Roblox Studio session. When a
//! user wants to preview an in-flight task worktree in a separate Studio place, this module
//! assigns a dedicated localhost port, writes a temporary `.swarm-preview.project.json` with
//! `servePort` overridden, and builds the `rojo serve` command for `swarm_platform::process`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener};
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::TaskId;
use swarm_platform::process::{self, OutputLimit, OutputLine, ProcessSpec};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// First port in the default Rojo preview range (one above Rojo's default `34872`).
pub const DEFAULT_PORT_START: u16 = 34873;

/// Last port (inclusive) in the default Rojo preview range.
pub const DEFAULT_PORT_END: u16 = 34899;

/// Default Rojo project file name in a worktree.
pub const DEFAULT_PROJECT_FILE: &str = "default.project.json";

/// Name of the temporary Rojo project file written into a task worktree.
pub const PREVIEW_PROJECT_FILE: &str = ".swarm-preview.project.json";

/// Maximum number of recent output lines retained by a [`PreviewServer`].
pub const RECENT_OUTPUT_LIMIT: usize = 50;

/// Wall-clock deadline for a long-running preview server process (12 hours).
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);

const PREVIEW_OUTPUT_LIMIT: OutputLimit = OutputLimit {
    max_total_bytes: 4 * 1024 * 1024,
    max_line_bytes: 8 * 1024,
};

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
    /// Starting a preview server requires an active Tokio runtime.
    #[error("could not start preview server: no active Tokio runtime")]
    NoRuntime,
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
/// the result to `.swarm-preview.project.json` beside the source project.
///
/// `project_file` must be a plain relative path inside `worktree`; absolute paths and any `..`
/// component are rejected.
///
/// Returns `(path, removed_stale)`. When a leftover preview file already exists it is removed
/// first (`removed_stale = true`) so a crashed earlier run does not block a new preview.
pub fn write_preview_project(
    worktree: &Path,
    project_file: &str,
    port: u16,
) -> Result<(PathBuf, bool), PreviewError> {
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

    let parent = rel.parent().filter(|parent| !parent.as_os_str().is_empty());
    let dest_dir = if let Some(parent) = parent {
        let canonical_dir = |path: &Path| {
            dunce::canonicalize(path).map_err(|source| PreviewError::WriteProject {
                path: path.join(PREVIEW_PROJECT_FILE),
                source,
            })
        };
        let dir = canonical_dir(&worktree.join(parent))?;
        if !dir.starts_with(canonical_dir(worktree)?) {
            return Err(PreviewError::InvalidProjectFile {
                path: rel.to_path_buf(),
                reason: "project directory must be inside the worktree",
            });
        }
        dir
    } else {
        worktree.to_path_buf()
    };
    let dest_path = dest_dir.join(PREVIEW_PROJECT_FILE);
    let removed_stale = dest_path.exists();
    if removed_stale {
        remove_preview_project(&dest_path)?;
    }
    let mut rendered =
        serde_json::to_string_pretty(&value).map_err(|source| PreviewError::WriteProject {
            path: dest_path.clone(),
            source: std::io::Error::other(source),
        })?;
    rendered.push('\n');
    let mut file =
        std::fs::File::create_new(&dest_path).map_err(|source| PreviewError::WriteProject {
            path: dest_path.clone(),
            source,
        })?;
    if let Err(source) = file.write_all(rendered.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&dest_path);
        return Err(PreviewError::WriteProject {
            path: dest_path,
            source,
        });
    }
    Ok((dest_path, removed_stale))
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

/// Whether a project profile runs Rojo (so the app may offer a per-task preview).
pub fn profile_has_rojo(profile: &crate::checks::ProjectProfile) -> bool {
    profile
        .checks()
        .iter()
        .any(|check| check.program.trim() == "rojo")
}

/// Task states that keep a worktree on disk and may host a preview.
pub fn previewable_state(state: &str) -> bool {
    matches!(state, "running" | "reviewing" | "held")
}

/// Delete a generated `.swarm-preview.project.json`. Missing files are ignored.
pub fn remove_preview_project(path: &Path) -> Result<(), PreviewError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PreviewError::WriteProject {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Store / event-log message when a leftover preview project file is cleared (M6.7.2).
pub const STALE_PREVIEW_REMOVED: &str = "removed a leftover preview file from an earlier run";

/// A preview server plus whether a stale project file had to be cleared first.
#[derive(Debug)]
pub struct StartedPreview {
    /// Running Rojo (or stand-in) process.
    pub server: PreviewServer,
    /// `true` when an existing `.swarm-preview.project.json` was removed before start.
    pub removed_stale: bool,
}

/// Allocate a port, write the preview project, and start the server.
///
/// If `.swarm-preview.project.json` already exists (leftover from a crashed run) it is removed
/// and [`StartedPreview::removed_stale`] is set so the caller can log a warning. Callers that
/// already have a preview running for `task` must refuse before calling this.
///
/// On failure the port is released. Requires an active Tokio runtime
/// ([`PreviewServer::start_project`]).
pub fn start_managed(
    pool: &mut PortPool,
    task: TaskId,
    worktree: &Path,
    project_file: &str,
    rojo: &str,
) -> Result<StartedPreview, PreviewError> {
    let port = pool.allocate(task)?;
    match PreviewServer::start_project(worktree, project_file, port, rojo) {
        Ok((server, removed_stale)) => Ok(StartedPreview {
            server,
            removed_stale,
        }),
        Err(err) => {
            pool.release(task);
            Err(err)
        }
    }
}

/// Stop a preview server, remove its project file, and release its port.
pub async fn stop_managed(
    pool: &mut PortPool,
    task: TaskId,
    server: PreviewServer,
) -> Result<(), PreviewError> {
    let project_path = server.project_path().map(Path::to_path_buf);
    server.stop().await;
    pool.release(task);
    if let Some(path) = project_path {
        remove_preview_project(&path)?;
    }
    Ok(())
}

/// A running `rojo serve` process (or stand-in executable) serving one task's preview port.
///
/// The child process runs through `swarm_platform::process` on a background Tokio task with a
/// 12-hour deadline and capped output. Calling [`PreviewServer::stop`] or dropping the handle
/// cancels the token and tears down the whole process tree.
#[derive(Debug)]
pub struct PreviewServer {
    port: u16,
    project_path: Option<PathBuf>,
    cancel: CancellationToken,
    running: Arc<AtomicBool>,
    recent_output: Arc<Mutex<VecDeque<String>>>,
    task: Option<JoinHandle<()>>,
}

impl PreviewServer {
    /// Write `.swarm-preview.project.json` in `worktree` for `port` and start `rojo serve`.
    ///
    /// `rojo` is the executable name or path (usually `"rojo"`). If blank, the default program
    /// from [`serve_command`] is used.
    pub fn start(worktree: &Path, port: u16, rojo: &str) -> Result<(Self, bool), PreviewError> {
        Self::start_project(worktree, DEFAULT_PROJECT_FILE, port, rojo)
    }

    /// Start Rojo with a preview copy of a worktree-relative project file.
    /// The caller removes the generated file after the server stops.
    ///
    /// The `bool` is `true` when a leftover `.swarm-preview.project.json` was removed first.
    pub fn start_project(
        worktree: &Path,
        project_file: &str,
        port: u16,
        rojo: &str,
    ) -> Result<(Self, bool), PreviewError> {
        tokio::runtime::Handle::try_current().map_err(|_| PreviewError::NoRuntime)?;
        let (preview_file, removed_stale) = write_preview_project(worktree, project_file, port)?;
        let (default_program, mut args) = serve_command(dunce::simplified(&preview_file));
        args.extend(["--address".to_owned(), Ipv4Addr::LOCALHOST.to_string()]);
        let program = if rojo.trim().is_empty() {
            default_program
        } else {
            rojo.to_owned()
        };
        let mut server = Self::start_with(worktree, port, program, args)?;
        server.project_path = Some(preview_file);
        Ok((server, removed_stale))
    }

    /// Start an arbitrary program and argument list in `worktree` as a preview server on `port`.
    pub fn start_with<I, S>(
        worktree: &Path,
        port: u16,
        program: impl Into<PathBuf>,
        args: I,
    ) -> Result<Self, PreviewError>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| PreviewError::NoRuntime)?;
        let cancel = CancellationToken::new();
        let running = Arc::new(AtomicBool::new(true));
        let recent_output = Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_OUTPUT_LIMIT)));

        let spec = ProcessSpec::new(program, PREVIEW_TIMEOUT)
            .args(args)
            .cwd(dunce::simplified(worktree))
            .output_limit(PREVIEW_OUTPUT_LIMIT);

        let task_cancel = cancel.clone();
        let task_running = Arc::clone(&running);
        let task_output = Arc::clone(&recent_output);

        let task = handle.spawn(async move {
            let (tx, mut rx) = mpsc::channel::<OutputLine>(64);
            let output_buf = Arc::clone(&task_output);
            let collect = async move {
                while let Some(line) = rx.recv().await {
                    push_recent_line(&output_buf, line.text);
                }
            };
            let (run_result, ()) = tokio::join!(process::run(spec, tx, task_cancel), collect);
            if let Err(err) = run_result {
                push_recent_line(&task_output, format!("preview process error: {err}"));
            }
            task_running.store(false, Ordering::Release);
        });

        Ok(Self {
            port,
            project_path: None,
            cancel,
            running,
            recent_output,
            task: Some(task),
        })
    }

    /// Preview port this server was started for.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Path of the generated project, if this server started from a Rojo project.
    pub fn project_path(&self) -> Option<&Path> {
        self.project_path.as_deref()
    }

    /// Most recent output lines (up to [`RECENT_OUTPUT_LIMIT`]) from stdout and stderr.
    pub fn recent_output(&self) -> Vec<String> {
        let guard = self
            .recent_output
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.iter().cloned().collect()
    }

    /// Whether the background preview process task is still running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
            && self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    /// Wait for the process and its output collector to finish. Safe to cancel and call again.
    pub async fn wait(&mut self) {
        if let Some(task) = &mut self.task {
            let _ = task.await;
            self.task = None;
        }
        self.running.store(false, Ordering::Release);
    }

    /// Cancel the preview process (killing its process tree) and wait for the task to finish.
    pub async fn stop(mut self) {
        self.cancel.cancel();
        self.wait().await;
    }
}

impl Drop for PreviewServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn push_recent_line(buf: &Mutex<VecDeque<String>>, line: String) {
    let mut guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= RECENT_OUTPUT_LIMIT {
        guard.pop_front();
    }
    guard.push_back(line);
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )]

    use std::net::{Ipv4Addr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use swarm_core::TaskId;

    use super::{
        DEFAULT_PORT_END, DEFAULT_PORT_START, PREVIEW_PROJECT_FILE, PortPool, PreviewError,
        PreviewServer, RECENT_OUTPUT_LIMIT, STALE_PREVIEW_REMOVED, serve_command,
        write_preview_project,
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
        const MAX_ATTEMPTS: usize = 10;
        for _ in 0..MAX_ATTEMPTS {
            let (probe, port) = bind_ephemeral();
            drop(probe);
            let mut pool = PortPool::new(port..=port);

            let first = match pool.allocate(TaskId(1)) {
                Ok(allocated) => allocated,
                Err(PreviewError::NoFreePort { .. }) => continue,
                Err(err) => panic!("unexpected error allocating port {port}: {err}"),
            };
            assert_eq!(first, port);
            assert!(matches!(
                pool.allocate(TaskId(2)),
                Err(PreviewError::NoFreePort { .. })
            ));

            pool.release(TaskId(1));
            assert_eq!(pool.port_of(TaskId(1)), None);

            let reused = match pool.allocate(TaskId(2)) {
                Ok(allocated) => allocated,
                Err(PreviewError::NoFreePort { .. }) => continue,
                Err(err) => panic!("unexpected error re-allocating port {port}: {err}"),
            };
            assert_eq!(reused, port);
            assert_eq!(pool.port_of(TaskId(2)), Some(port));
            return;
        }
        panic!("ephemeral port was reclaimed by another socket on all {MAX_ATTEMPTS} attempts");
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

        let (preview_path, removed_stale) =
            write_preview_project(dir.path(), "default.project.json", 34875).unwrap();
        assert_eq!(preview_path, dir.path().join(PREVIEW_PROJECT_FILE));
        assert!(!removed_stale);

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
    fn write_preview_project_removes_a_leftover_file() {
        let dir = TempDir::new("stale");
        std::fs::write(
            dir.path().join("default.project.json"),
            r#"{"name":"demo","servePort":1,"tree":{}}"#,
        )
        .unwrap();
        let leftover = dir.path().join(PREVIEW_PROJECT_FILE);
        std::fs::write(&leftover, r#"{"name":"old","servePort":9,"tree":{}}"#).unwrap();

        let (preview_path, removed_stale) =
            write_preview_project(dir.path(), "default.project.json", 34875).unwrap();
        assert!(removed_stale);
        assert_eq!(preview_path, leftover);
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&preview_path).unwrap()).unwrap();
        assert_eq!(parsed["servePort"], serde_json::json!(34875));
        assert_eq!(parsed["name"], "demo");
        assert_eq!(
            STALE_PREVIEW_REMOVED,
            "removed a leftover preview file from an earlier run"
        );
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

    fn fake_agent() -> PathBuf {
        swarm_testkit::fake_agent_exe().expect("build swarm-testkit's fake-agent")
    }

    #[tokio::test]
    async fn preview_server_starts_collects_output_and_stops() {
        let dir = TempDir::new("server-stop");
        let server =
            PreviewServer::start_with(dir.path(), 34875, fake_agent(), ["--sleep-ms", "60000"])
                .unwrap();

        assert_eq!(server.port(), 34875);
        assert!(server.is_running());

        tokio::time::timeout(Duration::from_secs(5), async {
            while server.recent_output().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake-agent never emitted its first line");

        assert!(server.is_running());
        assert!(
            server
                .recent_output()
                .iter()
                .any(|line| line.contains(r#""type":"start""#))
        );

        let running = Arc::clone(&server.running);
        tokio::time::timeout(Duration::from_secs(5), server.stop())
            .await
            .expect("preview server did not stop in time");
        assert!(!running.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn dropping_preview_server_stops_the_process() {
        let dir = TempDir::new("server-drop");
        let server =
            PreviewServer::start_with(dir.path(), 34876, fake_agent(), ["--sleep-ms", "60000"])
                .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while server.recent_output().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake-agent never emitted its first line");

        assert!(server.is_running());
        let running = Arc::clone(&server.running);
        drop(server);

        tokio::time::timeout(Duration::from_secs(5), async {
            while running.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("dropping PreviewServer did not stop the process");
    }

    #[tokio::test]
    async fn preview_server_caps_recent_output_lines() {
        let dir = TempDir::new("server-cap");
        let server =
            PreviewServer::start_with(dir.path(), 34877, fake_agent(), ["--spam", "80"]).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while server.is_running() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake-agent did not exit in time");

        let lines = server.recent_output();
        assert_eq!(lines.len(), RECENT_OUTPUT_LIMIT);
        assert!(lines.last().unwrap().contains(r#""type":"result""#));
    }

    #[tokio::test]
    async fn preview_server_start_writes_project_file_and_runs_program() {
        let dir = TempDir::new("server-start");
        std::fs::write(
            dir.path().join("default.project.json"),
            r#"{"name":"demo","tree":{"$className":"DataModel"}}"#,
        )
        .unwrap();

        let fake = fake_agent();
        let (server, removed_stale) =
            PreviewServer::start(dir.path(), 34878, &fake.to_string_lossy()).unwrap();
        assert!(!removed_stale);
        assert_eq!(server.port(), 34878);

        tokio::time::timeout(Duration::from_secs(5), async {
            while server.is_running() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake-agent did not exit in time");

        let preview_path = dir.path().join(PREVIEW_PROJECT_FILE);
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&preview_path).unwrap()).unwrap();
        assert_eq!(parsed["servePort"], serde_json::json!(34878));
        assert!(
            server
                .recent_output()
                .iter()
                .any(|line| line.contains(r#""type":"start""#))
        );
    }
}
