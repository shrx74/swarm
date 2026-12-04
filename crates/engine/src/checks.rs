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
//! ```
//!
//! Use `checks = []` to opt out. Check arguments are passed individually. Bare program
//! names use the process runner's executable search and relative program paths are
//! relative to the worktree. The default timeout is 120 seconds per check.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use swarm_locks::CompiledGlob;
use swarm_platform::process::{
    self, EndReason, OutputLimit, OutputLine, ProcessError, ProcessOutcome, ProcessSpec,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PROFILE_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const OUTPUT_LIMIT: OutputLimit = OutputLimit {
    max_total_bytes: 64 * 1024,
    max_line_bytes: 4 * 1024,
};
// The byte budget excludes line endings. Bound the number of retained lines as well.
const MAX_OUTPUT_LINES: usize = 4096;

/// A project profile loaded from versioned TOML.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectProfile {
    version: u32,
    name: String,
    checks: Vec<CheckCommand>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    effort: EffortRules,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffortRules {
    #[serde(default, deserialize_with = "deserialize_heavy_paths")]
    heavy_paths: Vec<CompiledGlob>,
    #[serde(default)]
    heavy_keywords: Vec<String>,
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

/// One executable and its arguments as declared in a profile.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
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
    #[error("could not resolve worktree {path:?}: {source}")]
    Worktree {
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
        if let Some(index) = profile
            .checks
            .iter()
            .position(|check| check.program.trim().is_empty())
        {
            return Err(CheckError::EmptyProgram {
                path: path.to_path_buf(),
                check: index + 1,
            });
        }
        Ok(profile)
    }

    /// A profile with no checks and no resources, for a project that has none yet.
    pub fn without_checks(name: impl Into<String>) -> Self {
        Self {
            version: PROFILE_VERSION,
            name: name.into(),
            checks: Vec::new(),
            resources: Vec::new(),
            effort: EffortRules::default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn checks(&self) -> &[CheckCommand] {
        &self.checks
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

/// Command outcome and bounded diagnostics from both output streams.
#[derive(Debug)]
pub struct CheckResult {
    pub command: CheckCommand,
    pub outcome: Result<ProcessOutcome, ProcessError>,
    pub output: Vec<OutputLine>,
    /// Output was cut by the process runner or by the retained-line limit.
    pub output_capped: bool,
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
    if profile.checks.is_empty() {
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
        report.status = match &result.outcome {
            Ok(outcome) if outcome.success() => GateStatus::Passed,
            Ok(outcome) if outcome.end == EndReason::Cancelled => GateStatus::Cancelled,
            _ => GateStatus::Failed,
        };
        report.checks.push(result);
        if report.status != GateStatus::Passed {
            break;
        }
    }
    Ok(report)
}

async fn run_check(
    command: &CheckCommand,
    worktree: &Path,
    cancel: CancellationToken,
) -> CheckResult {
    let program = Path::new(&command.program);
    let program = if program.is_relative()
        && program
            .parent()
            .is_some_and(|dir| !dir.as_os_str().is_empty())
    {
        worktree.join(program)
    } else {
        dunce::simplified(program).to_path_buf()
    };
    let timeout = Duration::from_secs(
        command
            .timeout_seconds
            .map_or(DEFAULT_TIMEOUT_SECONDS, NonZeroU64::get),
    );
    let spec = ProcessSpec::new(program, timeout)
        .args(&command.args)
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
    CheckResult {
        command: command.clone(),
        outcome,
        output,
        output_capped,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use swarm_platform::process::Stream;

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
            if let Ok(entries) = std::fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            let _ = std::fs::remove_dir(&self.0);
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
}
