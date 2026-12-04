//! One git worktree per task, outside the repo, on a short path.
//!
//! Swarm creates the worktree, locks it while an agent runs, then unlocks it. Removal happens
//! after merge and retries when Windows still has the folder open. A worktree path that is a
//! symlink or junction is refused: deleting through one can follow it into the main repo.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use swarm_core::{TaskId, Timestamp};
use swarm_platform::process::{ProcessError, Stream, pid_is_live};

/// Where worktrees are created when the caller does not choose a folder.
///
/// Short on purpose (`C:\swarm-wt` on Windows). Not inside the game repo, and not under the
/// user temp folder.
pub fn default_root() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\swarm-wt")
    } else {
        PathBuf::from("/tmp/swarm-wt")
    }
}

/// A worktree Swarm created for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// The main repository.
    pub repo: PathBuf,
    /// The worktree folder (`<root>/t<id>`).
    pub path: PathBuf,
    /// Branch checked out there (`swarm/t<id>`).
    pub branch: String,
    /// Task it belongs to.
    pub task: TaskId,
}

/// A temporary checkout of one commit, with no task branch to merge or delete.
#[derive(Debug)]
pub struct DetachedWorktree {
    repo: PathBuf,
    gitfile: Option<Vec<u8>>,
    /// Folder containing the checkout.
    pub path: PathBuf,
    /// Commit last prepared for an orchestrator question.
    pub commit: String,
}

impl DetachedWorktree {
    /// Verify that Git will use the same administrative directory as at creation.
    pub fn validate(&self) -> Result<(), GitError> {
        refuse_link(&self.path)?;
        let gitfile = self.path.join(".git");
        if self.gitfile.as_ref() != Some(&read_gitfile(&gitfile)?) {
            return Err(GitError::ChangedGitfile(gitfile));
        }
        Ok(())
    }
}

/// Creates, locks and removes worktrees under one root.
#[derive(Debug, Clone)]
pub struct Worktrees {
    root: PathBuf,
    remove_attempts: u32,
    remove_wait: Duration,
    /// Serialises changes to the repo's worktree list and config: git takes a file lock on
    /// `.git/config` and refuses (instead of waiting) when two run at once. Clones share it.
    gate: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Worktrees {
    /// Worktrees under `root`. The folder is created on the first [`create`](Self::create).
    /// `root` must be absolute.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, GitError> {
        let root = root.into();
        if !root.is_absolute() {
            return Err(GitError::NotAbsolute(root));
        }
        Ok(Self {
            root,
            remove_attempts: 8,
            remove_wait: Duration::from_millis(100),
            gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Fewer, shorter remove retries. Tests use this so a failure does not wait.
    pub fn with_remove_retries(mut self, attempts: u32, wait: Duration) -> Self {
        self.remove_attempts = attempts.max(1);
        self.remove_wait = wait;
        self
    }

    /// The folder worktrees are created in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Branch name for `task`.
    pub fn branch_name(task: TaskId) -> String {
        format!("swarm/{task}")
    }

    /// Add a worktree for `task` at `<root>/<task>`, branched from `HEAD`.
    ///
    /// Sets `core.longpaths` on the repo first. Refuses a root that is inside the repo or a
    /// repo that is inside the root, and refuses a path that already exists or is a link.
    pub async fn create(&self, repo: &Path, task: TaskId) -> Result<Worktree, GitError> {
        let (repo, path) = self.prepare_path(repo, &task.to_string())?;
        let branch = Self::branch_name(task);
        let _turn = self.gate.lock().await;
        self.ensure_longpaths(&repo).await?;
        self.git(
            &repo,
            &[
                "-c".into(),
                "core.longpaths=true".into(),
                "worktree".into(),
                "add".into(),
                "-b".into(),
                branch.clone().into(),
                path.clone().into(),
                "HEAD".into(),
            ],
        )
        .await?;
        refuse_link(&path)?;
        Ok(Worktree {
            repo,
            path,
            branch,
            task,
        })
    }

    /// Create a locked, detached checkout at the current tip of the local target branch.
    pub async fn create_detached(
        &self,
        repo: &Path,
        target: &str,
    ) -> Result<DetachedWorktree, GitError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "orch-{}-{}-{}",
            std::process::id(),
            Timestamp::now().0,
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let (repo, path) = self.prepare_path(repo, &name)?;
        let _turn = self.gate.lock().await;
        self.ensure_longpaths(&repo).await?;
        let commit = crate::rev_parse(&repo, &format!("refs/heads/{target}")).await?;
        self.git(
            &repo,
            &[
                "-c".into(),
                "core.longpaths=true".into(),
                "worktree".into(),
                "add".into(),
                "--detach".into(),
                "--lock".into(),
                "--reason".into(),
                "swarm orchestrator".into(),
                "--".into(),
                path.clone().into(),
                commit.clone().into(),
            ],
        )
        .await?;
        refuse_link(&path)?;
        let gitfile = Some(read_gitfile(&path.join(".git"))?);
        Ok(DetachedWorktree {
            repo,
            path,
            commit,
            gitfile,
        })
    }

    /// Move a detached checkout to the latest local target and discard any scratch files.
    pub async fn refresh_detached(
        &self,
        wt: &mut DetachedWorktree,
        target: &str,
    ) -> Result<(), GitError> {
        let commit = crate::rev_parse(&wt.repo, &format!("refs/heads/{target}")).await?;
        self.reset_detached_to(wt, &commit).await?;
        wt.commit = commit;
        Ok(())
    }

    /// Discard tracked and untracked changes since the question began.
    pub async fn reset_detached(&self, wt: &DetachedWorktree) -> Result<(), GitError> {
        self.reset_detached_to(wt, &wt.commit).await
    }

    async fn reset_detached_to(&self, wt: &DetachedWorktree, commit: &str) -> Result<(), GitError> {
        wt.validate()?;
        // An explicit gitfile prevents discovery of an enclosing repo if it went missing.
        let git_dir = [
            "--git-dir".into(),
            ".git".into(),
            "--work-tree".into(),
            ".".into(),
        ];
        self.git(
            &wt.path,
            &[
                git_dir.as_slice(),
                &[
                    "checkout".into(),
                    "--detach".into(),
                    "--force".into(),
                    commit.into(),
                ],
            ]
            .concat(),
        )
        .await?;
        self.git(
            &wt.path,
            &[git_dir.as_slice(), &["clean".into(), "-ffdx".into()]].concat(),
        )
        .await?;
        Ok(())
    }

    /// Find registered orchestrator checkouts under this root whose owner process exited.
    pub async fn abandoned_detached(&self, repo: &Path) -> Result<Vec<DetachedWorktree>, GitError> {
        let root = match dunce::canonicalize(&self.root) {
            Ok(root) => root,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(GitError::Io {
                    path: self.root.clone(),
                    source,
                });
            }
        };
        let repo = absolute_dir(repo)?;
        if overlaps(&root, &repo) {
            return Err(GitError::OverlapsRepo { root, repo });
        }
        let output = crate::run::run_git(
            &repo,
            &[
                "worktree".into(),
                "list".into(),
                "--porcelain".into(),
                "-z".into(),
            ],
            true,
        )
        .await?;
        if !output.outcome.success() {
            return Err(output.command_error());
        }
        if output.outcome.output_capped || output.lines.iter().any(|line| line.truncated) {
            return Err(GitError::InvalidOutput("worktree list --porcelain"));
        }
        let mut abandoned = Vec::new();
        let mut live = std::collections::HashMap::new();
        let fields: Vec<_> = output
            .lines
            .iter()
            .filter(|line| line.stream == Stream::Stdout)
            .map(|line| line.text.as_str())
            .collect();
        for record in fields.split(|field| field.is_empty()) {
            let Some(path) = record
                .iter()
                .find_map(|field| field.strip_prefix("worktree "))
                .map(PathBuf::from)
            else {
                continue;
            };
            if !path.parent().is_some_and(|parent| same_path(parent, &root)) {
                continue;
            }
            let Some(pid) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(orchestrator_pid)
            else {
                continue;
            };
            if pid == std::process::id() {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = live.entry(pid) {
                entry.insert(pid_is_live(pid).await);
            }
            if live.get(&pid) == Some(&Some(false)) {
                let commit = record
                    .iter()
                    .find_map(|field| field.strip_prefix("HEAD "))
                    .unwrap_or_default()
                    .to_owned();
                abandoned.push(DetachedWorktree {
                    repo: repo.clone(),
                    path,
                    commit,
                    gitfile: None,
                });
            }
        }
        Ok(abandoned)
    }

    fn prepare_path(&self, repo: &Path, name: &str) -> Result<(PathBuf, PathBuf), GitError> {
        let repo = absolute_dir(repo)?;
        std::fs::create_dir_all(&self.root).map_err(|source| GitError::Io {
            path: self.root.clone(),
            source,
        })?;
        let root = dunce::canonicalize(&self.root).map_err(|source| GitError::Io {
            path: self.root.clone(),
            source,
        })?;
        if overlaps(&root, &repo) {
            return Err(GitError::OverlapsRepo {
                root,
                repo: repo.clone(),
            });
        }
        let path = root.join(name);
        if path.exists() || path.symlink_metadata().is_ok() {
            refuse_link(&path)?;
            return Err(GitError::AlreadyExists(path));
        }
        Ok((repo, path))
    }

    async fn ensure_longpaths(&self, repo: &Path) -> Result<(), GitError> {
        // Write the setting only when it is missing: every write takes `.git/config`'s lock.
        if !self.longpaths_enabled(repo).await.unwrap_or(false) {
            self.git(
                repo,
                &["config".into(), "core.longpaths".into(), "true".into()],
            )
            .await?;
        }
        Ok(())
    }

    /// Whether `core.longpaths` is on for `repo`.
    pub async fn longpaths_enabled(&self, repo: &Path) -> Result<bool, GitError> {
        let value = self
            .git(
                repo,
                &["config".into(), "--get".into(), "core.longpaths".into()],
            )
            .await?;
        Ok(value.trim() == "true")
    }

    /// Lock `wt` so it is not pruned while an agent is using it.
    pub async fn lock(&self, wt: &Worktree) -> Result<(), GitError> {
        refuse_link(&wt.path)?;
        self.git(
            &wt.repo,
            &[
                "worktree".into(),
                "lock".into(),
                "--reason".into(),
                "swarm".into(),
                "--".into(),
                wt.path.clone().into(),
            ],
        )
        .await?;
        Ok(())
    }

    /// Unlock `wt`.
    pub async fn unlock(&self, wt: &Worktree) -> Result<(), GitError> {
        refuse_link(&wt.path)?;
        self.git(
            &wt.repo,
            &[
                "worktree".into(),
                "unlock".into(),
                "--".into(),
                wt.path.clone().into(),
            ],
        )
        .await?;
        Ok(())
    }

    /// Whether `wt` is locked, from `git worktree list --porcelain`.
    pub async fn is_locked(&self, wt: &Worktree) -> Result<bool, GitError> {
        let text = self
            .git(
                &wt.repo,
                &["worktree".into(), "list".into(), "--porcelain".into()],
            )
            .await?;
        Ok(porcelain_locked(&text, &wt.path))
    }

    /// Unlock if needed, then remove the worktree. Retries when the folder is still open.
    /// A symlink or junction is never removed.
    pub async fn remove(&self, wt: &Worktree) -> Result<(), GitError> {
        self.remove_path(&wt.repo, &wt.path).await
    }

    /// Unlock and discard a detached checkout with the same retries as a task worktree.
    pub async fn remove_detached(&self, wt: &DetachedWorktree) -> Result<(), GitError> {
        self.remove_path(&wt.repo, &wt.path).await
    }

    async fn remove_path(&self, repo: &Path, path: &Path) -> Result<(), GitError> {
        refuse_link(path)?;
        let _turn = self.gate.lock().await;
        let attempts = self.remove_attempts.max(1);
        let mut last = self.remove_once(repo, path).await;
        for _ in 1..attempts {
            if last.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(self.remove_wait).await;
            last = self.remove_once(repo, path).await;
        }
        last
    }

    async fn remove_once(&self, repo: &Path, path: &Path) -> Result<(), GitError> {
        refuse_link(path)?;
        let _ = self
            .git(
                repo,
                &["worktree".into(), "unlock".into(), "--".into(), path.into()],
            )
            .await;
        self.git(
            repo,
            &[
                "worktree".into(),
                "remove".into(),
                "--force".into(),
                "--".into(),
                path.into(),
            ],
        )
        .await?;
        Ok(())
    }

    async fn git(&self, repo: &Path, args: &[OsString]) -> Result<String, GitError> {
        crate::run::git(repo, args).await
    }
}

/// Something went wrong talking to git, before any agent ran.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The installed Git does not support merge previews.
    #[error("merge previews require Git 2.38 or newer (found {0:?})")]
    MergeTreeVersion(String),
    /// Git returned incomplete or malformed output for a structured command.
    #[error("incomplete or malformed output from git {0}")]
    InvalidOutput(&'static str),
    /// The path has to be absolute so the worktree does not depend on the current directory.
    #[error("path {0:?} must be absolute")]
    NotAbsolute(PathBuf),
    /// The worktree root and the repo overlap, so a later delete could reach the repo.
    #[error("worktree root {root:?} overlaps the repo {repo:?}")]
    OverlapsRepo {
        /// The worktree root.
        root: PathBuf,
        /// The repository.
        repo: PathBuf,
    },
    /// A worktree folder is already there.
    #[error("worktree {0:?} already exists")]
    AlreadyExists(PathBuf),
    /// The path is a symlink or junction. Swarm will not follow it.
    #[error("refusing to touch {0:?}: it is a symlink or junction")]
    RefusingLink(PathBuf),
    /// A checkout's administrative pointer changed after creation.
    #[error("orchestrator worktree Git pointer changed: {0:?}")]
    ChangedGitfile(PathBuf),
    /// `git` exited non-zero.
    #[error("git {command} exited {code:?}\n{stderr}{stdout}")]
    Command {
        /// Arguments after `git -C <repo>`.
        command: String,
        /// Exit code, if the process produced one.
        code: Option<i32>,
        /// Standard output.
        stdout: String,
        /// Standard error.
        stderr: String,
    },
    /// The process could not be started.
    #[error("could not run git {command}: {source}")]
    Process {
        /// What we tried to run.
        command: String,
        /// Why it did not start.
        #[source]
        source: ProcessError,
    },
    /// A folder could not be created or inspected.
    #[error("{path:?}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// Commit message was blank.
    #[error("commit message must not be empty")]
    EmptyCommitMessage,
    /// The main checkout is not on the branch Swarm merges into.
    #[error("main checkout is on {found:?}, expected {expected:?}")]
    WrongBranch {
        /// Branch Swarm merges into.
        expected: String,
        /// Branch checked out (empty when HEAD is detached).
        found: String,
    },
    /// Swarm only force-deletes its own `swarm/...` task branches.
    #[error("refusing to delete {0:?}: not a swarm task branch")]
    NotTaskBranch(String),
    /// The main checkout has uncommitted changes to tracked files, so Swarm will not move it.
    #[error("main checkout {repo:?} has uncommitted changes: {}", paths.join(", "))]
    DirtyCheckout {
        /// The main checkout.
        repo: PathBuf,
        /// `git status --porcelain` lines.
        paths: Vec<String>,
    },
}

fn absolute_dir(path: &Path) -> Result<PathBuf, GitError> {
    if !path.is_absolute() {
        return Err(GitError::NotAbsolute(path.to_path_buf()));
    }
    dunce::canonicalize(path).map_err(|source| GitError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn orchestrator_pid(name: &str) -> Option<u32> {
    let (pid, rest) = name.strip_prefix("orch-")?.split_once('-')?;
    let (timestamp, sequence) = rest.split_once('-')?;
    timestamp.parse::<u64>().ok()?;
    sequence.parse::<u64>().ok()?;
    pid.parse().ok()
}

fn read_gitfile(path: &Path) -> Result<Vec<u8>, GitError> {
    let io_error = |source| GitError::Io {
        path: path.to_path_buf(),
        source,
    };
    let metadata = std::fs::symlink_metadata(path).map_err(io_error)?;
    if is_link(&metadata) || !metadata.is_file() || metadata.len() > 64 * 1024 {
        return Err(GitError::ChangedGitfile(path.to_path_buf()));
    }
    // A real gitfile contains a single path. Bound the read in case the file was replaced.
    let mut contents = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(64 * 1024).read_to_end(&mut contents))
        .map_err(io_error)?;
    Ok(contents)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    is_prefix(a, b) || is_prefix(b, a)
}

fn is_prefix(parent: &Path, child: &Path) -> bool {
    let p = parts(parent);
    let c = parts(child);
    !p.is_empty() && c.len() >= p.len() && c.iter().zip(&p).all(|(x, y)| x == y)
}

fn parts(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| {
            let s = c.as_os_str().to_string_lossy().into_owned();
            if cfg!(windows) { s.to_lowercase() } else { s }
        })
        .filter(|s| s != "/" && s != "\\")
        .collect()
}

fn refuse_link(path: &Path) -> Result<(), GitError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(GitError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if is_link(&meta) {
        Err(GitError::RefusingLink(path.to_path_buf()))
    } else {
        Ok(())
    }
}

fn is_link(meta: &std::fs::Metadata) -> bool {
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

fn porcelain_locked(text: &str, path: &Path) -> bool {
    let mut current = false;
    let mut locked = false;
    for line in text.lines() {
        if line.is_empty() {
            current = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            current = same_path(Path::new(rest.trim()), path);
            continue;
        }
        if current && (line == "locked" || line.starts_with("locked ")) {
            locked = true;
        }
    }
    locked
}

fn same_path(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    if fold(a) == fold(b) {
        return true;
    }
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(a), Ok(b)) => fold(&a) == fold(&b),
        _ => false,
    }
}
