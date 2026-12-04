//! Project check profiles and the exit-code gate.
//!
//! A version 1 profile declares checks in execution order:
//!
//! ```toml
//! version = 1
//! name = "example"
//! resources = []
//!
//! [[checks]]
//! program = "stylua"
//! args = ["--check", "src"]
//! timeout_seconds = 60
//!
//! [[lune_tests]]
//! dir = "tests"
//! pattern = "*.spec.luau"
//! program = "lune"
//! timeout_seconds = 60
//! ```
//!
//! Each check may also declare optional `prepare` steps that run first in order in the same
//! worktree; a failing prepare step fails the check and skips its main command. Use `checks = []`
//! to opt out. Check arguments are passed individually. Bare program names use the process
//! runner's executable search and relative program paths are relative to the worktree. The default
//! timeout is 120 seconds per check.

use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use swarm_platform::process::{
    self, EndReason, OutputLimit, OutputLine, ProcessError, ProcessOutcome, ProcessSpec, Stream,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PROFILE_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const DEFAULT_LUNE_PROGRAM: &str = "lune";
const DEFAULT_LUNE_PATTERN: &str = "*.spec.luau";
const OUTPUT_LIMIT: OutputLimit = OutputLimit {
    max_total_bytes: 64 * 1024,
    max_line_bytes: 4 * 1024,
};
// The byte budget excludes line endings. Bound the number of retained lines as well.
const MAX_OUTPUT_LINES: usize = 4096;

fn default_lune_program() -> String {
    DEFAULT_LUNE_PROGRAM.to_owned()
}

fn default_lune_pattern() -> String {
    DEFAULT_LUNE_PATTERN.to_owned()
}

/// A project profile loaded from versioned TOML.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectProfile {
    version: u32,
    name: String,
    #[serde(default)]
    checks: Vec<CheckCommand>,
    #[serde(default)]
    lune_tests: Vec<LuneTestSuite>,
    #[serde(default)]
    resources: Vec<String>,
}

/// One setup command run before a check's main command.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareStep {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub timeout_seconds: Option<NonZeroU64>,
}

/// One executable and its arguments as declared in a profile.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub timeout_seconds: Option<NonZeroU64>,
    #[serde(default)]
    pub prepare: Vec<PrepareStep>,
}

/// A folder of Lune pure-logic test files discovered and run at check time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuneTestSuite {
    pub dir: String,
    #[serde(default = "default_lune_pattern")]
    pub pattern: String,
    #[serde(default = "default_lune_program")]
    pub program: String,
    pub timeout_seconds: Option<NonZeroU64>,
}

/// Why a profile could not be loaded or its gate could not be started.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    #[error("could not read project profile {path:?}: {source}")]
    ReadProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid project profile {path:?}: {source}")]
    ParseProfile {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error(
        "project profile {path:?} has unsupported version {version} (expected {PROFILE_VERSION})"
    )]
    ProfileVersion { path: PathBuf, version: u32 },
    #[error("check {check} in project profile {path:?} needs a program")]
    EmptyProgram { path: PathBuf, check: usize },
    #[error("prepare step {step} of check {check} in project profile {path:?} needs a program")]
    EmptyPrepareProgram {
        path: PathBuf,
        check: usize,
        step: usize,
    },
    #[error("lune_tests {suite} in project profile {path:?} needs a dir")]
    EmptyLuneDir { path: PathBuf, suite: usize },
    #[error("lune_tests {suite} in project profile {path:?} has invalid dir {dir:?}")]
    InvalidLuneDir {
        path: PathBuf,
        suite: usize,
        dir: String,
    },
    #[error("lune_tests {suite} in project profile {path:?} needs a program")]
    EmptyLuneProgram { path: PathBuf, suite: usize },
    #[error(
        "lune_tests {suite} in project profile {path:?} has invalid pattern {pattern:?}: {source}"
    )]
    InvalidLunePattern {
        path: PathBuf,
        suite: usize,
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("could not resolve worktree {path:?}: {source}")]
    Worktree {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not read Lune tests directory {path:?}: {source}")]
    ReadLuneDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl ProjectProfile {
    /// Read and validate a profile before any check can run.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CheckError> {
        let path = dunce::simplified(path.as_ref());
        let contents = std::fs::read_to_string(path).map_err(|source| CheckError::ReadProfile {
            path: path.to_path_buf(),
            source,
        })?;
        let profile: Self =
            toml::from_str(&contents).map_err(|source| CheckError::ParseProfile {
                path: path.to_path_buf(),
                source,
            })?;
        if profile.version != PROFILE_VERSION {
            return Err(CheckError::ProfileVersion {
                path: path.to_path_buf(),
                version: profile.version,
            });
        }
        for (check_idx, check) in profile.checks.iter().enumerate() {
            if check.program.trim().is_empty() {
                return Err(CheckError::EmptyProgram {
                    path: path.to_path_buf(),
                    check: check_idx + 1,
                });
            }
            if let Some(step_idx) = check
                .prepare
                .iter()
                .position(|step| step.program.trim().is_empty())
            {
                return Err(CheckError::EmptyPrepareProgram {
                    path: path.to_path_buf(),
                    check: check_idx + 1,
                    step: step_idx + 1,
                });
            }
        }
        for (suite_idx, suite) in profile.lune_tests.iter().enumerate() {
            if suite.dir.trim().is_empty() {
                return Err(CheckError::EmptyLuneDir {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                });
            }
            let dir_path = Path::new(&suite.dir);
            if dir_path.is_absolute()
                || dir_path
                    .components()
                    .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(CheckError::InvalidLuneDir {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                    dir: suite.dir.clone(),
                });
            }
            if suite.program.trim().is_empty() {
                return Err(CheckError::EmptyLuneProgram {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                });
            }
            globset::Glob::new(&suite.pattern).map_err(|source| {
                CheckError::InvalidLunePattern {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                    pattern: suite.pattern.clone(),
                    source,
                }
            })?;
        }
        Ok(profile)
    }

    /// A profile with no checks and no resources, for a project that has none yet.
    pub fn without_checks(name: impl Into<String>) -> Self {
        Self {
            version: PROFILE_VERSION,
            name: name.into(),
            checks: Vec::new(),
            lune_tests: Vec::new(),
            resources: Vec::new(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn checks(&self) -> &[CheckCommand] {
        &self.checks
    }

    pub fn lune_tests(&self) -> &[LuneTestSuite] {
        &self.lune_tests
    }

    pub fn resources(&self) -> &[String] {
        &self.resources
    }
}

/// Whether project checks cleared the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateStatus {
    Passed,
    Failed,
    Cancelled,
}

/// A record of each attempted check, in profile order.
#[derive(Debug)]
pub struct CheckReport {
    pub status: GateStatus,
    pub checks: Vec<CheckResult>,
}

/// Which `prepare` step failed before a check's main command could run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPrepare {
    /// 1-based index of the failing prepare step.
    pub step: usize,
    pub program: String,
    pub args: Vec<String>,
}

/// Command outcome and bounded diagnostics from both output streams.
#[derive(Debug)]
pub struct CheckResult {
    /// Human-readable label for this check (e.g. `selene src` or `lune tests/foo.spec.luau`).
    pub name: String,
    pub command: CheckCommand,
    pub outcome: Result<ProcessOutcome, ProcessError>,
    pub output: Vec<OutputLine>,
    /// Output was cut by the process runner or by the retained-line limit.
    pub output_capped: bool,
    /// Set when a `prepare` step failed before the main command ran.
    pub failed_prepare: Option<FailedPrepare>,
}

/// Run checks sequentially in the worktree, stopping on failure or cancellation.
///
/// Passing requires a normal exit with code zero for every check. An empty profile passes
/// without starting a process.
pub async fn run_checks(
    profile: &ProjectProfile,
    worktree: &Path,
    cancel: CancellationToken,
) -> Result<CheckReport, CheckError> {
    let mut report = CheckReport {
        status: GateStatus::Passed,
        checks: Vec::new(),
    };
    if cancel.is_cancelled() {
        report.status = GateStatus::Cancelled;
        return Ok(report);
    }
    if profile.checks.is_empty() && profile.lune_tests.is_empty() {
        return Ok(report);
    }
    let worktree = dunce::canonicalize(worktree).map_err(|source| CheckError::Worktree {
        path: worktree.to_path_buf(),
        source,
    })?;
    for command in &profile.checks {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            break;
        }
        let result = run_check(command, &worktree, cancel.clone()).await;
        report.status = status_of(&result.outcome);
        report.checks.push(result);
        if report.status != GateStatus::Passed {
            break;
        }
    }
    if report.status == GateStatus::Passed {
        for suite in &profile.lune_tests {
            if cancel.is_cancelled() {
                report.status = GateStatus::Cancelled;
                break;
            }
            let files = discover_lune_files(&worktree, suite)?;
            if files.is_empty() {
                report.checks.push(empty_lune_result(suite));
                continue;
            }
            let timeout = Duration::from_secs(
                suite
                    .timeout_seconds
                    .map_or(DEFAULT_TIMEOUT_SECONDS, NonZeroU64::get),
            );
            for file in files {
                if cancel.is_cancelled() {
                    report.status = GateStatus::Cancelled;
                    break;
                }
                let args = vec!["run".to_owned(), file.clone()];
                let run =
                    run_process(&suite.program, &args, timeout, &worktree, cancel.clone()).await;
                let result = CheckResult {
                    name: format!("lune {file}"),
                    command: CheckCommand {
                        program: suite.program.clone(),
                        args,
                        timeout_seconds: suite.timeout_seconds,
                        prepare: Vec::new(),
                    },
                    outcome: run.outcome,
                    output: run.output,
                    output_capped: run.output_capped,
                    failed_prepare: None,
                };
                report.status = status_of(&result.outcome);
                report.checks.push(result);
                if report.status != GateStatus::Passed {
                    break;
                }
            }
            if report.status != GateStatus::Passed {
                break;
            }
        }
    }
    Ok(report)
}

fn status_of(outcome: &Result<ProcessOutcome, ProcessError>) -> GateStatus {
    match outcome {
        Ok(outcome) if outcome.success() => GateStatus::Passed,
        Ok(outcome) if outcome.end == EndReason::Cancelled => GateStatus::Cancelled,
        _ => GateStatus::Failed,
    }
}

fn cancelled_outcome() -> ProcessOutcome {
    ProcessOutcome {
        pid: None,
        end: EndReason::Cancelled,
        exit_code: None,
        output_capped: false,
        lines_dropped: 0,
        elapsed: Duration::ZERO,
    }
}

fn command_label(program: &str, args: &[String]) -> String {
    let mut label = program.to_owned();
    for arg in args {
        label.push(' ');
        label.push_str(arg);
    }
    label
}

fn empty_lune_result(suite: &LuneTestSuite) -> CheckResult {
    CheckResult {
        name: format!("lune {}", suite.dir),
        command: CheckCommand {
            program: suite.program.clone(),
            args: vec!["run".to_owned(), suite.dir.clone()],
            timeout_seconds: suite.timeout_seconds,
            prepare: Vec::new(),
        },
        outcome: Ok(ProcessOutcome {
            pid: None,
            end: EndReason::Exited,
            exit_code: Some(0),
            output_capped: false,
            lines_dropped: 0,
            elapsed: Duration::ZERO,
        }),
        output: vec![OutputLine {
            stream: Stream::Stdout,
            text: format!("no Lune tests found in {}", suite.dir),
            truncated: false,
        }],
        output_capped: false,
        failed_prepare: None,
    }
}

fn discover_lune_files(worktree: &Path, suite: &LuneTestSuite) -> Result<Vec<String>, CheckError> {
    let suite_root = worktree.join(&suite.dir);
    let meta = match std::fs::metadata(&suite_root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(CheckError::ReadLuneDir {
                path: suite_root,
                source,
            });
        }
    };
    if !meta.is_dir() {
        return Ok(Vec::new());
    }
    let matcher = globset::Glob::new(&suite.pattern)
        .map_err(|source| CheckError::InvalidLunePattern {
            path: suite_root.clone(),
            suite: 0,
            pattern: suite.pattern.clone(),
            source,
        })?
        .compile_matcher();

    let mut found = Vec::new();
    let mut stack = vec![suite_root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|source| CheckError::ReadLuneDir {
            path: dir.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| CheckError::ReadLuneDir {
                path: dir.clone(),
                source,
            })?;
            if entry.file_name() == ".git" {
                continue;
            }
            let file_type = entry
                .file_type()
                .map_err(|source| CheckError::ReadLuneDir {
                    path: entry.path(),
                    source,
                })?;
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let rel_to_suite = path.strip_prefix(&suite_root).unwrap_or(path.as_path());
                let rel_to_suite_str = normalized_rel_path(rel_to_suite);
                if matcher.is_match(&rel_to_suite_str) {
                    let rel_to_worktree = path.strip_prefix(worktree).unwrap_or(path.as_path());
                    found.push(normalized_rel_path(rel_to_worktree));
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

fn normalized_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

struct ProcessRun {
    outcome: Result<ProcessOutcome, ProcessError>,
    output: Vec<OutputLine>,
    output_capped: bool,
}

async fn run_process(
    program: &str,
    args: &[String],
    timeout: Duration,
    worktree: &Path,
    cancel: CancellationToken,
) -> ProcessRun {
    let program_path = Path::new(program);
    let resolved = if program_path.is_relative()
        && program_path
            .parent()
            .is_some_and(|dir| !dir.as_os_str().is_empty())
    {
        worktree.join(program_path)
    } else {
        dunce::simplified(program_path).to_path_buf()
    };
    let spec = ProcessSpec::new(resolved, timeout)
        .args(args)
        .cwd(worktree)
        .output_limit(OUTPUT_LIMIT);
    let (tx, mut rx) = mpsc::channel::<OutputLine>(64);
    let collect = async {
        let mut output = Vec::new();
        let mut capped = false;
        while let Some(line) = rx.recv().await {
            if output.len() < MAX_OUTPUT_LINES {
                capped |= line.truncated;
                output.push(line);
            } else {
                capped = true;
            }
        }
        (output, capped)
    };
    let (outcome, (output, capped)) = tokio::join!(process::run(spec, tx, cancel), collect);
    let output_capped = capped || outcome.as_ref().is_ok_and(|outcome| outcome.output_capped);
    ProcessRun {
        outcome,
        output,
        output_capped,
    }
}

async fn run_check(
    command: &CheckCommand,
    worktree: &Path,
    cancel: CancellationToken,
) -> CheckResult {
    let name = command_label(&command.program, &command.args);
    let check_timeout = Duration::from_secs(
        command
            .timeout_seconds
            .map_or(DEFAULT_TIMEOUT_SECONDS, NonZeroU64::get),
    );
    for (idx, step) in command.prepare.iter().enumerate() {
        let step_num = idx + 1;
        if cancel.is_cancelled() {
            return CheckResult {
                name,
                command: command.clone(),
                outcome: Ok(cancelled_outcome()),
                output: Vec::new(),
                output_capped: false,
                failed_prepare: Some(FailedPrepare {
                    step: step_num,
                    program: step.program.clone(),
                    args: step.args.clone(),
                }),
            };
        }
        let step_timeout = step
            .timeout_seconds
            .map_or(check_timeout, |secs| Duration::from_secs(secs.get()));
        let run = run_process(
            &step.program,
            &step.args,
            step_timeout,
            worktree,
            cancel.clone(),
        )
        .await;
        if !run.outcome.as_ref().is_ok_and(ProcessOutcome::success) {
            let step_label = command_label(&step.program, &step.args);
            let mut output = Vec::with_capacity(run.output.len() + 1);
            output.push(OutputLine {
                stream: Stream::Stderr,
                text: format!("prepare step {step_num} failed: {step_label}"),
                truncated: false,
            });
            output.extend(run.output);
            return CheckResult {
                name,
                command: command.clone(),
                outcome: run.outcome,
                output,
                output_capped: run.output_capped,
                failed_prepare: Some(FailedPrepare {
                    step: step_num,
                    program: step.program.clone(),
                    args: step.args.clone(),
                }),
            };
        }
    }
    if cancel.is_cancelled() {
        return CheckResult {
            name,
            command: command.clone(),
            outcome: Ok(cancelled_outcome()),
            output: Vec::new(),
            output_capped: false,
            failed_prepare: None,
        };
    }
    let run = run_process(
        &command.program,
        &command.args,
        check_timeout,
        worktree,
        cancel,
    )
    .await;
    CheckResult {
        name,
        command: command.clone(),
        outcome: run.outcome,
        output: run.output,
        output_capped: run.output_capped,
        failed_prepare: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const PROFILE_HEADER: &str = "version = 1\nname = 'test'\n";

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "swarm project checks {label} {}",
                std::process::id()
            ));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn load(&self, contents: &str) -> Result<ProjectProfile, CheckError> {
            let path = self.0.join("project.toml");
            std::fs::write(&path, contents).unwrap();
            ProjectProfile::load(path)
        }

        fn fake_program(&self) -> String {
            let source = swarm_testkit::fake_agent_exe().expect("build swarm-testkit's fake-agent");
            let name = format!("fake check{}", std::env::consts::EXE_SUFFIX);
            std::fs::copy(source, self.0.join(&name)).unwrap();
            format!("./{name}")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bundled_roblox_profile_declares_expected_checks_and_resources() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/roblox.toml");
        let profile = ProjectProfile::load(path).unwrap();
        assert_eq!(profile.name(), "roblox");
        assert_eq!(profile.resources(), ["studio"]);

        let checks = profile.checks();
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].program, "selene");
        assert_eq!(checks[0].args, ["src"]);
        assert_eq!(checks[1].program, "stylua");
        assert_eq!(checks[1].args, ["--check", "src"]);
        assert_eq!(checks[2].program, "rojo");
        assert_eq!(
            checks[2].args,
            [
                "build",
                "default.project.json",
                "--output",
                ".swarm-check.rbxl"
            ]
        );
        assert!(checks.iter().all(|check| check.timeout_seconds.is_some()));
    }

    #[tokio::test]
    async fn profile_can_explicitly_skip_checks() {
        let dir = TestDir::new("empty");
        let profile = dir.load(&format!("{PROFILE_HEADER}checks = []")).unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert!(report.checks.is_empty());
    }

    #[test]
    fn rejects_invalid_profiles() {
        let dir = TestDir::new("invalid");
        for body in [
            "checks = [",
            "rules = []",
            "[[checks]]\nprogram = 'tool'\ntimeout_seconds = 0",
        ] {
            let error = dir.load(&format!("{PROFILE_HEADER}{body}")).unwrap_err();
            assert!(matches!(error, CheckError::ParseProfile { .. }), "{error}");
        }
        let error = dir
            .load("version = 2\nname = 'test'\nchecks = []")
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::ProfileVersion { version: 2, .. }
        ));
        let error = dir
            .load(&format!("{PROFILE_HEADER}[[checks]]\nprogram = ' '"))
            .unwrap_err();
        assert!(matches!(error, CheckError::EmptyProgram { check: 1, .. }));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[checks]]\nprogram = 'tool'\nprepare = [{{ program = ' ' }}]"
            ))
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::EmptyPrepareProgram {
                check: 1,
                step: 1,
                ..
            }
        ));
        let error = dir
            .load(&format!("{PROFILE_HEADER}[[lune_tests]]\ndir = ' '"))
            .unwrap_err();
        assert!(matches!(error, CheckError::EmptyLuneDir { suite: 1, .. }));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[lune_tests]]\ndir = '../outside'"
            ))
            .unwrap_err();
        assert!(matches!(error, CheckError::InvalidLuneDir { suite: 1, .. }));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[lune_tests]]\ndir = 'tests'\nprogram = ''"
            ))
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::EmptyLuneProgram { suite: 1, .. }
        ));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[lune_tests]]\ndir = 'tests'\npattern = '[unclosed'"
            ))
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::InvalidLunePattern { suite: 1, .. }
        ));
    }

    #[tokio::test]
    async fn runs_in_order_in_the_worktree_and_stops_on_nonzero() {
        let dir = TestDir::new("gate");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
            [[checks]]
            program = '{program}'
            args = ['--write', 'marker file=made in worktree']
            [[checks]]
            program = '{program}'
            args = ['--cat', 'marker file', '--stderr', 'failed check', '--exit-code', '7']
            [[checks]]
            program = '{program}'
            args = ['--write', 'skipped=unexpected']"
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(report.checks.len(), 2);
        assert_eq!(
            report.checks[0].outcome.as_ref().unwrap().exit_code,
            Some(0)
        );
        let failure = &report.checks[1];
        assert_eq!(failure.command, profile.checks()[1]);
        assert_eq!(failure.outcome.as_ref().unwrap().exit_code, Some(7));
        assert!(failure.output.iter().any(|line| line.stream == Stream::Stdout
            && line.text.contains("made in worktree")));
        assert!(
            failure
                .output
                .iter()
                .any(|line| line.stream == Stream::Stderr && line.text == "failed check")
        );
        assert!(!dir.0.join("skipped").exists());
    }

    #[tokio::test]
    async fn successful_output_can_be_capped() {
        let dir = TestDir::new("cap");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}[[checks]]
            program = '{program}'
            args = ['--long-line', '12000', '--spam', '20000']"
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        let check = &report.checks[0];
        assert!(check.output_capped);
        assert!(check.outcome.as_ref().unwrap().lines_dropped > 0);
        let retained: usize = check.output.iter().map(|line| line.text.len()).sum();
        assert!(retained as u64 <= OUTPUT_LIMIT.max_total_bytes);
    }

    #[tokio::test]
    async fn reports_spawn_errors_as_gate_failures() {
        let dir = TestDir::new("spawn");
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}[[checks]]\nprogram = './does-not-exist.exe'"
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert!(matches!(
            report.checks[0].outcome,
            Err(ProcessError::Spawn { .. })
        ));
    }

    #[tokio::test]
    async fn reports_timeout_and_prevents_cancelled_checks_from_starting() {
        let dir = TestDir::new("stop");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}[[checks]]
            program = '{program}'
            args = ['--spawn-child', '60000', '--sleep-ms', '60000']
            timeout_seconds = 1"
            ))
            .unwrap();
        let cancel = CancellationToken::new();
        let report = run_checks(&profile, &dir.0, cancel.clone()).await.unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(
            report.checks[0].outcome.as_ref().unwrap().end,
            EndReason::TimedOut
        );

        cancel.cancel();
        let report = run_checks(&profile, &dir.0, cancel).await.unwrap();
        assert_eq!(report.status, GateStatus::Cancelled);
        assert!(report.checks.is_empty());
    }

    #[tokio::test]
    async fn cancels_a_running_check_and_keeps_its_output() {
        let dir = TestDir::new("cancel");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}[[checks]]
                program = '{program}'
                args = ['--stderr', 'running', '--write', 'started=yes', '--sleep-ms', '60000']"
            ))
            .unwrap();
        let cancel = CancellationToken::new();
        let started = dir.0.join("started");
        let cancel_after_start = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !started.is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("check never started");
            cancel.cancel();
        };
        let (report, ()) = tokio::join!(
            run_checks(&profile, &dir.0, cancel.clone()),
            cancel_after_start
        );
        let report = report.unwrap();
        assert_eq!(report.status, GateStatus::Cancelled);
        let check = &report.checks[0];
        assert_eq!(check.outcome.as_ref().unwrap().end, EndReason::Cancelled);
        assert!(
            check.output.iter().any(|line| line.text == "running"),
            "{check:?}"
        );
    }

    #[test]
    fn profile_parses_with_and_without_prepare() {
        let dir = TestDir::new("prepare-parse");
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                [[checks]]
                program = 'selene'
                args = ['src']

                [[checks]]
                program = 'luau-lsp'
                args = ['analyze', '--sourcemap=.swarm-sourcemap.json', 'src']
                timeout_seconds = 180
                prepare = [
                    {{ program = 'rojo', args = ['sourcemap', 'default.project.json', '--output', '.swarm-sourcemap.json'] }},
                ]
                "
            ))
            .unwrap();
        assert_eq!(profile.checks().len(), 2);
        assert!(profile.checks()[0].prepare.is_empty());
        assert_eq!(profile.checks()[1].prepare.len(), 1);
        assert_eq!(profile.checks()[1].prepare[0].program, "rojo");
        assert_eq!(
            profile.checks()[1].prepare[0].args,
            [
                "sourcemap",
                "default.project.json",
                "--output",
                ".swarm-sourcemap.json"
            ]
        );
        assert_eq!(profile.checks()[1].prepare[0].timeout_seconds, None);
    }

    #[tokio::test]
    async fn prepare_steps_run_in_order_before_main_command() {
        let dir = TestDir::new("prepare-ok");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                [[checks]]
                program = '{program}'
                args = ['--cat', '.swarm-sourcemap.json']
                prepare = [
                    {{ program = '{program}', args = ['--write', 'step1.txt=first'] }},
                    {{ program = '{program}', args = ['--write', '.swarm-sourcemap.json=sourcemap-ok'] }},
                ]
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].failed_prepare.is_none());
        assert!(dir.0.join("step1.txt").is_file());
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.stream == Stream::Stdout && line.text.contains("sourcemap-ok")),
            "{:?}",
            report.checks[0].output
        );
    }

    #[tokio::test]
    async fn failing_prepare_fails_check_and_skips_main_command() {
        let dir = TestDir::new("prepare-fail");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                [[checks]]
                program = '{program}'
                args = ['--write', 'main_ran=unexpected']
                prepare = [
                    {{ program = '{program}', args = ['--write', 'prep1=ok'] }},
                    {{ program = '{program}', args = ['--stderr', 'sourcemap failed', '--exit-code', '4'] }},
                ]
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(report.checks.len(), 1);
        let failure = &report.checks[0];
        assert_eq!(failure.outcome.as_ref().unwrap().exit_code, Some(4));
        let prep = failure.failed_prepare.as_ref().unwrap();
        assert_eq!(prep.step, 2);
        assert_eq!(prep.program, program);
        assert!(failure.output.iter().any(
            |line| line.stream == Stream::Stderr && line.text.contains("prepare step 2 failed")
        ));
        assert!(
            failure
                .output
                .iter()
                .any(|line| line.stream == Stream::Stderr && line.text == "sourcemap failed")
        );
        assert!(dir.0.join("prep1").is_file());
        assert!(!dir.0.join("main_ran").exists());
    }

    #[tokio::test]
    async fn lune_tests_discovers_nested_specs_in_sorted_order_and_ignores_others() {
        let dir = TestDir::new("lune-discover");
        let program = dir.fake_program();
        std::fs::create_dir_all(dir.0.join("tests/a")).unwrap();
        std::fs::create_dir_all(dir.0.join("tests/b")).unwrap();
        std::fs::create_dir_all(dir.0.join("tests/.git")).unwrap();
        std::fs::create_dir_all(dir.0.join("other")).unwrap();
        std::fs::write(dir.0.join("tests/z.spec.luau"), "return true").unwrap();
        std::fs::write(dir.0.join("tests/a/first.spec.luau"), "return true").unwrap();
        std::fs::write(dir.0.join("tests/a/helper.luau"), "return true").unwrap();
        std::fs::write(dir.0.join("tests/b/second.spec.luau"), "return true").unwrap();
        std::fs::write(dir.0.join("tests/.git/ignored.spec.luau"), "FAIL").unwrap();
        std::fs::write(dir.0.join("other/outside.spec.luau"), "FAIL").unwrap();

        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[lune_tests]]
                dir = 'tests'
                program = '{program}'
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        let names: Vec<&str> = report
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "lune tests/a/first.spec.luau",
                "lune tests/b/second.spec.luau",
                "lune tests/z.spec.luau",
            ]
        );
        assert_eq!(
            report.checks[0].command.args,
            ["run", "tests/a/first.spec.luau"]
        );
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.text.contains("run tests/a/first.spec.luau"))
        );
    }

    #[tokio::test]
    async fn lune_tests_passes_with_note_when_no_files_or_missing_dir() {
        let dir = TestDir::new("lune-empty");
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[lune_tests]]
                dir = 'tests'
                "
            ))
            .unwrap();

        // Missing directory.
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].outcome.as_ref().unwrap().success());
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.text == "no Lune tests found in tests")
        );

        // Existing directory with no matching spec files.
        std::fs::create_dir_all(dir.0.join("tests")).unwrap();
        std::fs::write(dir.0.join("tests/helper.luau"), "return {}").unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].outcome.as_ref().unwrap().success());
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.text == "no Lune tests found in tests")
        );
    }

    #[tokio::test]
    async fn lune_tests_failing_spec_fails_the_gate() {
        let dir = TestDir::new("lune-fail");
        let program = dir.fake_program();
        std::fs::create_dir_all(dir.0.join("tests")).unwrap();
        std::fs::write(dir.0.join("tests/a_pass.spec.luau"), "return true").unwrap();
        std::fs::write(dir.0.join("tests/b_fail.spec.luau"), "-- FAIL").unwrap();
        std::fs::write(dir.0.join("tests/c_skipped.spec.luau"), "return true").unwrap();

        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[lune_tests]]
                dir = 'tests'
                program = '{program}'
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.checks[0].name, "lune tests/a_pass.spec.luau");
        assert!(report.checks[0].outcome.as_ref().unwrap().success());
        assert_eq!(report.checks[1].name, "lune tests/b_fail.spec.luau");
        assert_eq!(
            report.checks[1].outcome.as_ref().unwrap().exit_code,
            Some(1)
        );
        assert!(
            report.checks[1]
                .output
                .iter()
                .any(|line| line.stream == Stream::Stderr
                    && line.text == "failed tests/b_fail.spec.luau")
        );
    }
}
