//! Interactive sessions in a pseudo-terminal, used only for provider logins.
//!
//! Logins are the one place a person types into an agent CLI: the CLI asks questions, shows a
//! URL or code, and may refuse to run without a terminal. [`spawn`] starts the program in a
//! pseudo-terminal (ConPTY on Windows) and hands back:
//!
//! - a [`PtySession`] to wait for the end (with an optional deadline and a cancel token),
//! - a [`PtyInput`] handle to type and resize (cloneable, usable while waiting),
//! - a channel of raw output bytes (terminal escape sequences included) for a terminal view.
//!
//! Guarantees: output is capped ([`PtySpec::max_output_bytes`]; the reader keeps draining so the
//! child never blocks), a timeout or cancel kills the **process tree** (`taskkill /T` on Windows,
//! the process group on Unix; both through [`crate::process`]), and dropping a session that is
//! still running kills the child. Headless agent runs never use this; they go through
//! [`crate::process::run`].

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::process::{self, EndReason, MAX_COMMAND_LINE, ProcessSpec};

/// What to start in a pseudo-terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySpec {
    /// Program to start (an absolute path from [`crate::program::resolve`]).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<OsString>,
    /// Environment variables to set (on top of Swarm's own environment).
    pub env_set: Vec<(OsString, OsString)>,
    /// Environment variables to remove.
    pub env_remove: Vec<OsString>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Terminal rows.
    pub rows: u16,
    /// Terminal columns.
    pub cols: u16,
    /// Output bytes forwarded before the rest is dropped (and counted).
    pub max_output_bytes: u64,
    /// Answer cursor-position queries (`ESC[6n`) with "row 1, column 1". ConPTY sends one at
    /// start and shows nothing until it is answered. Leave on unless the output feeds a real
    /// terminal emulator that answers by itself.
    pub answer_cursor_queries: bool,
}

impl PtySpec {
    /// A spec for `program` with an 80×24 terminal and an 8 MiB output cap.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env_set: Vec::new(),
            env_remove: Vec::new(),
            cwd: None,
            rows: 24,
            cols: 80,
            max_output_bytes: 8 * 1024 * 1024,
            answer_cursor_queries: true,
        }
    }

    /// A spec from a resolved launch (shim prefix arguments and environment included).
    pub fn from_launch(launch: crate::program::Launch) -> Self {
        let mut spec = Self::new(launch.program);
        spec.args = launch.prefix_args;
        spec.env_set = launch.env;
        spec
    }

    /// Add arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set the working directory.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Set the terminal size.
    pub fn size(mut self, rows: u16, cols: u16) -> Self {
        self.rows = rows.max(1);
        self.cols = cols.max(1);
        self
    }
}

/// Errors starting or driving a pseudo-terminal session.
#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    /// The pseudo-terminal or the program could not be started.
    #[error("could not start {program:?} in a terminal: {message}")]
    Spawn {
        /// Program that failed to start.
        program: PathBuf,
        /// What went wrong.
        message: String,
    },
    /// The arguments would not fit on a Windows command line.
    #[error("arguments for {program:?} are {chars} characters; the limit is {limit}")]
    CommandLineTooLong {
        /// Program that was not started.
        program: PathBuf,
        /// Estimated command-line length.
        chars: usize,
        /// Swarm's limit.
        limit: usize,
    },
    /// Typing, resizing or waiting failed.
    #[error("terminal session error: {0}")]
    Io(String),
}

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyOutcome {
    /// Process id of the direct child, if known.
    pub pid: Option<u32>,
    /// Why it stopped.
    pub end: EndReason,
    /// Exit code; `None` when killed or unknown.
    pub exit_code: Option<i32>,
    /// Output bytes dropped because of the cap.
    pub bytes_dropped: u64,
    /// Wall-clock time from start to end.
    pub elapsed: Duration,
}

impl PtyOutcome {
    /// Exited by itself with code 0.
    pub fn success(&self) -> bool {
        self.end == EndReason::Exited && self.exit_code == Some(0)
    }
}

type SharedMaster = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;
type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Cursor-position query a terminal must answer.
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
/// The answer: row 1, column 1.
const CURSOR_ANSWER: &[u8] = b"\x1b[1;1R";

/// Typing into and resizing a running session. Cheap to clone.
#[derive(Clone)]
pub struct PtyInput {
    writer: SharedWriter,
    master: SharedMaster,
}

impl std::fmt::Debug for PtyInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyInput").finish_non_exhaustive()
    }
}

impl PtyInput {
    /// Send keystrokes (e.g. `b"y\r"`; Enter is `\r` in a terminal).
    pub async fn write(&self, bytes: Vec<u8>) -> Result<(), PtyError> {
        let writer = Arc::clone(&self.writer);
        tokio::task::spawn_blocking(move || {
            let mut w = writer
                .lock()
                .map_err(|_| PtyError::Io("terminal writer lock poisoned".into()))?;
            w.write_all(&bytes)
                .and_then(|()| w.flush())
                .map_err(|e| PtyError::Io(e.to_string()))
        })
        .await
        .map_err(|e| PtyError::Io(e.to_string()))?
    }

    /// Change the terminal size. A no-op once the session has ended.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), PtyError> {
        let guard = self
            .master
            .lock()
            .map_err(|_| PtyError::Io("terminal lock poisoned".into()))?;
        match guard.as_ref() {
            Some(master) => master
                .resize(pty_size(rows, cols))
                .map_err(|e| PtyError::Io(e.to_string())),
            None => Ok(()),
        }
    }
}

/// A running program in a pseudo-terminal.
pub struct PtySession {
    pid: Option<u32>,
    program: PathBuf,
    killer: Box<dyn ChildKiller + Send + Sync>,
    exit: Option<oneshot::Receiver<Option<i32>>>,
    dropped: Arc<AtomicU64>,
    started: Instant,
    finished: bool,
}

impl std::fmt::Debug for PtySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtySession")
            .field("pid", &self.pid)
            .field("program", &self.program)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

/// Start `spec` in a pseudo-terminal. Output arrives on the returned channel as raw chunks; it
/// closes after the program has exited.
pub fn spawn(spec: PtySpec) -> Result<(PtySession, PtyInput, mpsc::Receiver<Vec<u8>>), PtyError> {
    let program = spec.program.clone();
    let chars = command_line_len(&spec);
    if chars > MAX_COMMAND_LINE {
        return Err(PtyError::CommandLineTooLong {
            program,
            chars,
            limit: MAX_COMMAND_LINE,
        });
    }
    let spawn_err = |message: String| PtyError::Spawn {
        program: program.clone(),
        message,
    };

    let pair = native_pty_system()
        .openpty(pty_size(spec.rows, spec.cols))
        .map_err(|e| spawn_err(e.to_string()))?;
    let mut cmd = CommandBuilder::new(&spec.program);
    cmd.args(&spec.args);
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &spec.env_set {
        cmd.env(key, value);
    }
    if let Some(dir) = &spec.cwd {
        cmd.cwd(dir);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| spawn_err(e.to_string()))?;
    // The child holds its own handle to the terminal; ours must go so EOF can arrive.
    drop(pair.slave);

    let pid = child.process_id();
    let killer = child.clone_killer();
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| spawn_err(e.to_string()))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| spawn_err(e.to_string()))?;
    let master: SharedMaster = Arc::new(Mutex::new(Some(pair.master)));

    let writer: SharedWriter = Arc::new(Mutex::new(writer));
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(64);
    let dropped = Arc::new(AtomicU64::new(0));
    let answer = spec.answer_cursor_queries.then(|| Arc::clone(&writer));
    spawn_reader(
        reader,
        out_tx,
        spec.max_output_bytes,
        Arc::clone(&dropped),
        answer,
    )
    .map_err(|e| spawn_err(e.to_string()))?;

    let (exit_tx, exit_rx) = oneshot::channel();
    let waiter_master = Arc::clone(&master);
    std::thread::Builder::new()
        .name("swarm-pty-wait".into())
        .spawn(move || {
            let code = child.wait().ok().and_then(|status| {
                if status.signal().is_some() {
                    None
                } else {
                    Some(i32::from_ne_bytes(status.exit_code().to_ne_bytes()))
                }
            });
            // Closing the terminal ends the reader (ConPTY does not send EOF on its own).
            if let Ok(mut guard) = waiter_master.lock() {
                guard.take();
            }
            let _ = exit_tx.send(code);
        })
        .map_err(|e| spawn_err(e.to_string()))?;

    Ok((
        PtySession {
            pid,
            program: spec.program,
            killer,
            exit: Some(exit_rx),
            dropped,
            started: Instant::now(),
            finished: false,
        },
        PtyInput { writer, master },
        out_rx,
    ))
}

impl PtySession {
    /// Process id of the direct child, if known.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Wait for the program to exit, kill its tree after `timeout` or when `cancel` fires.
    /// Call once; later calls report the first outcome's reason as an error.
    pub async fn wait(
        &mut self,
        timeout: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<PtyOutcome, PtyError> {
        let Some(mut exit) = self.exit.take() else {
            return Err(PtyError::Io("the session was already waited for".into()));
        };
        let deadline = async {
            match timeout {
                Some(t) => tokio::time::sleep(t).await,
                None => std::future::pending().await,
            }
        };
        let (end, code) = tokio::select! {
            code = &mut exit => (EndReason::Exited, code.ok().flatten()),
            () = deadline => (EndReason::TimedOut, self.kill_and_reap(&mut exit).await),
            () = cancel.cancelled() => (EndReason::Cancelled, self.kill_and_reap(&mut exit).await),
        };
        self.finished = true;
        let exit_code = if end == EndReason::Exited { code } else { None };
        Ok(PtyOutcome {
            pid: self.pid,
            end,
            exit_code,
            bytes_dropped: self.dropped.load(Ordering::Relaxed),
            elapsed: self.started.elapsed(),
        })
    }

    async fn kill_and_reap(&mut self, exit: &mut oneshot::Receiver<Option<i32>>) -> Option<i32> {
        if let Some(pid) = self.pid {
            kill_tree(pid).await;
        }
        let _ = self.killer.kill();
        // The waiter thread reports once the child is gone; don't hang if it never does.
        tokio::time::timeout(Duration::from_secs(10), exit)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if !self.finished {
            // Best effort without a runtime: the direct child only. Call `wait` with a cancel
            // token to kill the whole tree.
            let _ = self.killer.kill();
        }
    }
}

fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    out: mpsc::Sender<Vec<u8>>,
    max_bytes: u64,
    dropped: Arc<AtomicU64>,
    answer_to: Option<SharedWriter>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("swarm-pty-read".into())
        .spawn(move || {
            let mut buf = vec![0u8; 8192];
            let mut sent: u64 = 0;
            let mut open = true;
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let chunk = buf.get(..n).unwrap_or_default();
                if let Some(writer) = &answer_to {
                    let queries = chunk
                        .windows(CURSOR_QUERY.len())
                        .filter(|w| *w == CURSOR_QUERY)
                        .count();
                    if queries > 0
                        && let Ok(mut w) = writer.lock()
                    {
                        for _ in 0..queries {
                            let _ = w.write_all(CURSOR_ANSWER);
                        }
                        let _ = w.flush();
                    }
                }
                let len = n as u64;
                if !open || sent.saturating_add(len) > max_bytes {
                    dropped.fetch_add(len, Ordering::Relaxed);
                    continue;
                }
                sent = sent.saturating_add(len);
                // Keep draining even when nobody listens, so the child never blocks.
                if out.blocking_send(chunk.to_vec()).is_err() {
                    open = false;
                }
            }
        })
        .map(|_| ())
}

/// Kill `pid` and everything it started, through the process runner.
async fn kill_tree(pid: u32) {
    let spec = if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        ProcessSpec::new(
            PathBuf::from(system).join("System32").join("taskkill.exe"),
            Duration::from_secs(15),
        )
        .args(["/T", "/F", "/PID"])
        .arg(pid.to_string())
    } else {
        // The child leads its own session/process group in a pseudo-terminal.
        ProcessSpec::new("kill", Duration::from_secs(15))
            .args(["-KILL", "--"])
            .arg(format!("-{pid}"))
    };
    let _ = process::run_collect(spec, CancellationToken::new()).await;
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Rough Windows command-line length (program, arguments, quotes and spaces).
fn command_line_len(spec: &PtySpec) -> usize {
    let len = |s: &std::ffi::OsStr| s.to_string_lossy().encode_utf16().count() + 3;
    spec.args
        .iter()
        .map(|a| len(a))
        .sum::<usize>()
        .saturating_add(len(spec.program.as_os_str()))
}
