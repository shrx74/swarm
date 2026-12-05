//! The one way Swarm starts external programs.
//!
//! Every agent CLI, `git` call and project check goes through [`run`]. It guarantees:
//!
//! - **stdin is closed** unless the caller supplies bytes ([`StdinSource::Bytes`]), which are written
//!   and then the pipe is closed, so a child never waits for keyboard input;
//! - **a deadline**: after [`ProcessSpec::timeout`] the whole process tree is killed;
//! - **cancellation**: cancelling the token kills the whole process tree;
//! - **capped output**: lines are cut at [`OutputLimit::max_line_bytes`] and, after
//!   [`OutputLimit::max_total_bytes`], further lines are counted but dropped. Pipes keep being
//!   drained so a chatty child never blocks on a full pipe;
//! - **no orphans**: on Windows the child starts suspended inside a job object that is killed as a
//!   whole and is also killed by Windows when Swarm exits or crashes (kill-on-job-close); on Unix
//!   the child leads a new process group that is killed as a whole. Dropping a running child also
//!   kills it.
//!
//! A run ends when the **whole tree** has exited, not just the direct child: a grandchild left
//! running keeps the run alive until the deadline kills it. Callers must therefore turn off
//! background daemons in the CLIs they start (e.g. Codex `--no-daemon`).
//!
//! Output arrives line by line on a channel as it is produced. Output is untrusted: it is decoded
//! lossily as UTF-8 and never interpreted here.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long to keep reading pipes after the process tree has ended, in case something we could
/// not kill still holds them open.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Upper bound used when a caller asks for an effectively unlimited timeout.
const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// Longest command line Swarm will start: Windows allows 32,767 UTF-16 units including quoting,
/// so keep a safety margin. Enforced on every platform so behaviour is the same everywhere.
pub const MAX_COMMAND_LINE: usize = 30_000;

/// Windows `CREATE_NO_WINDOW`: do not flash a console window for each child of the GUI app.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What the child reads on stdin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StdinSource {
    /// stdin is closed (the child sees end-of-file at once).
    #[default]
    Closed,
    /// These bytes are written to stdin, then stdin is closed. Used to send prompts.
    Bytes(Vec<u8>),
}

/// Output caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimit {
    /// Bytes of output (both streams together) passed on before further lines are dropped.
    pub max_total_bytes: u64,
    /// Longest line passed on; longer lines are cut and marked truncated.
    pub max_line_bytes: usize,
}

impl Default for OutputLimit {
    fn default() -> Self {
        Self {
            max_total_bytes: 16 * 1024 * 1024,
            max_line_bytes: 1024 * 1024,
        }
    }
}

/// Everything needed to run one program.
#[derive(Debug, Clone)]
pub struct ProcessSpec {
    /// Program to run (a path, or a name looked up on `PATH`).
    pub program: PathBuf,
    /// Arguments, passed as separate values (no shell).
    pub args: Vec<OsString>,
    /// Working directory; `None` keeps Swarm's own.
    pub cwd: Option<PathBuf>,
    /// Environment variables to set (e.g. a provider's profile folder variable).
    pub env_set: Vec<(OsString, OsString)>,
    /// Environment variables to remove.
    pub env_remove: Vec<OsString>,
    /// What the child reads on stdin.
    pub stdin: StdinSource,
    /// Wall-clock deadline for the whole process tree.
    pub timeout: Duration,
    /// Output caps.
    pub output_limit: OutputLimit,
    /// Split stdout at NUL bytes and preserve embedded line endings.
    pub nul_delimited_stdout: bool,
}

impl ProcessSpec {
    /// A spec with closed stdin, no extra environment, default caps and the given timeout.
    pub fn new(program: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env_set: Vec::new(),
            env_remove: Vec::new(),
            stdin: StdinSource::Closed,
            timeout,
            output_limit: OutputLimit::default(),
            nul_delimited_stdout: false,
        }
    }

    /// A spec for a resolved [`Launch`](crate::program::Launch): its interpreter and script
    /// arguments come first and its environment is applied. Add the caller's arguments after.
    pub fn from_launch(launch: crate::program::Launch, timeout: Duration) -> Self {
        let mut spec = Self::new(launch.program, timeout);
        spec.args = launch.prefix_args;
        spec.env_set = launch.env;
        spec
    }

    /// Add one argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Add several arguments.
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

    /// Set an environment variable for the child.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env_set.push((key.into(), value.into()));
        self
    }

    /// Remove an environment variable for the child.
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    /// Send these bytes on stdin, then close it.
    pub fn stdin_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = StdinSource::Bytes(bytes.into());
        self
    }

    /// Replace the output caps.
    pub fn output_limit(mut self, limit: OutputLimit) -> Self {
        self.output_limit = limit;
        self
    }
}

/// Which pipe a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// One line of output, without its line ending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    /// Which pipe it came from.
    pub stream: Stream,
    /// The text, decoded lossily as UTF-8.
    pub text: String,
    /// Whether the line was longer than [`OutputLimit::max_line_bytes`] and was cut.
    pub truncated: bool,
}

/// Why the process stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// It exited by itself.
    Exited,
    /// It ran past its timeout and was killed.
    TimedOut,
    /// The caller cancelled it and it was killed.
    Cancelled,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutcome {
    /// Process id of the direct child, if the OS reported one.
    pub pid: Option<u32>,
    /// Why it stopped.
    pub end: EndReason,
    /// Exit code; `None` when killed by a signal or when the code is unknown.
    pub exit_code: Option<i32>,
    /// Whether the total output cap was reached.
    pub output_capped: bool,
    /// Lines dropped because of the total output cap.
    pub lines_dropped: u64,
    /// Wall-clock time from spawn to end.
    pub elapsed: Duration,
}

impl ProcessOutcome {
    /// Exited by itself with code 0.
    pub fn success(&self) -> bool {
        self.end == EndReason::Exited && self.exit_code == Some(0)
    }
}

/// Errors starting or supervising a process.
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    /// The program could not be started (not found, no permission, bad working directory, ...).
    #[error("could not start {program:?}: {source}")]
    Spawn {
        /// Program that failed to start.
        program: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// The arguments would not fit on a Windows command line. Send large text (prompts) on
    /// stdin or in a file instead.
    #[error("arguments for {program:?} are {chars} characters; the limit is {limit}")]
    CommandLineTooLong {
        /// Program that was not started.
        program: PathBuf,
        /// Estimated command-line length.
        chars: usize,
        /// Swarm's limit (below the Windows maximum of 32,767).
        limit: usize,
    },
    /// Waiting for or killing the process failed.
    #[error("error supervising {program:?}: {source}")]
    Supervise {
        /// Program being supervised.
        program: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
}

/// Windows `CREATE_NEW_CONSOLE`: give the child its own visible console window.
#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Windows `DETACHED_PROCESS`: child runs without inheriting the parent's console.
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Windows `CREATE_NEW_PROCESS_GROUP`: child is not killed when the parent console closes.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A child started with [`spawn_console`]. Wait on a tokio worker — never the engine or UI thread.
#[derive(Debug)]
pub struct ConsoleChild {
    child: std::process::Child,
    program: PathBuf,
}

impl ConsoleChild {
    /// OS process id of the direct child, when the OS reported one.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Block until the child exits. Prefer [`Self::wait_async`] from async code.
    pub fn wait(mut self) -> Result<std::process::ExitStatus, ProcessError> {
        self.child.wait().map_err(|source| ProcessError::Supervise {
            program: self.program,
            source,
        })
    }

    /// Wait for the child on a blocking tokio worker so the caller stays free.
    pub async fn wait_async(self) -> Result<std::process::ExitStatus, ProcessError> {
        let program = self.program.clone();
        tokio::task::spawn_blocking(move || self.wait())
            .await
            .map_err(|source| ProcessError::Supervise {
                program,
                source: std::io::Error::other(source.to_string()),
            })?
    }
}

/// Start `program` in a **new visible console window** (Windows `CREATE_NEW_CONSOLE`).
///
/// This is the one place Swarm builds a `std::process::Command` directly: interactive login
/// needs a real console the person can type into, which the headless [`run`] path deliberately
/// never creates. On non-Windows the child is started without a terminal emulator guess — callers
/// that need a TTY on Unix should tell the user to run the CLI themselves.
///
/// Stdin/stdout/stderr stay connected to the new console (not piped). The returned handle is only
/// for waiting on exit; kill-on-drop and job objects are intentionally not applied so the login
/// window outlives Swarm if the person keeps it open.
pub fn spawn_console(
    program: impl Into<PathBuf>,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
) -> Result<ConsoleChild, ProcessError> {
    let program = program.into();
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    let child = cmd.spawn().map_err(|source| ProcessError::Spawn {
        program: program.clone(),
        source,
    })?;
    Ok(ConsoleChild { child, program })
}

/// Start `program` detached so it keeps running after Swarm exits (no job object, no wait).
///
/// Used to launch `msiexec` for in-place upgrades. Stdin/stdout/stderr are discarded. Dropping
/// the child handle does not kill the process (`std::process::Child` does not kill-on-drop).
pub fn spawn_detached(
    program: impl Into<PathBuf>,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
) -> Result<(), ProcessError> {
    let program = program.into();
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let _child = cmd.spawn().map_err(|source| ProcessError::Spawn {
        program: program.clone(),
        source,
    })?;
    Ok(())
}

/// Run `spec`, sending each output line to `lines` as it arrives, until the process tree ends,
/// times out or `cancel` fires. A closed `lines` receiver is fine: output is then discarded.
pub async fn run(
    spec: ProcessSpec,
    lines: mpsc::Sender<OutputLine>,
    cancel: CancellationToken,
) -> Result<ProcessOutcome, ProcessError> {
    let program = spec.program.clone();
    let chars = command_line_len(&spec);
    if chars > MAX_COMMAND_LINE {
        return Err(ProcessError::CommandLineTooLong {
            program,
            chars,
            limit: MAX_COMMAND_LINE,
        });
    }
    let mut child = spawn(&spec).map_err(|source| ProcessError::Spawn {
        program: program.clone(),
        source,
    })?;
    let started = Instant::now();
    let pid = child.id();

    let stdin_task = match (child.stdin().take(), spec.stdin) {
        (Some(mut pipe), StdinSource::Bytes(bytes)) => Some(tokio::spawn(async move {
            // A child that exits without reading gives a broken pipe; that is not our error.
            let _ = pipe.write_all(&bytes).await;
            let _ = pipe.shutdown().await;
        })),
        _ => None,
    };

    let budget = Arc::new(Budget::new(spec.output_limit.max_total_bytes));
    let max_line = spec.output_limit.max_line_bytes;
    let mut readers = Vec::with_capacity(2);
    if let Some(out) = child.stdout().take() {
        readers.push(tokio::spawn(pump(
            out,
            Stream::Stdout,
            if spec.nul_delimited_stdout {
                b'\0'
            } else {
                b'\n'
            },
            max_line,
            Arc::clone(&budget),
            lines.clone(),
        )));
    }
    if let Some(err) = child.stderr().take() {
        readers.push(tokio::spawn(pump(
            err,
            Stream::Stderr,
            b'\n',
            max_line,
            Arc::clone(&budget),
            lines.clone(),
        )));
    }
    drop(lines);

    let timeout = spec.timeout.min(MAX_TIMEOUT);
    let deadline = started + timeout;

    let waited = {
        let wait = child.wait();
        tokio::select! {
            status = wait => Ok(status),
            () = tokio::time::sleep_until(deadline) => Err(EndReason::TimedOut),
            () = cancel.cancelled() => Err(EndReason::Cancelled),
        }
    };

    let supervise = |source| ProcessError::Supervise {
        program: program.clone(),
        source,
    };
    let (end, status) = match waited {
        Ok(status) => {
            let status = status.map_err(supervise)?;
            // Windows: the job-object wait already covered the whole tree. Unix: only the
            // leader was waited for, so wait for the rest of its process group too.
            #[cfg(unix)]
            let end = unix_tree::wait_for_group(pid, deadline, &cancel).await;
            #[cfg(not(unix))]
            let end = EndReason::Exited;
            (end, status)
        }
        Err(reason) => {
            // Kill the whole tree; an "already exited" race is fine.
            let _ = child.start_kill();
            (reason, child.wait().await.map_err(supervise)?)
        }
    };
    let elapsed = started.elapsed();

    if let Some(task) = stdin_task {
        task.abort();
    }
    for reader in readers {
        let abort = reader.abort_handle();
        if tokio::time::timeout(PIPE_DRAIN_GRACE, reader)
            .await
            .is_err()
        {
            abort.abort();
        }
    }

    Ok(ProcessOutcome {
        pid,
        end,
        exit_code: status.code(),
        output_capped: budget.capped(),
        lines_dropped: budget.dropped(),
        elapsed,
    })
}

/// Run `spec` and collect all output lines (subject to the caps). For short commands such as
/// `git` and login checks.
pub async fn run_collect(
    spec: ProcessSpec,
    cancel: CancellationToken,
) -> Result<(ProcessOutcome, Vec<OutputLine>), ProcessError> {
    let (tx, mut rx) = mpsc::channel(256);
    let collector = tokio::spawn(async move {
        let mut all = Vec::new();
        while let Some(line) = rx.recv().await {
            all.push(line);
        }
        all
    });
    let outcome = run(spec, tx, cancel).await?;
    let lines = collector.await.unwrap_or_default();
    Ok((outcome, lines))
}

/// A running child process with piped stdin, stdout and stderr, supervised in a Windows job
/// object (or Unix process group) so dropping or killing it terminates the whole process tree.
pub struct PipedChild {
    program: PathBuf,
    child: Box<dyn ChildWrapper>,
}

impl std::fmt::Debug for PipedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipedChild")
            .field("program", &self.program)
            .field("pid", &self.child.id())
            .finish_non_exhaustive()
    }
}

impl PipedChild {
    /// OS process id of the direct child, if still available.
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Take ownership of the child's stdin pipe.
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin().take()
    }

    /// Take ownership of the child's stdout pipe.
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout().take()
    }

    /// Take ownership of the child's stderr pipe.
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr().take()
    }

    /// Kill the whole process tree and wait briefly for it to exit.
    pub async fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.child.start_kill();
        match tokio::time::timeout(PIPE_DRAIN_GRACE, self.child.wait()).await {
            Ok(Ok(_)) | Err(_) => Ok(()),
            Ok(Err(source)) => Err(ProcessError::Supervise {
                program: self.program.clone(),
                source,
            }),
        }
    }
}

/// Start `spec` as a long-running child with piped stdin, stdout and stderr.
///
/// The child runs inside a Windows job object (or Unix process group) with kill-on-drop, so
/// dropping the returned [`PipedChild`] terminates the whole process tree. `spec.stdin`,
/// `spec.timeout` and `spec.output_limit` are ignored; the caller owns the pipes and deadlines.
pub fn spawn_piped(spec: &ProcessSpec) -> Result<PipedChild, ProcessError> {
    let program = spec.program.clone();
    let chars = command_line_len(spec);
    if chars > MAX_COMMAND_LINE {
        return Err(ProcessError::CommandLineTooLong {
            program,
            chars,
            limit: MAX_COMMAND_LINE,
        });
    }
    let child =
        spawn_inner(spec, std::process::Stdio::piped()).map_err(|source| ProcessError::Spawn {
            program: program.clone(),
            source,
        })?;
    Ok(PipedChild { program, child })
}

/// Read one `\n`-delimited line (stripping a trailing `\r`), keeping at most `max_bytes` in
/// memory. Returns `Ok(None)` at EOF, otherwise `Ok(Some((line, truncated)))`.
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<(String, bool)>> {
    let mut buf = Vec::new();
    let Some(truncated) = read_record_capped(reader, &mut buf, max_bytes, b'\n').await? else {
        return Ok(None);
    };
    Ok(Some((decode_line(&buf), truncated)))
}

/// Check whether a PID still exists. An inconclusive probe must be treated as live
/// by callers deciding whether it is safe to recover another process's files.
#[cfg(windows)]
pub async fn pid_is_live(pid: u32) -> Option<bool> {
    let script = format!(
        "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ 'live' }} else {{ 'missing' }}"
    );
    let spec = ProcessSpec::new("powershell.exe", Duration::from_secs(10))
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(script);
    let (result, lines) = run_collect(spec, CancellationToken::new()).await.ok()?;
    if !result.success() {
        return None;
    }
    match lines
        .iter()
        .find(|line| line.stream == Stream::Stdout)?
        .text
        .trim()
    {
        "live" => Some(true),
        "missing" => Some(false),
        _ => None,
    }
}

/// Check whether a PID still exists, including processes owned by another user.
#[cfg(unix)]
pub async fn pid_is_live(pid: u32) -> Option<bool> {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    match kill(Pid::from_raw(pid), None) {
        Ok(()) | Err(Errno::EPERM) => Some(true),
        Err(Errno::ESRCH) => Some(false),
        Err(_) => None,
    }
}

/// Upper estimate of the command-line length in UTF-16 units: each argument may need two quotes,
/// a separating space, and a backslash before every embedded quote.
fn command_line_len(spec: &ProcessSpec) -> usize {
    std::iter::once(spec.program.as_os_str())
        .chain(spec.args.iter().map(OsString::as_os_str))
        .map(|a| {
            let s = a.to_string_lossy();
            let quotes = s.matches('"').count();
            s.encode_utf16()
                .count()
                .saturating_add(quotes)
                .saturating_add(3)
        })
        .fold(0usize, usize::saturating_add)
}

fn spawn(spec: &ProcessSpec) -> std::io::Result<Box<dyn ChildWrapper>> {
    let stdin = match spec.stdin {
        StdinSource::Closed => std::process::Stdio::null(),
        StdinSource::Bytes(_) => std::process::Stdio::piped(),
    };
    spawn_inner(spec, stdin)
}

fn spawn_inner(
    spec: &ProcessSpec,
    stdin: std::process::Stdio,
) -> std::io::Result<Box<dyn ChildWrapper>> {
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(stdin)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = &spec.cwd {
        cmd.current_dir(dir);
    }
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &spec.env_set {
        cmd.env(key, value);
    }

    let mut wrapped = CommandWrap::from(cmd);
    #[cfg(windows)]
    {
        use process_wrap::tokio::{CreationFlags, JobObject};
        wrapped.wrap(CreationFlags(CREATE_NO_WINDOW));
        wrapped.wrap(JobObject);
    }
    #[cfg(unix)]
    {
        use process_wrap::tokio::ProcessGroup;
        wrapped.wrap(ProcessGroup::leader());
    }
    wrapped.wrap(KillOnDrop);
    wrapped.spawn()
}

/// Unix: the process group outlives its leader when the leader leaves children behind.
#[cfg(unix)]
mod unix_tree {
    use std::time::Duration;

    use nix::errno::Errno;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::EndReason;

    const POLL: Duration = Duration::from_millis(25);

    /// Wait until no process is left in the group led by `leader` (the leader has exited).
    /// At the deadline or on cancel, kill the group and say why.
    pub(super) async fn wait_for_group(
        leader: Option<u32>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> EndReason {
        let Some(group) = leader
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
            .map(Pid::from_raw)
        else {
            return EndReason::Exited;
        };
        let emptied = async {
            while alive(group) {
                tokio::time::sleep(POLL).await;
            }
        };
        let reason = tokio::select! {
            () = emptied => return EndReason::Exited,
            () = tokio::time::sleep_until(deadline) => EndReason::TimedOut,
            () = cancel.cancelled() => EndReason::Cancelled,
        };
        let _ = killpg(group, Signal::SIGKILL);
        reason
    }

    /// Whether any process is still in `group`. `EPERM` means one exists but is not ours.
    fn alive(group: Pid) -> bool {
        !matches!(killpg(group, None), Err(Errno::ESRCH))
    }
}

/// Shared byte budget for both output streams.
struct Budget {
    remaining: AtomicU64,
    dropped: AtomicU64,
}

impl Budget {
    fn new(max: u64) -> Self {
        Self {
            remaining: AtomicU64::new(max),
            dropped: AtomicU64::new(0),
        }
    }

    /// Take `n` bytes from the budget; false (and the line is counted as dropped) if not enough.
    fn take(&self, n: u64) -> bool {
        let taken = self
            .remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(n)
            })
            .is_ok();
        if !taken {
            // Once one line does not fit, close the budget so later small lines don't sneak in.
            self.remaining.store(0, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::AcqRel);
        }
        taken
    }

    fn capped(&self) -> bool {
        self.dropped.load(Ordering::Acquire) > 0
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Acquire)
    }
}

async fn pump<R: AsyncRead + Unpin>(
    pipe: R,
    stream: Stream,
    delimiter: u8,
    max_line: usize,
    budget: Arc<Budget>,
    lines: mpsc::Sender<OutputLine>,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    let mut receiver_open = true;
    loop {
        buf.clear();
        let truncated = match read_record_capped(&mut reader, &mut buf, max_line, delimiter).await {
            Ok(Some(truncated)) => truncated,
            Ok(None) | Err(_) => break,
        };
        let len = buf.len().saturating_add(usize::from(delimiter == b'\0'));
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        if !budget.take(len) || !receiver_open {
            continue; // keep draining so the child never blocks on a full pipe
        }
        let line = OutputLine {
            stream,
            text: if delimiter == b'\n' {
                decode_line(&buf)
            } else {
                String::from_utf8_lossy(&buf).into_owned()
            },
            truncated,
        };
        if lines.send(line).await.is_err() {
            receiver_open = false;
        }
    }
}

/// Read one delimited record into `buf`, keeping at most `max` bytes. Returns `None` at end of
/// input, otherwise whether the record was cut. The rest of an over-long record is skipped without
/// being stored, so memory stays bounded.
async fn read_record_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
    delimiter: u8,
) -> std::io::Result<Option<bool>> {
    let mut truncated = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if saw_any { Some(truncated) } else { None });
        }
        saw_any = true;
        let end = available.iter().position(|&b| b == delimiter);
        let chunk_len = end.unwrap_or(available.len());
        let chunk = available.get(..chunk_len).unwrap_or_default();
        let room = max.saturating_sub(buf.len());
        if chunk.len() > room {
            truncated = true;
        }
        buf.extend_from_slice(chunk.get(..room.min(chunk.len())).unwrap_or_default());
        match end {
            Some(i) => {
                reader.consume(i.saturating_add(1));
                return Ok(Some(truncated));
            }
            None => reader.consume(chunk_len),
        }
    }
}

fn decode_line(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines_of(input: &[u8], max: usize) -> Vec<(String, bool)> {
        let mut reader = BufReader::with_capacity(4, input);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while let Some(t) = read_record_capped(&mut reader, &mut buf, max, b'\n')
            .await
            .unwrap()
        {
            out.push((decode_line(&buf), t));
            buf.clear();
        }
        out
    }

    #[tokio::test]
    async fn splits_lines_and_strips_crlf() {
        let got = lines_of(b"one\r\ntwo\nthree", 100).await;
        assert_eq!(
            got,
            vec![
                ("one".into(), false),
                ("two".into(), false),
                ("three".into(), false)
            ]
        );
    }

    #[tokio::test]
    async fn cuts_long_lines_across_buffer_refills() {
        let got = lines_of(b"abcdefghij\nxy\n", 5).await;
        assert_eq!(got, vec![("abcde".into(), true), ("xy".into(), false)]);
    }

    #[tokio::test]
    async fn empty_lines_and_eof() {
        assert_eq!(
            lines_of(b"\n\n", 10).await,
            vec![("".into(), false), ("".into(), false)]
        );
        assert!(lines_of(b"", 10).await.is_empty());
    }

    #[test]
    fn invalid_utf8_is_replaced_not_rejected() {
        assert_eq!(decode_line(b"a\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn command_line_length_counts_quotes_and_utf16() {
        let spec = ProcessSpec::new("p", Duration::from_secs(1)).args(["ab", "a\"b", "ü"]);
        // "p" 1+3, "ab" 2+3, a"b 3+1+3, ü 1+3
        assert_eq!(command_line_len(&spec), 4 + 5 + 7 + 4);
    }

    #[tokio::test]
    async fn refuses_command_lines_that_are_too_long() {
        let spec = ProcessSpec::new("p", Duration::from_secs(1)).arg("x".repeat(MAX_COMMAND_LINE));
        let (tx, _rx) = mpsc::channel(1);
        let err = run(spec, tx, CancellationToken::new()).await.unwrap_err();
        assert!(
            matches!(err, ProcessError::CommandLineTooLong { .. }),
            "{err}"
        );
    }

    #[test]
    fn budget_closes_after_first_overflow() {
        let b = Budget::new(10);
        assert!(b.take(6));
        assert!(!b.take(6));
        assert!(!b.take(1)); // would fit in the 4 left, but the budget is closed
        assert!(b.capped());
        assert_eq!(b.dropped(), 2);
    }

    #[tokio::test]
    async fn spawn_console_waits_for_a_short_lived_child() {
        #[cfg(windows)]
        let (program, args): (PathBuf, Vec<&str>) =
            (PathBuf::from("cmd.exe"), vec!["/C", "exit", "0"]);
        #[cfg(not(windows))]
        let (program, args): (PathBuf, Vec<&str>) = (PathBuf::from("true"), vec![]);
        let child = spawn_console(&program, args).expect("spawn_console");
        let status = child.wait_async().await.expect("wait_async");
        assert!(status.success(), "{status}");
    }
}
