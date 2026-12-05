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
//!
//! [[jest_tests]]
//! program = "run-in-roblox"
//! args = ["--place", ".swarm-check.rbxl", "--script", "tests/jest.server.luau"]
//! timeout_seconds = 300
//! needs_studio = true
//! ```
//!
//! Each check may also declare optional `prepare` steps that run first in order in the same
//! worktree; a failing prepare step fails the check and skips its main command. Use `checks = []`
//! to opt out. Check arguments are passed individually. Bare program names use the process
//! runner's executable search and relative program paths are relative to the worktree. The default
//! timeout is 120 seconds per check.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use swarm_locks::CompiledGlob;
use swarm_platform::process::{
    self, EndReason, OutputLimit, OutputLine, ProcessError, ProcessOutcome, ProcessSpec, Stream,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PROFILE_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const DEFAULT_LUNE_PROGRAM: &str = "lune";
const DEFAULT_LUNE_PATTERN: &str = "*.spec.luau";
const DEFAULT_JEST_PROGRAM: &str = "run-in-roblox";
const DEFAULT_JEST_TIMEOUT_SECONDS: u64 = 300;
const STUDIO_RESOURCE: &str = "studio";
const NO_JEST_SUMMARY_NOTE: &str = "no Jest summary found";
const DEFAULT_TEST_PATTERN: &str = "*.spec.luau";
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

fn default_lune_dir() -> String {
    "tests".to_owned()
}

fn default_jest_program() -> String {
    DEFAULT_JEST_PROGRAM.to_owned()
}

fn default_jest_args() -> Vec<String> {
    vec![
        "--place".to_owned(),
        ".swarm-check.rbxl".to_owned(),
        "--script".to_owned(),
        "tests/jest.server.luau".to_owned(),
    ]
}

fn default_jest_timeout_seconds() -> NonZeroU64 {
    match NonZeroU64::new(DEFAULT_JEST_TIMEOUT_SECONDS) {
        Some(secs) => secs,
        None => NonZeroU64::MIN,
    }
}

fn default_jest_needs_studio() -> bool {
    true
}

fn default_test_pattern() -> String {
    DEFAULT_TEST_PATTERN.to_owned()
}

/// One named step in profile-driven verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifyStep {
    Checks,
    Lune,
    Jest,
    Review,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyConfig {
    #[serde(default)]
    default: Vec<VerifyStep>,
    #[serde(default)]
    by_type: BTreeMap<String, Vec<VerifyStep>>,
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
    jest_tests: Vec<JestTestSuite>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    effort: EffortRules,
    #[serde(default)]
    review: ReviewRules,
    #[serde(default)]
    verify: VerifyConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffortRules {
    #[serde(default, deserialize_with = "deserialize_heavy_paths")]
    heavy_paths: Vec<CompiledGlob>,
    #[serde(default)]
    heavy_keywords: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ReviewRules {
    cross_model: bool,
    by_type: BTreeMap<String, bool>,
}

impl Default for ReviewRules {
    fn default() -> Self {
        Self {
            cross_model: true,
            by_type: BTreeMap::new(),
        }
    }
}

fn deserialize_heavy_paths<'de, D>(deserializer: D) -> Result<Vec<CompiledGlob>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|path| CompiledGlob::parse(path).map_err(serde::de::Error::custom))
        .collect()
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

/// A Jest Lua test suite run through a CLI runner (such as `run-in-roblox`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JestTestSuite {
    #[serde(default = "default_lune_dir")]
    pub dir: String,
    #[serde(default = "default_test_pattern")]
    pub pattern: String,
    #[serde(default = "default_jest_program")]
    pub program: String,
    #[serde(default = "default_jest_args")]
    pub args: Vec<String>,
    #[serde(default)]
    pub prepare: Vec<PrepareStep>,
    #[serde(default = "default_jest_timeout_seconds")]
    pub timeout_seconds: NonZeroU64,
    #[serde(default = "default_jest_needs_studio")]
    pub needs_studio: bool,
}

/// Counts parsed from one Jest summary line (`Test Suites:` or `Tests:`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JestCounts {
    pub failed: u64,
    pub passed: u64,
    pub skipped: u64,
    pub total: u64,
}

impl fmt::Display for JestCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut write_part = |f: &mut fmt::Formatter<'_>, count: u64, label: &str| {
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            write!(f, "{count} {label}")
        };
        if self.failed > 0 {
            write_part(f, self.failed, "failed")?;
        }
        if self.passed > 0 {
            write_part(f, self.passed, "passed")?;
        }
        if self.skipped > 0 {
            write_part(f, self.skipped, "skipped")?;
        }
        write_part(f, self.total, "total")
    }
}

/// Parsed Jest summary lines from a `[[jest_tests]]` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JestSummary {
    pub suites: Option<JestCounts>,
    pub tests: Option<JestCounts>,
}

impl JestSummary {
    /// True when either `Test Suites:` or `Tests:` reported at least one failure.
    pub fn has_failures(&self) -> bool {
        self.suites.is_some_and(|s| s.failed > 0) || self.tests.is_some_and(|t| t.failed > 0)
    }
}

impl fmt::Display for JestSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.suites, self.tests) {
            (Some(suites), Some(tests)) => write!(f, "Test Suites: {suites}; Tests: {tests}"),
            (Some(suites), None) => write!(f, "Test Suites: {suites}"),
            (None, Some(tests)) => write!(f, "Tests: {tests}"),
            (None, None) => Ok(()),
        }
    }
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
    #[error("jest_tests {suite} in project profile {path:?} needs a program")]
    EmptyJestProgram { path: PathBuf, suite: usize },
    #[error("jest_tests {suite} in project profile {path:?} needs a dir")]
    EmptyJestDir { path: PathBuf, suite: usize },
    #[error("jest_tests {suite} in project profile {path:?} has invalid dir {dir:?}")]
    InvalidJestDir {
        path: PathBuf,
        suite: usize,
        dir: String,
    },
    #[error(
        "jest_tests {suite} in project profile {path:?} has invalid pattern {pattern:?}: {source}"
    )]
    InvalidJestPattern {
        path: PathBuf,
        suite: usize,
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error(
        "prepare step {step} of jest_tests {suite} in project profile {path:?} needs a program"
    )]
    EmptyJestPrepareProgram {
        path: PathBuf,
        suite: usize,
        step: usize,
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
    pub fn has_verify_config(&self) -> bool {
        !self.verify.default.is_empty() || !self.verify.by_type.is_empty()
    }

    pub fn verify_steps_for(&self, task_type: &str) -> Vec<VerifyStep> {
        if let Some((_, steps)) = self
            .verify
            .by_type
            .iter()
            .find(|(pattern, _)| verify_type_matches(pattern, task_type))
        {
            return steps.clone();
        }
        if !self.verify.default.is_empty() {
            return self.verify.default.clone();
        }
        vec![
            VerifyStep::Checks,
            VerifyStep::Lune,
            VerifyStep::Jest,
            VerifyStep::Review,
        ]
    }

    pub fn bug_test_locations(&self) -> Vec<String> {
        let mut out = Vec::new();
        for suite in &self.lune_tests {
            out.push(format!("lune: {}/{}", suite.dir, suite.pattern));
        }
        for suite in &self.jest_tests {
            out.push(format!("jest: {}/{}", suite.dir, suite.pattern));
        }
        out
    }

    /// Whether a planned task type prefers a reviewer from a different provider.
    pub fn cross_model_review(&self, task_type: &str) -> bool {
        self.review
            .by_type
            .get(task_type)
            .copied()
            .unwrap_or(self.review.cross_model)
    }

    /// Read and validate a profile before any check can run.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CheckError> {
        let path = dunce::simplified(path.as_ref());
        let contents = std::fs::read_to_string(path).map_err(|source| CheckError::ReadProfile {
            path: path.to_path_buf(),
            source,
        })?;
        let mut profile: Self =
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
        for (suite_idx, suite) in profile.jest_tests.iter().enumerate() {
            if suite.dir.trim().is_empty() {
                return Err(CheckError::EmptyJestDir {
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
                return Err(CheckError::InvalidJestDir {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                    dir: suite.dir.clone(),
                });
            }
            globset::Glob::new(&suite.pattern).map_err(|source| {
                CheckError::InvalidJestPattern {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                    pattern: suite.pattern.clone(),
                    source,
                }
            })?;
            if suite.program.trim().is_empty() {
                return Err(CheckError::EmptyJestProgram {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                });
            }
            if let Some(step_idx) = suite
                .prepare
                .iter()
                .position(|step| step.program.trim().is_empty())
            {
                return Err(CheckError::EmptyJestPrepareProgram {
                    path: path.to_path_buf(),
                    suite: suite_idx + 1,
                    step: step_idx + 1,
                });
            }
        }
        if profile.jest_tests.iter().any(|suite| suite.needs_studio)
            && !profile.resources.iter().any(|res| res == STUDIO_RESOURCE)
        {
            profile.resources.push(STUDIO_RESOURCE.to_owned());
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
            jest_tests: Vec::new(),
            resources: Vec::new(),
            effort: EffortRules::default(),
            review: ReviewRules::default(),
            verify: VerifyConfig::default(),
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

    pub fn jest_tests(&self) -> &[JestTestSuite] {
        &self.jest_tests
    }

    pub fn is_test_file(&self, rel_path: &str) -> bool {
        self.matching_test_suites(rel_path).is_some()
    }

    pub fn matching_test_suites(&self, rel_path: &str) -> Option<TestSuitesForFile> {
        let lune = self
            .lune_tests
            .iter()
            .enumerate()
            .filter_map(|(idx, suite)| {
                suite_matches_file(&suite.dir, &suite.pattern, rel_path).then_some(idx)
            })
            .collect::<Vec<_>>();
        let jest = self
            .jest_tests
            .iter()
            .enumerate()
            .filter_map(|(idx, suite)| {
                suite_matches_file(&suite.dir, &suite.pattern, rel_path).then_some(idx)
            })
            .collect::<Vec<_>>();
        if lune.is_empty() && jest.is_empty() {
            None
        } else {
            Some(TestSuitesForFile { lune, jest })
        }
    }

    pub fn resources(&self) -> &[String] {
        &self.resources
    }

    pub(crate) fn heavy_keyword(&self, task: &str) -> Option<&str> {
        if self.effort.heavy_keywords.is_empty() {
            return None;
        }
        task.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .filter(|word| !word.is_empty())
            .find_map(|word| {
                let word = word.to_lowercase();
                self.effort
                    .heavy_keywords
                    .iter()
                    .find(|keyword| word == keyword.to_lowercase())
                    .map(String::as_str)
            })
    }

    pub(crate) fn heavy_path(&self, owns: &[String]) -> Option<&str> {
        if self.effort.heavy_paths.is_empty() {
            return None;
        }
        owns.iter()
            // Invalid ownership is rejected by the scheduler.
            .filter_map(|path| CompiledGlob::parse(path).ok())
            .find_map(|owned| {
                self.effort
                    .heavy_paths
                    .iter()
                    .find(|heavy| heavy.overlaps(&owned))
                    .map(CompiledGlob::pattern)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestSuitesForFile {
    pub lune: Vec<usize>,
    pub jest: Vec<usize>,
}

/// Whether a `[verify.by_type]` glob selects this task type.
///
/// `task_type_of` yields folder-ish keys like `src/server`, while profile examples often use
/// ownership globs like `src/server/**`. Match the bare type and `type/_` so both forms work.
fn verify_type_matches(pattern: &str, task_type: &str) -> bool {
    let Ok(glob) = globset::Glob::new(pattern) else {
        return false;
    };
    let matcher = glob.compile_matcher();
    matcher.is_match(task_type) || matcher.is_match(format!("{task_type}/_"))
}

fn suite_matches_file(dir: &str, pattern: &str, rel_path: &str) -> bool {
    let rel = rel_path.replace('\\', "/");
    let dir = dir.trim().trim_matches('/').replace('\\', "/");
    if dir.is_empty() {
        return false;
    }
    if !rel.starts_with(&dir) {
        return false;
    }
    let suffix = rel.strip_prefix(&dir).unwrap_or("").trim_start_matches('/');
    if suffix.is_empty() {
        return false;
    }
    globset::Glob::new(pattern)
        .map(|glob| glob.compile_matcher().is_match(suffix))
        .unwrap_or(false)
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
    /// Optional human-readable summary or note (e.g. parsed Jest counts or
    /// `"no Jest summary found"`).
    pub summary: Option<String>,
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
    if profile.checks.is_empty() && profile.lune_tests.is_empty() && profile.jest_tests.is_empty() {
        return Ok(report);
    }
    let worktree = dunce::canonicalize(worktree).map_err(|source| CheckError::Worktree {
        path: worktree.to_path_buf(),
        source,
    })?;
    append_report(
        &mut report,
        run_check_commands(profile, &worktree, cancel.clone()).await,
    );
    if report.status == GateStatus::Passed {
        append_report(
            &mut report,
            run_lune_suites(profile, &worktree, cancel.clone()).await?,
        );
    }
    if report.status == GateStatus::Passed {
        append_report(
            &mut report,
            run_jest_suites(profile, &worktree, cancel.clone()).await,
        );
    }
    Ok(report)
}

fn append_report(report: &mut CheckReport, next: CheckReport) {
    report.status = next.status;
    report.checks.extend(next.checks);
}

pub async fn run_check_commands(
    profile: &ProjectProfile,
    worktree: &Path,
    cancel: CancellationToken,
) -> CheckReport {
    let mut report = CheckReport {
        status: GateStatus::Passed,
        checks: Vec::new(),
    };
    for command in &profile.checks {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            break;
        }
        let result = run_check(command, worktree, cancel.clone()).await;
        report.status = status_of(&result.outcome);
        report.checks.push(result);
        if report.status != GateStatus::Passed {
            break;
        }
    }
    report
}

pub async fn run_lune_suites(
    profile: &ProjectProfile,
    worktree: &Path,
    cancel: CancellationToken,
) -> Result<CheckReport, CheckError> {
    let mut report = CheckReport {
        status: GateStatus::Passed,
        checks: Vec::new(),
    };
    for suite in &profile.lune_tests {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            break;
        }
        let files = discover_lune_files(worktree, suite)?;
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
            let run = run_process(&suite.program, &args, timeout, worktree, cancel.clone()).await;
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
                summary: None,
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
    Ok(report)
}

pub async fn run_jest_suites(
    profile: &ProjectProfile,
    worktree: &Path,
    cancel: CancellationToken,
) -> CheckReport {
    let mut report = CheckReport {
        status: GateStatus::Passed,
        checks: Vec::new(),
    };
    for suite in &profile.jest_tests {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            break;
        }
        let (status, result) = run_jest_suite(suite, worktree, cancel.clone()).await;
        report.status = status;
        report.checks.push(result);
        if report.status != GateStatus::Passed {
            break;
        }
    }
    report
}

/// Run only the named test files (and any Jest suites they belong to). Used by `!bug` proof:
/// the same test files must fail on the base commit and pass on the task branch.
pub async fn run_test_files(
    profile: &ProjectProfile,
    worktree: &Path,
    test_files: &[String],
    cancel: CancellationToken,
) -> Result<CheckReport, CheckError> {
    let mut report = CheckReport {
        status: GateStatus::Passed,
        checks: Vec::new(),
    };
    if test_files.is_empty() {
        return Ok(report);
    }
    let worktree = dunce::canonicalize(worktree).map_err(|source| CheckError::Worktree {
        path: worktree.to_path_buf(),
        source,
    })?;

    let mut jest_suites: BTreeSet<usize> = BTreeSet::new();
    for rel in test_files {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            return Ok(report);
        }
        let Some(suites) = profile.matching_test_suites(rel) else {
            continue;
        };
        for idx in suites.lune {
            let Some(suite) = profile.lune_tests.get(idx) else {
                continue;
            };
            let timeout = Duration::from_secs(
                suite
                    .timeout_seconds
                    .map_or(DEFAULT_TIMEOUT_SECONDS, NonZeroU64::get),
            );
            let args = vec!["run".to_owned(), rel.clone()];
            let run = run_process(&suite.program, &args, timeout, &worktree, cancel.clone()).await;
            let result = CheckResult {
                name: format!("lune {rel}"),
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
                summary: None,
            };
            report.status = status_of(&result.outcome);
            report.checks.push(result);
            if report.status != GateStatus::Passed {
                return Ok(report);
            }
        }
        jest_suites.extend(suites.jest);
    }

    for idx in jest_suites {
        if cancel.is_cancelled() {
            report.status = GateStatus::Cancelled;
            break;
        }
        let Some(suite) = profile.jest_tests.get(idx) else {
            continue;
        };
        let (status, result) = run_jest_suite(suite, &worktree, cancel.clone()).await;
        report.status = status;
        report.checks.push(result);
        if report.status != GateStatus::Passed {
            break;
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
        summary: None,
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
                summary: None,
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
                summary: None,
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
            summary: None,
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
        summary: None,
    }
}

async fn run_jest_suite(
    suite: &JestTestSuite,
    worktree: &Path,
    cancel: CancellationToken,
) -> (GateStatus, CheckResult) {
    let command = CheckCommand {
        program: suite.program.clone(),
        args: suite.args.clone(),
        timeout_seconds: Some(suite.timeout_seconds),
        prepare: suite.prepare.clone(),
    };
    let mut result = run_check(&command, worktree, cancel).await;
    let mut status = status_of(&result.outcome);
    if result.failed_prepare.is_some() || status == GateStatus::Cancelled {
        return (status, result);
    }
    match parse_jest_summary(&result.output) {
        Some(parsed) => {
            let text = parsed.to_string();
            if status == GateStatus::Passed && parsed.has_failures() {
                status = GateStatus::Failed;
                result.output.push(OutputLine {
                    stream: Stream::Stderr,
                    text: format!("Jest reported failures despite exit 0: {text}"),
                    truncated: false,
                });
            }
            result.summary = Some(text);
        }
        None if status == GateStatus::Passed => {
            result.summary = Some(NO_JEST_SUMMARY_NOTE.to_owned());
            result.output.push(OutputLine {
                stream: Stream::Stdout,
                text: NO_JEST_SUMMARY_NOTE.to_owned(),
                truncated: false,
            });
        }
        None => {}
    }
    (status, result)
}

/// Parse Jest `Test Suites:` and `Tests:` summary lines from combined stdout and stderr.
pub fn parse_jest_summary(lines: &[OutputLine]) -> Option<JestSummary> {
    let mut summary = JestSummary::default();
    for line in lines {
        let clean = strip_ansi(&line.text);
        let trimmed = clean.trim();
        if let Some(rest) = trimmed.strip_prefix("Test Suites:")
            && let Some(counts) = parse_jest_counts(rest)
        {
            summary.suites = Some(counts);
        } else if let Some(rest) = trimmed.strip_prefix("Tests:")
            && let Some(counts) = parse_jest_counts(rest)
        {
            summary.tests = Some(counts);
        }
    }
    (summary.suites.is_some() || summary.tests.is_some()).then_some(summary)
}

fn parse_jest_counts(rest: &str) -> Option<JestCounts> {
    let mut counts = JestCounts::default();
    let mut saw_any = false;
    for part in rest.split(',') {
        let mut tokens = part.split_whitespace();
        let first = tokens.next()?;
        let count: u64 = first.parse().ok()?;
        let second = tokens.next()?;
        if second.eq_ignore_ascii_case("of") {
            let total_num: u64 = tokens.next()?.parse().ok()?;
            let label = tokens.next()?;
            if tokens.next().is_some() || !label.eq_ignore_ascii_case("total") {
                return None;
            }
            counts.total = total_num;
            saw_any = true;
            continue;
        }
        if tokens.next().is_some() {
            return None;
        }
        if second.eq_ignore_ascii_case("failed") {
            counts.failed = count;
        } else if second.eq_ignore_ascii_case("passed") {
            counts.passed = count;
        } else if second.eq_ignore_ascii_case("skipped")
            || second.eq_ignore_ascii_case("pending")
            || second.eq_ignore_ascii_case("todo")
        {
            counts.skipped = counts.skipped.saturating_add(count);
        } else if second.eq_ignore_ascii_case("total") {
            counts.total = count;
        } else {
            return None;
        }
        saw_any = true;
    }
    saw_any.then_some(counts)
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for seq in chars.by_ref() {
                if ('@'..='~').contains(&seq) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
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
        assert_eq!(
            profile.heavy_keyword("Update ProcessReceipt"),
            Some("ProcessReceipt")
        );
        assert_eq!(profile.heavy_keyword("Check RemoteEventName"), None);
        assert_eq!(
            profile.heavy_path(&["src/server/*/Profile.luau".to_owned()]),
            Some("src/server/Data/**")
        );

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
            "rules = []",
            "checks = []\n[effort]\nheavy_paths = ['../outside']",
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
        let error = dir
            .load(&format!("{PROFILE_HEADER}[[jest_tests]]\nprogram = ' '"))
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::EmptyJestProgram { suite: 1, .. }
        ));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[jest_tests]]\nprepare = [{{ program = '' }}]"
            ))
            .unwrap_err();
        assert!(matches!(
            error,
            CheckError::EmptyJestPrepareProgram {
                suite: 1,
                step: 1,
                ..
            }
        ));
        let error = dir
            .load(&format!(
                "{PROFILE_HEADER}[[jest_tests]]\ntimeout_seconds = 0"
            ))
            .unwrap_err();
        assert!(matches!(error, CheckError::ParseProfile { .. }));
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

    #[test]
    fn jest_tests_toml_parses_with_defaults() {
        let dir = TestDir::new("jest-defaults");
        let profile = dir
            .load(&format!("{PROFILE_HEADER}[[jest_tests]]\n"))
            .unwrap();
        assert_eq!(profile.jest_tests().len(), 1);
        let suite = &profile.jest_tests()[0];
        assert_eq!(suite.dir, "tests");
        assert_eq!(suite.pattern, "*.spec.luau");
        assert_eq!(suite.program, "run-in-roblox");
        assert_eq!(
            suite.args,
            [
                "--place",
                ".swarm-check.rbxl",
                "--script",
                "tests/jest.server.luau"
            ]
        );
        assert!(suite.prepare.is_empty());
        assert_eq!(suite.timeout_seconds.get(), 300);
        assert!(suite.needs_studio);
    }

    #[test]
    fn jest_tests_studio_resource_depends_on_needs_studio() {
        let dir = TestDir::new("jest-studio");
        let with_studio = dir
            .load(&format!("{PROFILE_HEADER}[[jest_tests]]\n"))
            .unwrap();
        assert_eq!(with_studio.resources(), ["studio"]);

        let already_declared = dir
            .load(&format!(
                "{PROFILE_HEADER}resources = ['studio']\n[[jest_tests]]\n"
            ))
            .unwrap();
        assert_eq!(already_declared.resources(), ["studio"]);

        let without_studio = dir
            .load(&format!(
                "{PROFILE_HEADER}[[jest_tests]]\nneeds_studio = false\n"
            ))
            .unwrap();
        assert!(without_studio.resources().is_empty());
    }

    #[test]
    fn profile_matches_test_files_by_suite_dir_and_pattern() {
        let dir = TestDir::new("test-file-match");
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                [[lune_tests]]
                dir = 'tests/lune'
                pattern = '*.spec.luau'
                [[jest_tests]]
                dir = 'tests/jest'
                pattern = '*.spec.luau'
                "
            ))
            .unwrap();
        assert!(profile.is_test_file("tests/lune/a.spec.luau"));
        assert!(profile.is_test_file("tests/jest/b.spec.luau"));
        assert!(!profile.is_test_file("tests/lune/a.helper.luau"));
        assert!(!profile.is_test_file("src/server/main.luau"));
    }

    #[test]
    fn verify_config_defaults_to_legacy_and_rejects_unknown_steps() {
        let dir = TestDir::new("verify-config");
        let legacy = dir.load(&format!("{PROFILE_HEADER}checks = []")).unwrap();
        assert!(!legacy.has_verify_config());
        assert_eq!(
            legacy.verify_steps_for("src/server"),
            [
                VerifyStep::Checks,
                VerifyStep::Lune,
                VerifyStep::Jest,
                VerifyStep::Review
            ]
        );

        let configured = dir
            .load(&format!(
                "{PROFILE_HEADER}checks = []
                [verify]
                default = ['checks', 'review']
                [verify.by_type]
                'src/server/**' = ['checks', 'lune', 'review']
                "
            ))
            .unwrap();
        assert!(configured.has_verify_config());
        assert_eq!(
            configured.verify_steps_for("src/server"),
            [VerifyStep::Checks, VerifyStep::Lune, VerifyStep::Review]
        );
        assert_eq!(
            configured.verify_steps_for("src/client"),
            [VerifyStep::Checks, VerifyStep::Review]
        );

        let err = dir
            .load(&format!(
                "{PROFILE_HEADER}checks = []
                [verify]
                default = ['checks', 'magic']
                "
            ))
            .unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(err, CheckError::ParseProfile { .. }) && message.contains("magic"),
            "{err}"
        );
    }

    #[test]
    fn parse_jest_summary_handles_ansi_and_varied_formats() {
        let line = |stream, text: &str| OutputLine {
            stream,
            text: text.to_owned(),
            truncated: false,
        };
        let parsed = parse_jest_summary(&[
            line(Stream::Stdout, "Tests: starting suite"),
            line(
                Stream::Stdout,
                "\x1b[1mTest Suites:\x1b[22m \x1b[32m2 passed\x1b[39m, 2 total",
            ),
            line(
                Stream::Stderr,
                "Tests:       1 failed, 2 skipped, 4 passed, 7 total",
            ),
        ])
        .unwrap();
        assert_eq!(
            parsed.suites,
            Some(JestCounts {
                failed: 0,
                passed: 2,
                skipped: 0,
                total: 2,
            })
        );
        assert_eq!(
            parsed.tests,
            Some(JestCounts {
                failed: 1,
                passed: 4,
                skipped: 2,
                total: 7,
            })
        );
        assert!(parsed.has_failures());
        assert_eq!(
            parsed.to_string(),
            "Test Suites: 2 passed, 2 total; Tests: 1 failed, 4 passed, 2 skipped, 7 total"
        );

        let no_summary = parse_jest_summary(&[line(Stream::Stdout, "Tests: not a summary line")]);
        assert!(no_summary.is_none());
    }

    #[tokio::test]
    async fn jest_tests_passes_on_exit_zero_with_passing_summary() {
        let dir = TestDir::new("jest-pass");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[jest_tests]]
                program = '{program}'
                args = [
                    'jest',
                    '--stdout', 'Test Suites: 1 passed, 1 total',
                    '--stdout', 'Tests: 5 passed, 5 total',
                    '--exit-code', '0',
                ]
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(
            report.checks[0].summary.as_deref(),
            Some("Test Suites: 1 passed, 1 total; Tests: 5 passed, 5 total")
        );
    }

    #[tokio::test]
    async fn jest_tests_fails_when_summary_reports_failures_even_with_exit_zero() {
        let dir = TestDir::new("jest-fail-exit0");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[jest_tests]]
                program = '{program}'
                args = [
                    'jest',
                    '--stderr', 'Tests: 2 failed, 5 passed, 7 total',
                    '--exit-code', '0',
                ]
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(
            report.checks[0].outcome.as_ref().unwrap().exit_code,
            Some(0)
        );
        assert_eq!(
            report.checks[0].summary.as_deref(),
            Some("Tests: 2 failed, 5 passed, 7 total")
        );
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.stream == Stream::Stderr
                    && line.text.contains("Jest reported failures despite exit 0"))
        );
    }

    #[tokio::test]
    async fn jest_tests_fails_on_nonzero_exit_code() {
        let dir = TestDir::new("jest-exit1");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[jest_tests]]
                program = '{program}'
                args = [
                    'jest',
                    '--stderr', 'Tests: 1 failed, 2 passed, 3 total',
                    '--exit-code', '1',
                ]
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Failed);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(
            report.checks[0].outcome.as_ref().unwrap().exit_code,
            Some(1)
        );
        assert_eq!(
            report.checks[0].summary.as_deref(),
            Some("Tests: 1 failed, 2 passed, 3 total")
        );
    }

    #[tokio::test]
    async fn jest_tests_passes_with_note_when_exit_zero_and_no_summary() {
        let dir = TestDir::new("jest-no-summary");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[jest_tests]]
                program = '{program}'
                args = ['jest', '--stdout', 'studio finished cleanly', '--exit-code', '0']
                "
            ))
            .unwrap();
        let report = run_checks(&profile, &dir.0, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, GateStatus::Passed);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(
            report.checks[0].summary.as_deref(),
            Some("no Jest summary found")
        );
        assert!(
            report.checks[0]
                .output
                .iter()
                .any(|line| line.text == "no Jest summary found")
        );
    }

    #[tokio::test]
    async fn jest_tests_prepare_failure_skips_main_program() {
        let dir = TestDir::new("jest-prepare-fail");
        let program = dir.fake_program();
        let profile = dir
            .load(&format!(
                "{PROFILE_HEADER}
                checks = []
                [[jest_tests]]
                program = '{program}'
                args = ['jest', '--write', 'main_ran=unexpected', '--exit-code', '0']
                prepare = [
                    {{ program = '{program}', args = ['--stderr', 'rojo build failed', '--exit-code', '3'] }},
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
        assert_eq!(failure.outcome.as_ref().unwrap().exit_code, Some(3));
        assert_eq!(failure.failed_prepare.as_ref().unwrap().step, 1);
        assert!(failure.summary.is_none());
        assert!(!dir.0.join("main_ran").exists());
    }
}
