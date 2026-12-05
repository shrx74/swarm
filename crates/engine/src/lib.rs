//! Scheduler, triage, planner, dispatcher, reviewer, merge queue, event bus.
//!
//! Layer: L3. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

mod best_of;
pub mod cancel;
pub mod checks;
pub mod conflicts;
pub mod dispatch;
pub mod doctor;
pub mod merge;
pub mod orchestrator;
pub mod ownership;
pub mod preview;
pub mod prompts;
pub mod recover;
pub mod review;
pub mod runner;
pub mod schedule;
pub mod service;
pub mod setup;
pub mod timeline;
pub mod update;
pub mod usage;

pub use best_of::pick_candidate;
pub use cancel::{CancelRegistry, RunHandle};
pub use checks::{
    CheckCommand, CheckError, CheckReport, CheckResult, FailedPrepare, GateStatus, JestCounts,
    JestSummary, JestTestSuite, LuneTestSuite, PrepareStep, ProjectProfile, VerifyStep,
    parse_jest_summary, run_check_commands, run_checks, run_jest_suites, run_lune_suites,
    run_test_files,
};
pub use conflicts::{ConflictScanError, ConflictWarning, ConflictWatch, scan};
pub use dispatch::{
    Dispatched, EngineError, IdleAgent, Job, RetryJob, dispatch_one, dispatch_task, retry_task,
};
pub use doctor::{DoctorItem, DoctorReport, DoctorStatus};
pub use merge::{DEFAULT_MAX_REBASES, MergeError, MergeQueue, MergeResult};
pub use orchestrator::{
    Answer, BUG_PREFIX, CliOrchestrator, HEAVY_PREFIX, LIGHT_PREFIX, Orchestrator,
    OrchestratorError, Overrides, PLAN_PREFIX, PlanOutcome, QUICK_PREFIX, Triage, TriageDecision,
    TriageSource, override_of, overrides_of, parse_triage_word,
};
pub use ownership::{OwnershipError, StrayPath, StrayReason, hold_reason, stray_paths};
pub use prompts::{
    BugWorkerInput, DEFAULT_DIFF_MAX_BYTES, PlanInput, PromptError, RetryInput, ReviewInput,
    TriageInput, WorkerInput, neutralize_closing_tag, render_plan, render_retry, render_review,
    render_review_with_diff_budget, render_triage, render_worker, render_worker_bug, truncate_diff,
};
pub use recover::{RecoverError, Recovered, accept, discard, requeue};
pub use review::{Review, ReviewError, ReviewOutcome, Verdict, review, review_json_schema};
pub use runner::{
    DEFAULT_CONFLICT_SCAN_EVERY, DEFAULT_MAX_RETRIES, DEFAULT_RATE_LIMIT_BACKOFF,
    DEFAULT_SIMPLE_FILE_LIMIT, Runner, RunnerAgent, RunnerConfig, RunnerError, StepReport,
};
pub use schedule::{
    AgentSlot, Assignment, MIN_SAMPLES, PassRate, Pick, ReadyTask, SkipReason, Skipped, pick,
    task_type_of,
};
pub use service::{
    AGENT_OUTPUT_KINDS, AGENT_OUTPUT_LIMIT, AgentRow, Command, DEFAULT_DIFF_TARGET,
    DEFAULT_ORCHESTRATOR_TIMEOUT, DEFAULT_RUN_TIMEOUT, DIFF_TEXT_CAP, DiffBody, EngineHandle,
    EngineOptions, EngineService, Event, EventRow, LOGIN_CHECK_TIMEOUT, LOGIN_STATUS_CHECKING,
    ProviderFactory, RUNNER_IDLE_POLL, SHUTDOWN_TIMEOUT, SNAPSHOT_EVENT_LIMIT, SNAPSHOT_REFRESH,
    ServiceError, Snapshot, TaskRow, login_cli_missing_message, resolve_login_cli,
};
pub use timeline::{
    DEFAULT_TIMELINE_HOURS, HOUR_MS, TimelineBar, TimelineBarKind, TimelineLane, TimelineView,
    timeline_view, timeline_view_hours,
};
pub use usage::{
    AGY_NEAR_LIMIT_REMAINING_PERCENT, AgentUsageEntry, AgentUsageView,
    BUDGET_NEAR_LIMIT_USED_PERCENT, BudgetRemaining, ClaudeRemaining, RemainingStatus, TaskCostRow,
    USAGE_RECENT_TASKS, UsageDashboard, agent_usage_view, near_limit_warning,
    persist_provider_quota, usage_dashboard, usage_views,
};
// Re-export store usage shapes the dashboard views carry so UI/tests need not depend on store.
pub use setup::{WIZARD_FILE, WIZARD_SETTINGS_VERSION, WizardSettings};
pub use swarm_store::{UsageBucket, WindowUsage};
pub use update::{
    AvailableUpdate, InstallLaunched, ReleaseAsset, UpdateError, check_for_update,
    install_windows_update, is_allowed_asset_url, is_newer_stable, parse_sha256_file,
    select_windows_msi_assets, verify_sha256,
};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 3;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 3);
    }
}

#[cfg(test)]
mod layering {
    #[test]
    fn dependencies_are_lower_layers() {
        for dep in [
            swarm_core::LAYER,
            swarm_platform::LAYER,
            swarm_git::LAYER,
            swarm_providers::LAYER,
            swarm_locks::LAYER,
            swarm_store::LAYER,
        ] {
            assert!(dep < super::LAYER);
        }
    }
}
