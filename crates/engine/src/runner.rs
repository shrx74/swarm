//! The run loop: triage, plan, schedule, run in parallel, merge.
//!
//! One [`Runner`] drives a whole inbox. Each [`Runner::step`]:
//! 1. triages new tasks (`!quick` / `!plan`, else one orchestrator call);
//! 2. plans multi tasks into child tasks (re-asked once when invalid);
//! 3. picks ready tasks (simple tasks, and subtasks whose dependencies merged) for free agents
//!    under the lock manager, and starts each run on its own tokio task with its own database
//!    connection;
//! 4. verifies finished runs (`reviewing`): the project checks in the task's worktree, then, for
//!    planned subtasks, the orchestrator's review of the diff against the acceptance list;
//! 5. sends a rejected run back to the agent that made it, resuming its session with the
//!    failure output, up to [`RunnerConfig::max_retries`] times, then holds it for the person;
//! 6. sends approved runs to the serial merge queue;
//! 7. closes a planned task once its subtasks are all merged, or holds it when one is not.
//!
//! A task keeps its path and resource locks from the start of its run until it is merged,
//! failed, held or re-queued, so nothing overlapping starts while it is being verified.
//!
//! Every decision is written to the event log. Agent runs and merges never block the loop: they
//! run concurrently and report back through a [`JoinSet`].

mod best_of;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::{AgentId, AgentState, EffortTier, Subtask, TaskId, TaskState, Timestamp};
use swarm_git::{GitError, Worktrees, branch_changed_paths, branch_diff, rev_parse};
use swarm_locks::{LockGuard, LockManager};
use swarm_providers::Provider;
use swarm_providers::driver::AgentContext;
use swarm_store::{Backoff, RunOutcome, Store, StoreError, SubtaskSpec, TaskRecord, TriageKind};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::checks::{
    GateStatus, ProjectProfile, VerifyStep, run_check_commands, run_jest_suites, run_lune_suites,
    run_test_files,
};
use crate::conflicts::{self, ConflictScanError, ConflictWarning, ConflictWatch};
use crate::dispatch::{
    EngineError, IdleAgent, Job, RetryJob, RunSettings, dispatch_with_settings, log_rate_limit,
    retry_with_settings,
};
use crate::merge::{MergeError, MergeQueue, check_failure};
use crate::orchestrator::{
    self, CliOrchestrator, OrchestratorCheckout, OrchestratorCheckouts, OrchestratorError,
    Overrides, Triage, overrides_of,
};
use crate::prompts::{
    BugWorkerInput, PlanInput, PromptError, RetryInput, ReviewInput, WorkerInput, render_retry,
    render_worker, render_worker_bug,
};
use crate::review::{self, ReviewError, Verdict};
use crate::schedule::{AgentSlot, PassRate, ReadyTask, best_agents, pick, task_type_of};

/// One logged-in agent the runner may use.
#[derive(Clone)]
pub struct RunnerAgent {
    /// Agent id.
    pub id: AgentId,
    /// Its CLI adapter.
    pub provider: Arc<dyn Provider>,
    /// Profile and resolved program.
    pub context: AgentContext,
    /// Most runs at once on this agent.
    pub concurrency_cap: u8,
}

/// Where and how the runner works.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// The Swarm database file (each concurrent run opens its own connection).
    pub db: PathBuf,
    /// Main checkout of the game repository.
    pub repo: PathBuf,
    /// Branch merged into.
    pub target: String,
    /// Where task worktrees go.
    pub worktree_root: PathBuf,
    /// Project checks run before every merge.
    pub profile: ProjectProfile,
    /// Deadline for one worker run.
    pub run_timeout: Duration,
    /// Deadline for one orchestrator question.
    pub orchestrator_timeout: Duration,
    /// Fallback delays when a provider reports a limit without a reset time.
    pub rate_limit_backoff: Backoff,
    /// How many times a run that fails its checks or review goes back to its agent before
    /// the task is held for the person.
    pub max_retries: u32,
    /// Most files a simple task may change before it needs the orchestrator's review (or the
    /// person's, when there is no orchestrator).
    pub simple_file_limit: usize,
    /// How often to preview merges between active task branches and the target.
    pub conflict_scan_every: Duration,
}

/// Default for [`RunnerConfig::simple_file_limit`].
pub const DEFAULT_SIMPLE_FILE_LIMIT: usize = 20;

/// Default for [`RunnerConfig::max_retries`].
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Default for [`RunnerConfig::rate_limit_backoff`].
pub const DEFAULT_RATE_LIMIT_BACKOFF: Backoff = Backoff::DEFAULT;

/// Default for [`RunnerConfig::conflict_scan_every`].
pub const DEFAULT_CONFLICT_SCAN_EVERY: Duration = Duration::from_secs(2 * 60);

/// Why the runner stopped.
#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    /// The database rejected a read or write.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The worktree root is unusable.
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    /// The merge queue could not be set up.
    #[error(transparent)]
    Merge(#[from] MergeError),
}

/// What one [`Runner::step`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StepReport {
    /// Tasks triaged this step.
    pub triaged: Vec<TaskId>,
    /// Tasks planned this step.
    pub planned: Vec<TaskId>,
    /// Runs started this step.
    pub started: Vec<TaskId>,
    /// Runs sent back to their agent this step.
    pub retried: Vec<TaskId>,
    /// Runs approved for merge this step (checks and, for subtasks, review passed).
    pub approved: Vec<TaskId>,
    /// Runs or merges that finished this step.
    pub finished: Vec<TaskId>,
    /// Planned tasks closed (merged or held) this step.
    pub closed: Vec<TaskId>,
}

impl StepReport {
    fn did_something(&self) -> bool {
        !(self.triaged.is_empty()
            && self.planned.is_empty()
            && self.started.is_empty()
            && self.retried.is_empty()
            && self.approved.is_empty()
            && self.finished.is_empty()
            && self.closed.is_empty())
    }
}

enum Done {
    Run {
        task: TaskId,
        agent: AgentId,
        result: Result<(), String>,
    },
    Merge {
        task: TaskId,
        result: Result<(), MergeError>,
    },
    Verify {
        task: TaskId,
        reviewer: Option<AgentId>,
        result: Verified,
    },
    Headroom {
        agent: AgentId,
        headroom: Option<u16>,
        /// Full Antigravity quota snapshot when the provider reported one.
        quota: Option<swarm_providers::QuotaSnapshot>,
    },
    ConflictScan(Result<Vec<ConflictWarning>, ConflictScanError>),
}

#[derive(Clone)]
struct RetryFeedback {
    reason: String,
    feedback: String,
}

/// How often each agent's usage headroom is read again (M3.4c).
pub const HEADROOM_REFRESH: Duration = Duration::from_secs(10 * 60);

/// Deadline for one headroom read.
/// How far back routing by results looks (M12.3): 30 days, in milliseconds.
const PASS_RATE_WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1000;

const HEADROOM_TIMEOUT: Duration = Duration::from_secs(30);

/// What verifying one finished run found.
enum Verified {
    /// Checks passed, and the review (when there is one) passed.
    Approved {
        note: String,
        /// The commit the checks passed at.
        head: Option<String>,
    },
    /// Checks or review failed; `feedback` goes to the agent, `why` to the log.
    Rejected {
        why: String,
        feedback: String,
        outcome: RunOutcome,
    },
    /// The orchestrator hit its usage limit before it could review.
    OrchestratorLimited {
        agent: AgentId,
        reset_at: Option<Timestamp>,
    },
    /// The run must wait for the person (the safety net caught it).
    Hold(String),
    Cancelled,
    /// Verification itself could not run.
    Error(String),
}

/// Drives the inbox. See the module docs.
pub struct Runner {
    cfg: RunnerConfig,
    agents: Vec<RunnerAgent>,
    orchestrator: Option<AgentId>,
    locks: LockManager,
    /// Locks of tasks from the start of their run until they leave `running`/`reviewing`.
    held: HashMap<TaskId, LockGuard>,
    running: HashMap<AgentId, u8>,
    work: JoinSet<Done>,
    // Reviews finish cooperatively on shutdown before the checkout pool is removed.
    verifications: JoinSet<Done>,
    /// Tasks with a run, verification or merge in flight.
    active: HashSet<TaskId>,
    /// Reviewing tasks that passed verification and may merge.
    /// With the commit the checks passed at, so the merge can skip running them again.
    approved: HashMap<TaskId, Option<String>>,
    /// Reviewing tasks waiting to go back to their agent, with the feedback.
    retries: HashMap<TaskId, RetryFeedback>,
    /// Last known usage headroom per agent, and when it was asked for.
    headroom: HashMap<AgentId, (Option<u16>, std::time::Instant)>,
    conflict_watch: ConflictWatch,
    /// Last timer tick, or `None` when this Git lacks merge previews.
    conflict_scan_tick: Option<Instant>,
    conflict_scan_running: bool,
    conflict_scan_failed: bool,
    queue: Arc<MergeQueue>,
    worktrees: Arc<Worktrees>,
    orchestrator_checkouts: Arc<OrchestratorCheckouts>,
    recovered_orchestrator_checkouts: bool,
    cancel: CancellationToken,
}

impl Runner {
    /// A runner over `agents`. `orchestrator` answers triage and planning (when `None`, every
    /// task without `!plan` is simple, and `!plan` tasks fail with a clear reason).
    pub fn new(
        cfg: RunnerConfig,
        agents: Vec<RunnerAgent>,
        orchestrator: Option<AgentId>,
        cancel: CancellationToken,
    ) -> Result<Self, RunnerError> {
        let queue = Arc::new(MergeQueue::new(&cfg.repo, cfg.target.clone())?);
        let worktrees = Arc::new(Worktrees::new(cfg.worktree_root.clone())?);
        let orchestrator_checkouts = Arc::new(OrchestratorCheckouts::new(
            Arc::clone(&worktrees),
            cfg.db.clone(),
        ));
        Ok(Self {
            cfg,
            agents,
            orchestrator,
            locks: LockManager::new(),
            held: HashMap::new(),
            running: HashMap::new(),
            work: JoinSet::new(),
            verifications: JoinSet::new(),
            active: HashSet::new(),
            approved: HashMap::new(),
            retries: HashMap::new(),
            headroom: HashMap::new(),
            conflict_watch: ConflictWatch::new(),
            conflict_scan_tick: Some(Instant::now()),
            conflict_scan_running: false,
            conflict_scan_failed: false,
            queue,
            worktrees,
            orchestrator_checkouts,
            recovered_orchestrator_checkouts: false,
            cancel: cancel.child_token(),
        })
    }

    /// Tasks with a run, verification or merge still going.
    pub fn in_flight(&self) -> usize {
        self.active.len()
    }

    /// Step until nothing is left to do: no runs or merges in flight and a step that changed
    /// nothing. Waits for the next run or merge to finish between steps.
    pub async fn run_until_idle(&mut self, store: &mut Store) -> Result<(), RunnerError> {
        let result = self.run_inbox(store).await;
        if self.cancel.is_cancelled() || result.is_err() {
            self.cancel.cancel();
            self.work.shutdown().await;
            let mut report = StepReport::default();
            while let Some(done) = self.verifications.join_next().await {
                self.finish(store, done, &mut report)?;
            }
            for &task in &self.active {
                if store
                    .task(task)?
                    .is_some_and(|task| task.state() == &TaskState::Running)
                {
                    store.finish_worker_attempt(task, RunOutcome::Cancelled)?;
                }
            }
            self.active.clear();
            self.running.clear();
        }
        let cleanup = self.orchestrator_checkouts.cleanup(store).await;
        result?;
        cleanup?;
        Ok(())
    }

    async fn run_inbox(&mut self, store: &mut Store) -> Result<(), RunnerError> {
        loop {
            let report = self.step(store).await?;
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            if self.work.is_empty() && self.verifications.is_empty() && !report.did_something() {
                return Ok(());
            }
            if !report.did_something() {
                // Something is running: wait for it (or a short tick) instead of spinning.
                let mut wait = Duration::from_millis(500);
                if !self.conflict_scan_running
                    && !self.active.is_empty()
                    && let Some(tick) = self.conflict_scan_tick
                {
                    wait = wait.min(self.cfg.conflict_scan_every.saturating_sub(tick.elapsed()));
                }
                tokio::select! {
                    done = self.work.join_next(), if !self.work.is_empty() => {
                        if let Some(done) = done {
                            let mut report = StepReport::default();
                            self.finish(store, done, &mut report)?;
                        }
                    }
                    done = self.verifications.join_next(), if !self.verifications.is_empty() => {
                        if let Some(done) = done {
                            let mut report = StepReport::default();
                            self.finish(store, done, &mut report)?;
                        }
                    }
                    () = tokio::time::sleep(wait) => {}
                    () = self.cancel.cancelled() => {}
                }
            }
        }
    }

    /// One pass over the inbox. Never waits for a run to finish.
    pub async fn step(&mut self, store: &mut Store) -> Result<StepReport, RunnerError> {
        let mut report = StepReport::default();
        if !self.recovered_orchestrator_checkouts {
            self.orchestrator_checkouts
                .recover(&self.cfg.repo, store)
                .await?;
            self.recovered_orchestrator_checkouts = true;
        }
        if self.cancel.is_cancelled() {
            return Ok(report);
        }
        while let Some(done) = self.work.try_join_next() {
            self.finish(store, done, &mut report)?;
        }
        while let Some(done) = self.verifications.try_join_next() {
            self.finish(store, done, &mut report)?;
        }
        store.expire_rate_limits(Timestamp::now())?;
        self.release_locks(store)?;
        self.advance_best_groups(store, &mut report).await?;
        self.refresh_headroom();
        self.triage_new(store, &mut report).await?;
        self.plan_multi(store, &mut report).await?;
        self.start_ready(store, &mut report)?;
        self.start_retries(store, &mut report)?;
        self.verify_reviewed(store, &mut report)?;
        self.merge_approved(store)?;
        self.close_parents(store, &mut report)?;
        self.refresh_conflicts(store)?;
        Ok(report)
    }

    fn finish(
        &mut self,
        store: &mut Store,
        done: Result<Done, tokio::task::JoinError>,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        let done = match done {
            Ok(done) => done,
            Err(err) => {
                // A panicking run would be a bug; the task id is lost with it, so log it.
                store.add_event("error", None, None, &format!("a run stopped: {err}"))?;
                return Ok(());
            }
        };
        match done {
            Done::Run {
                task,
                agent,
                result,
            } => {
                self.active.remove(&task);
                self.approved.remove(&task);
                if let Some(n) = self.running.get_mut(&agent) {
                    *n = n.saturating_sub(1);
                }
                if let Err(err) = result {
                    store.finish_worker_attempt(task, RunOutcome::RunFailed)?;
                    fail_if_open(store, task, &format!("run could not be recorded: {err}"))?;
                }
                if store.best_candidate(task)?.is_none() {
                    self.send_back_if_retryable(store, task)?;
                }
                report.finished.push(task);
            }
            Done::Merge { task, result } => {
                self.active.remove(&task);
                self.approved.remove(&task);
                match result {
                    Err(MergeError::RebasedChecksFailed { reason, output }) => {
                        let result = rejected_check(reason, output);
                        if store.best_candidate(task)?.is_some() {
                            self.verified_candidate(store, task, result)?;
                        } else {
                            self.verified(store, task, result, report)?;
                        }
                    }
                    Err(err) => {
                        fail_if_open(store, task, &format!("merge could not be recorded: {err}"))?;
                    }
                    Ok(()) => {}
                }
                report.finished.push(task);
            }
            Done::Headroom {
                agent,
                headroom,
                quota,
            } => {
                if let Some(entry) = self.headroom.get_mut(&agent) {
                    entry.0 = headroom;
                }
                if let Some(snapshot) = quota.as_ref()
                    && let Err(err) = crate::usage::persist_provider_quota(
                        store,
                        &agent,
                        Timestamp::now(),
                        snapshot,
                    )
                {
                    store.add_event(
                        "warning",
                        None,
                        Some(&agent),
                        &format!("could not store quota snapshot: {err}"),
                    )?;
                }
            }
            Done::ConflictScan(result) => {
                self.conflict_scan_running = false;
                match result {
                    Ok(warnings) => {
                        self.conflict_scan_failed = false;
                        self.conflict_watch.record(store, &warnings)?;
                    }
                    Err(err) => self.log_conflict_scan_error(store, &err)?,
                }
            }
            Done::Verify {
                task,
                reviewer,
                result,
            } => {
                self.active.remove(&task);
                if let Some(reviewer) = reviewer
                    && let Some(n) = self.running.get_mut(&reviewer)
                {
                    *n = n.saturating_sub(1);
                }
                if store.best_candidate(task)?.is_some() {
                    self.verified_candidate(store, task, result)?;
                } else {
                    self.verified(store, task, result, report)?;
                }
                report.finished.push(task);
            }
        }
        Ok(())
    }

    fn verified(
        &mut self,
        store: &mut Store,
        task: TaskId,
        result: Verified,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        // The person may have moved the task while it was being verified.
        if !matches!(result, Verified::OrchestratorLimited { .. })
            && store.task(task)?.map(|t| t.state().clone()) != Some(TaskState::Reviewing)
        {
            return Ok(());
        }
        match result {
            Verified::Approved { note, head } => {
                store.finish_worker_attempt(task, RunOutcome::Passed)?;
                store.add_event("review", Some(task), None, &format!("approved: {note}"))?;
                self.approved.insert(task, head);
                report.approved.push(task);
            }
            Verified::Rejected {
                why,
                feedback,
                outcome,
            } => {
                store.finish_worker_attempt(task, outcome)?;
                let used = retries_used(store, task)?;
                if used < self.cfg.max_retries {
                    store.add_event(
                        "review",
                        Some(task),
                        None,
                        &format!(
                            "rejected: {why}; sending it back (retry {} of {})",
                            used + 1,
                            self.cfg.max_retries
                        ),
                    )?;
                    self.retries.insert(
                        task,
                        RetryFeedback {
                            reason: why,
                            feedback,
                        },
                    );
                } else {
                    store.set_task_output(task, &feedback)?;
                    let reason = format!(
                        "still failing after {used} retr{}: {why}",
                        if used == 1 { "y" } else { "ies" }
                    );
                    store.add_event("hold", Some(task), None, &reason)?;
                    store.transition_task(task, held(&reason))?;
                }
            }
            Verified::OrchestratorLimited { agent, reset_at } => log_rate_limit(
                store,
                task,
                &agent,
                reset_at,
                self.cfg.rate_limit_backoff,
                "review",
            )?,
            Verified::Hold(reason) => {
                store.finish_worker_attempt(task, RunOutcome::Held)?;
                store.add_event("safety", Some(task), None, &reason)?;
                store.transition_task(task, held(&reason))?;
            }
            Verified::Cancelled => {
                store.finish_worker_attempt(task, RunOutcome::Cancelled)?;
                let reason = "cancelled during verification";
                store.add_event("hold", Some(task), None, reason)?;
                store.transition_task(task, held(reason))?;
            }
            Verified::Error(err) => {
                store.finish_worker_attempt(task, RunOutcome::Held)?;
                let reason = format!("could not verify the run: {err}");
                store.add_event("hold", Some(task), None, &reason)?;
                store.transition_task(task, held(&reason))?;
            }
        }
        Ok(())
    }

    /// Ask each agent's CLI for its usage headroom when the last answer is older than
    /// [`HEADROOM_REFRESH`]. Runs in the background; the scheduler uses the last answer.
    fn refresh_headroom(&mut self) {
        let now = std::time::Instant::now();
        for agent in &self.agents {
            let due = self
                .headroom
                .get(&agent.id)
                .is_none_or(|(_, asked)| now.duration_since(*asked) >= HEADROOM_REFRESH);
            if !due {
                continue;
            }
            let known = self.headroom.get(&agent.id).and_then(|(h, _)| *h);
            self.headroom.insert(agent.id.clone(), (known, now));
            let agent = agent.clone();
            let cancel = self.cancel.clone();
            self.work.spawn(async move {
                let quota = swarm_providers::driver::check_quota(
                    agent.provider.as_ref(),
                    &agent.context,
                    HEADROOM_TIMEOUT,
                    cancel,
                )
                .await
                .ok()
                .flatten();
                let headroom = quota.as_ref().map(|q| q.headroom_permille);
                Done::Headroom {
                    agent: agent.id,
                    headroom,
                    quota,
                }
            });
        }
    }

    fn refresh_conflicts(&mut self, store: &Store) -> Result<(), StoreError> {
        let Some(tick) = self.conflict_scan_tick else {
            return Ok(());
        };
        if self.conflict_scan_running || self.cancel.is_cancelled() {
            return Ok(());
        }
        let due = tick.elapsed() >= self.cfg.conflict_scan_every;
        if due {
            self.conflict_scan_tick = Some(Instant::now());
        } else if !self.conflict_watch.has_warnings() {
            return Ok(());
        }

        match conflicts::active_runs(store) {
            // Clear the last warnings even if all work ends before the next timer tick.
            Ok(runs) if runs.is_empty() => self.conflict_watch.record(store, &[])?,
            Ok(runs) if due => {
                let repo = self.cfg.repo.clone();
                let target = self.cfg.target.clone();
                self.conflict_scan_running = true;
                self.work.spawn(async move {
                    let result = conflicts::scan_runs(&runs, &repo, &target)
                        .await
                        .map_err(ConflictScanError::from);
                    Done::ConflictScan(result)
                });
            }
            Ok(_) => {}
            Err(err) => self.log_conflict_scan_error(store, &err.into())?,
        }
        Ok(())
    }

    fn log_conflict_scan_error(
        &mut self,
        store: &Store,
        err: &ConflictScanError,
    ) -> Result<(), StoreError> {
        if matches!(err, ConflictScanError::Git(GitError::MergeTreeVersion(_))) {
            self.conflict_scan_tick = None;
            store.add_event(
                "warning",
                None,
                None,
                &format!("conflict scans disabled: {err}"),
            )?;
        } else if !self.conflict_scan_failed {
            store.add_event(
                "warning",
                None,
                None,
                &format!("conflict scan failed: {err}"),
            )?;
            self.conflict_scan_failed = true;
        }
        Ok(())
    }

    /// A run that failed, or changed files it does not own, goes back to its agent (with the
    /// failure output or the stray files) while retries are left; otherwise it stays held.
    fn send_back_if_retryable(
        &mut self,
        store: &mut Store,
        task: TaskId,
    ) -> Result<(), RunnerError> {
        let Some(record) = store.task(task)? else {
            return Ok(());
        };
        let TaskState::Held { reason } = record.state() else {
            return Ok(());
        };
        let last = store.events_for_task(task)?.into_iter().rev().find(|e| {
            matches!(
                e.kind.as_str(),
                "run_failed" | "ownership" | "retry" | "dispatch"
            )
        });
        let feedback = match last.as_ref().map(|e| e.kind.as_str()) {
            Some("run_failed") => match store.task_output(task)? {
                Some(output) if !output.trim().is_empty() => {
                    format!("{reason}\n\nThe end of your output:\n{output}")
                }
                _ => reason.clone(),
            },
            Some("ownership") => format!(
                "{reason}\n\nRevert your changes to those files (restore them exactly as they \
                 were) and keep only the changes inside the paths you own."
            ),
            _ => return Ok(()),
        };
        let used = retries_used(store, task)?;
        if used >= self.cfg.max_retries {
            store.add_event(
                "hold",
                Some(task),
                None,
                &format!("no retries left ({used} used); waiting for you"),
            )?;
            return Ok(());
        }
        store.add_event(
            "hold",
            Some(task),
            None,
            &format!(
                "sending it back (retry {} of {})",
                used + 1,
                self.cfg.max_retries
            ),
        )?;
        self.retries.insert(
            task,
            RetryFeedback {
                reason: reason.clone(),
                feedback,
            },
        );
        Ok(())
    }

    /// Drop the locks of tasks that no longer run or wait to merge.
    fn release_locks(&mut self, store: &Store) -> Result<(), RunnerError> {
        let mut done = Vec::new();
        for id in self.held.keys() {
            if self.active.contains(id) || self.retries.contains_key(id) {
                continue;
            }
            let state = store.task(*id)?.map(|t| t.state().clone());
            if matches!(state, Some(TaskState::Held { .. })) && store.is_best_group(*id)? {
                continue;
            }
            if !matches!(state, Some(TaskState::Running | TaskState::Reviewing)) {
                done.push(*id);
            }
        }
        for id in done {
            self.held.remove(&id);
            if store.is_best_group(id)? {
                store.add_event("best_of", Some(id), None, "released candidate group locks")?;
            }
            self.approved.remove(&id);
            self.retries.remove(&id);
        }
        Ok(())
    }

    fn agent(&self, id: &AgentId) -> Option<&RunnerAgent> {
        self.agents.iter().find(|a| &a.id == id)
    }

    fn orchestrator_agent(&self) -> Option<&RunnerAgent> {
        self.orchestrator.as_ref().and_then(|id| self.agent(id))
    }

    async fn triage_new(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        for task in store.tasks()? {
            if task.state() != &TaskState::Queued
                || store.best_candidate(task.id)?.is_some()
                || store.task_parent(task.id)?.is_some()
                || store.task_triage(task.id)?.is_some()
            {
                continue;
            }
            let overrides = overrides_of(&task.prompt);
            let (kind, tier, how) = match (overrides.triage, self.orchestrator_agent()) {
                (Some(triage), _) => (triage, overrides.tier.unwrap_or_default(), "user override"),
                (None, _) if overrides.best_of.is_some() => (
                    Triage::Simple,
                    overrides.tier.unwrap_or_default(),
                    "best-of override",
                ),
                (None, None) => (
                    Triage::Simple,
                    overrides.tier.unwrap_or_default(),
                    "no orchestrator, so simple",
                ),
                (None, Some(agent)) => {
                    if store.rate_limit(&agent.id, Timestamp::now())?.is_some() {
                        tracing_skip(store, task.id, "triage waits for the orchestrator")?;
                        continue;
                    }
                    let o = cli(
                        agent,
                        &self.cfg,
                        &self.orchestrator_checkouts,
                        task.id,
                        self.cancel.clone(),
                    );
                    let outcome = orchestrator::triage(&o, &task.prompt).await;
                    if o.had_success() {
                        store.reset_rate_limit_streak(&agent.id)?;
                    }
                    match outcome {
                        Ok(decision) => (decision.triage, decision.tier, "orchestrator"),
                        Err(OrchestratorError::RateLimited { reset_at }) => {
                            log_rate_limit(
                                store,
                                task.id,
                                &agent.id,
                                reset_at,
                                self.cfg.rate_limit_backoff,
                                "triage",
                            )?;
                            continue;
                        }
                        Err(err) => {
                            store.add_event(
                                "triage",
                                Some(task.id),
                                Some(&agent.id),
                                &format!("triage failed ({err}); treated as simple"),
                            )?;
                            (
                                Triage::Simple,
                                overrides.tier.unwrap_or_default(),
                                "fallback",
                            )
                        }
                    }
                }
            };
            let stored = match kind {
                Triage::Simple => TriageKind::Simple,
                Triage::Multi => TriageKind::Multi,
            };
            let reason = heavy_rule(&self.cfg.profile, overrides, &[]);
            let tier = if reason.is_some() {
                EffortTier::Heavy
            } else {
                tier
            };
            let reason = reason.map_or_else(String::new, |rule| format!("; {rule}"));
            store.set_task_triage(task.id, stored, tier)?;
            store.add_event(
                "triage",
                Some(task.id),
                self.orchestrator.as_ref(),
                &format!("{}, {tier} ({how}{reason})", stored.as_str()),
            )?;
            report.triaged.push(task.id);
        }
        Ok(())
    }

    fn select_legacy_tier(
        &self,
        store: &Store,
        task: TaskId,
        overrides: Overrides<'_>,
        owns: &[String],
    ) -> Result<(), StoreError> {
        if store.selected_task_tier(task)?.is_some() {
            return Ok(());
        }
        let reason = heavy_rule(&self.cfg.profile, overrides, owns);
        let tier = if reason.is_some() {
            EffortTier::Heavy
        } else {
            overrides.tier.unwrap_or_default()
        };
        store.set_task_tier(task, tier)?;
        let reason = reason.map_or_else(String::new, |rule| format!("; {rule}"));
        store.add_event(
            "effort",
            Some(task),
            None,
            &format!("{tier} (existing task{reason})"),
        )?;
        Ok(())
    }

    async fn plan_multi(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        for task in store.tasks()? {
            if task.state() != &TaskState::Queued
                || store.task_triage(task.id)? != Some(TriageKind::Multi)
                || !store.children(task.id)?.is_empty()
            {
                continue;
            }
            let Some(agent) = self.orchestrator_agent().cloned() else {
                store.transition_task(
                    task.id,
                    failed("a plan was asked for, but no orchestrator agent is set"),
                )?;
                continue;
            };
            if store.rate_limit(&agent.id, Timestamp::now())?.is_some() {
                tracing_skip(store, task.id, "planning waits for the orchestrator")?;
                continue;
            }
            let overrides = overrides_of(&task.prompt);
            self.select_legacy_tier(store, task.id, overrides, &[])?;
            let checks = self
                .cfg
                .profile
                .checks()
                .iter()
                .map(|c| {
                    std::iter::once(c.program.as_str())
                        .chain(c.args.iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect();
            let input = PlanInput {
                task: overrides.rest,
                profile_name: self.cfg.profile.name(),
                checks,
            };
            let o = cli(
                &agent,
                &self.cfg,
                &self.orchestrator_checkouts,
                task.id,
                self.cancel.clone(),
            );
            let outcome = orchestrator::plan(&o, &input).await;
            if o.had_success() {
                store.reset_rate_limit_streak(&agent.id)?;
            }
            match outcome {
                Ok(outcome) => {
                    let parent_tier = store.task_tier(task.id)?;
                    let mut heavy_paths = Vec::with_capacity(outcome.plan.subtasks.len());
                    let ids = store.add_subtasks_with_tiers(task.id, &outcome.plan, |subtask| {
                        let path = self.cfg.profile.heavy_path(&subtask.owns);
                        heavy_paths.push(path);
                        path.map_or(parent_tier, |_| EffortTier::Heavy)
                    })?;
                    store.transition_task(task.id, TaskState::Running)?;
                    for (id, path) in ids.iter().zip(heavy_paths) {
                        if let Some(path) = path {
                            let override_note = light_override_note(overrides);
                            store.add_event(
                                "effort",
                                Some(*id),
                                Some(&agent.id),
                                &format!("heavy (profile path {path:?}{override_note})"),
                            )?;
                        }
                    }
                    let list = ids.iter().map(ToString::to_string).collect::<Vec<_>>();
                    store.add_event(
                        "plan",
                        Some(task.id),
                        Some(&agent.id),
                        &format!(
                            "{} subtask(s): {} (answer {} of 2)",
                            ids.len(),
                            list.join(", "),
                            outcome.attempts
                        ),
                    )?;
                    report.planned.push(task.id);
                }
                Err(OrchestratorError::RateLimited { reset_at }) => {
                    log_rate_limit(
                        store,
                        task.id,
                        &agent.id,
                        reset_at,
                        self.cfg.rate_limit_backoff,
                        "planning",
                    )?;
                }
                Err(err) => {
                    store.add_event("plan", Some(task.id), Some(&agent.id), &err.to_string())?;
                    store.transition_task(task.id, failed(&format!("planning failed: {err}")))?;
                }
            }
        }
        Ok(())
    }

    fn start_ready(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        let tasks = store.tasks()?;
        let mut ready = Vec::new();
        let mut specs: HashMap<TaskId, SubtaskSpec> = HashMap::new();
        for task in &tasks {
            if task.state() != &TaskState::Queued
                || self.held.contains_key(&task.id)
                || store.best_candidate(task.id)?.is_some()
            {
                continue;
            }
            match store.subtask_spec(task.id)? {
                Some(spec) => {
                    if !spec
                        .depends_on
                        .iter()
                        .all(|dep| state_of(&tasks, *dep) == Some(&TaskState::Merged))
                    {
                        continue;
                    }
                    let preferred = spec
                        .preferred_agent
                        .as_deref()
                        .and_then(|name| AgentId::new(name).ok());
                    ready.push(ReadyTask {
                        task: task.id,
                        task_type: task_type_of(&spec.owns),
                        owns: spec.owns.clone(),
                        resources: spec.resources.clone(),
                        preferred_agent: preferred,
                    });
                    specs.insert(task.id, spec);
                }
                None => {
                    if store.task_triage(task.id)? != Some(TriageKind::Simple) {
                        continue;
                    }
                    ready.push(ReadyTask {
                        task: task.id,
                        task_type: task_type_of(&[]),
                        owns: Vec::new(),
                        resources: self.cfg.profile.resources().to_vec(),
                        preferred_agent: None,
                    });
                }
            }
        }
        if ready.is_empty() {
            return Ok(());
        }

        let now = Timestamp::now();
        // Routing by results (M12.3): pass rates over the last 30 days, per agent and task type.
        let since = Timestamp(now.0.saturating_sub(PASS_RATE_WINDOW_MS));
        let mut rates: HashMap<AgentId, HashMap<String, PassRate>> = HashMap::new();
        for rate in store.pass_rates(since)? {
            rates
                .entry(rate.agent.clone())
                .or_default()
                .insert(rate.task_type.clone(), rate);
        }
        let mut slots = Vec::with_capacity(self.agents.len());
        for agent in &self.agents {
            let state = match store.rate_limit(&agent.id, now)? {
                Some(limit) => AgentState::RateLimited { until: limit.until },
                None => AgentState::Idle,
            };
            slots.push(AgentSlot {
                id: agent.id.clone(),
                state,
                running_count: self.running.get(&agent.id).copied().unwrap_or(0),
                concurrency_cap: agent.concurrency_cap.max(1),
                headroom: self.headroom.get(&agent.id).and_then(|(h, _)| *h),
                pass_rates: rates.remove(&agent.id).unwrap_or_default(),
            });
        }
        let providers = self
            .agents
            .iter()
            .map(|agent| (agent.id.clone(), agent.provider.kind()))
            .collect();
        for mut ready in ready {
            let Some(task) = tasks.iter().find(|task| task.id == ready.task) else {
                continue;
            };
            let spec = specs.get(&task.id);
            let parent = spec
                .map(|spec| store.task(spec.parent))
                .transpose()?
                .flatten();
            let overrides = overrides_of(parent.as_ref().unwrap_or(task).prompt.as_str());
            let mut group_active = false;
            let mut simple_active = false;
            for id in self.held.keys() {
                let best_group = store.is_best_group(*id)?;
                group_active |= best_group;
                simple_active |= !best_group && store.subtask_spec(*id)?.is_none();
            }
            if (spec.is_none() && group_active) || (overrides.best_of.is_some() && simple_active) {
                tracing_skip(
                    store,
                    task.id,
                    "best-of scheduling waits for tasks without explicit path ownership",
                )?;
                continue;
            }
            if store.selected_task_tier(task.id)?.is_none() {
                self.select_legacy_tier(store, task.id, overrides, &ready.owns)?;
            }
            if let Some(count) = overrides.best_of {
                let selected = best_agents(&ready, &slots, &providers, count, now);
                if selected.len() != count {
                    tracing_skip(
                        store,
                        task.id,
                        &format!("best-of waits for {count} distinct idle agents"),
                    )?;
                    continue;
                }
                let agents: Vec<_> = selected
                    .iter()
                    .filter_map(|id| self.agent(id).cloned())
                    .collect();
                let Some(prompt_agent) = agents
                    .iter()
                    .min_by_key(|agent| agent.provider.allows_shell_commands())
                else {
                    continue;
                };
                let job = job_for(
                    task,
                    spec,
                    prompt_agent.provider.as_ref(),
                    &self.cfg.profile,
                )
                    .map_err(|err| StoreError::InvalidValue(err.to_string()))?;
                if spec.is_none() {
                    ready.owns.push("**".into());
                } else {
                    ready
                        .resources
                        .extend_from_slice(self.cfg.profile.resources());
                }
                let lock =
                    match self
                        .locks
                        .try_acquire(task.id.to_string(), &ready.owns, &ready.resources)
                    {
                        Ok(lock) => lock,
                        Err(err) => {
                            tracing_skip(store, task.id, &err.to_string())?;
                            continue;
                        }
                    };
                let candidates = store.start_best_group(task.id, count)?;
                self.held.insert(task.id, lock);
                store.add_event(
                    "best_of",
                    Some(task.id),
                    None,
                    "acquired candidate group locks",
                )?;
                for (candidate, agent) in candidates.into_iter().zip(agents) {
                    store.add_event(
                        "best_of",
                        Some(task.id),
                        Some(&agent.id),
                        &format!("assigned candidate {candidate}"),
                    )?;
                    let mut job = job.clone();
                    job.task = candidate;
                    reserve_slot(&mut slots, &agent.id);
                    self.spawn_worker(agent, job, report);
                }
                continue;
            }

            let picked = pick(std::slice::from_ref(&ready), &slots, &mut self.locks, now);
            for skipped in picked.skipped {
                tracing_skip(store, skipped.task, &skipped.reason.to_string())?;
            }
            for assignment in picked.assigned {
                let Some(agent) = self.agent(&assignment.agent).cloned() else {
                    continue;
                };
                let job = match job_for(task, spec, agent.provider.as_ref(), &self.cfg.profile) {
                    Ok(job) => job,
                    Err(err) => {
                        store.transition_task(task.id, failed(&format!("prompt: {err}")))?;
                        continue;
                    }
                };
                self.held.insert(task.id, assignment.lock);
                reserve_slot(&mut slots, &agent.id);
                self.spawn_worker(agent, job, report);
            }
        }
        Ok(())
    }

    fn spawn_worker(&mut self, agent: RunnerAgent, job: Job, report: &mut StepReport) {
        self.active.insert(job.task);
        *self.running.entry(agent.id.clone()).or_insert(0) += 1;
        report.started.push(job.task);
        let db = self.cfg.db.clone();
        let repo = self.cfg.repo.clone();
        let settings = self.worker_settings();
        let worktrees = Arc::clone(&self.worktrees);
        let cancel = self.cancel.clone();
        // Each run owns a database connection across awaits on its own blocking thread.
        self.work.spawn_blocking(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(run_job(
                    &db, &agent, &worktrees, &repo, &job, settings, cancel,
                )),
                Err(err) => Err(format!("could not start a runtime for the run: {err}")),
            };
            Done::Run {
                task: job.task,
                agent: agent.id.clone(),
                result,
            }
        });
    }

    /// Send rejected runs back to the agent that made them, when it is free.
    fn start_retries(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        let now = Timestamp::now();
        let waiting: Vec<_> = self
            .retries
            .iter()
            .map(|(id, feedback)| (*id, feedback.clone()))
            .collect();
        for (id, feedback) in waiting {
            let Some(run) = store.task_run(id)? else {
                self.retries.remove(&id);
                store.transition_task(id, held("retry: the run's worktree is not recorded"))?;
                continue;
            };
            let Some(agent) = self.agent(&run.agent).cloned() else {
                self.retries.remove(&id);
                let reason = format!("retry: agent {} is not available", run.agent);
                store.add_event("hold", Some(id), None, &reason)?;
                store.transition_task(id, held(&reason))?;
                continue;
            };
            let busy = self.running.get(&agent.id).copied().unwrap_or(0);
            if busy >= agent.concurrency_cap.max(1) || store.rate_limit(&agent.id, now)?.is_some() {
                tracing_skip(store, id, &format!("retry waits for {}", agent.id))?;
                continue;
            }
            let Some(task) = store.task(id)? else {
                self.retries.remove(&id);
                continue;
            };
            let spec = store.subtask_spec(id)?;
            let first = match job_for(
                &task,
                spec.as_ref(),
                agent.provider.as_ref(),
                &self.cfg.profile,
            ) {
                Ok(job) => job,
                Err(err) => {
                    self.retries.remove(&id);
                    store.transition_task(id, failed(&format!("prompt: {err}")))?;
                    continue;
                }
            };
            let retry = match render_retry(&RetryInput {
                feedback: &feedback.feedback,
            }) {
                Ok(text) => text,
                Err(err) => {
                    self.retries.remove(&id);
                    store.transition_task(id, failed(&format!("prompt: {err}")))?;
                    continue;
                }
            };
            // Without a session the agent has forgotten the task, so tell it again.
            let prompt = if run.session_id.is_some() {
                retry
            } else {
                format!("{}\n\n{retry}", first.prompt)
            };
            let job = RetryJob {
                task: id,
                prompt,
                owns: first.owns,
                attempt: retries_used(store, id)?.saturating_add(1),
                reason: clip(&feedback.reason),
            };
            self.retries.remove(&id);
            self.active.insert(id);
            *self.running.entry(agent.id.clone()).or_insert(0) += 1;
            report.retried.push(id);
            let db = self.cfg.db.clone();
            let repo = self.cfg.repo.clone();
            let settings = self.worker_settings();
            let worktrees = Arc::clone(&self.worktrees);
            let cancel = self.cancel.clone();
            self.work.spawn_blocking(move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(async {
                        let mut store = Store::open(&db).map_err(|e| e.to_string())?;
                        let idle = IdleAgent {
                            id: &agent.id,
                            provider: agent.provider.as_ref(),
                            context: &agent.context,
                        };
                        retry_with_settings(
                            &mut store, &idle, &worktrees, &repo, &job, settings, cancel,
                        )
                        .await
                        .map(drop)
                        .map_err(|e: EngineError| e.to_string())
                    }),
                    Err(err) => Err(format!("could not start a runtime for the run: {err}")),
                };
                Done::Run {
                    task: id,
                    agent: agent.id.clone(),
                    result,
                }
            });
        }
        Ok(())
    }

    fn worker_settings(&self) -> RunSettings {
        RunSettings {
            timeout: self.cfg.run_timeout,
            backoff: self.cfg.rate_limit_backoff,
        }
    }

    fn has_capacity(&self, agent: &RunnerAgent) -> bool {
        self.running.get(&agent.id).copied().unwrap_or(0) < agent.concurrency_cap.max(1)
    }

    fn cross_model_candidates(
        &self,
        store: &Store,
        worker: &AgentId,
        now: Timestamp,
    ) -> Result<Vec<&RunnerAgent>, StoreError> {
        let worker_kind = match self.agent(worker) {
            Some(agent) => Some(agent.provider.kind()),
            None => store.agent(worker)?.map(|agent| agent.provider),
        };
        let mut candidates = Vec::new();
        for agent in &self.agents {
            if &agent.id != worker
                && worker_kind.is_some_and(|kind| kind != agent.provider.kind())
                && store.rate_limit(&agent.id, now)?.is_none()
            {
                candidates.push(agent);
            }
        }
        Ok(candidates)
    }

    /// Verify finished runs: checks in the worktree, then the orchestrator's review for
    /// planned subtasks. A simple task in a profile without checks is approved at once.
    fn verify_reviewed(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        let now = Timestamp::now();
        for task in store.tasks()? {
            if store.best_candidate(task.id)?.is_some()
                || task.state() != &TaskState::Reviewing
                || self.active.contains(&task.id)
                || self.approved.contains_key(&task.id)
                || self.retries.contains_key(&task.id)
            {
                continue;
            }
            let Some(run) = store.task_run(task.id)? else {
                continue; // a planned task closing, never merged itself
            };
            let spec = store.subtask_spec(task.id)?;
            let task_type = spec
                .as_ref()
                .map_or_else(|| task_type_of(&[]), |spec| task_type_of(&spec.owns));
            let verify_steps = self.cfg.profile.verify_steps_for(&task_type);
            let has_verify = self.cfg.profile.has_verify_config();
            let review_step = verify_steps.contains(&VerifyStep::Review);
            // Legacy (no [verify]): planned subtasks always get review. With [verify], review
            // only runs when the step list includes it.
            let planned_needs_review = spec.is_some() && (!has_verify || review_step);
            let simple_pipeline_review = has_verify && review_step;
            let cross_model = planned_needs_review
                && spec.as_ref().is_some_and(|spec| {
                    self.cfg
                        .profile
                        .cross_model_review(&task_type_of(&spec.owns))
                });
            let mut fallback = false;
            let mut orchestrator = self.orchestrator_agent();
            if cross_model {
                let candidates = self.cross_model_candidates(store, &run.agent, now)?;
                if candidates.is_empty() {
                    fallback = true;
                    orchestrator = orchestrator.filter(|agent| agent.id != run.agent);
                } else {
                    orchestrator = candidates
                        .into_iter()
                        .filter(|agent| self.has_capacity(agent))
                        .max_by_key(|agent| self.headroom.get(&agent.id).and_then(|(h, _)| *h));
                    if orchestrator.is_none() {
                        tracing_skip(store, task.id, "cross-model review waits for a free agent")?;
                        continue;
                    }
                }
            }
            let orchestrator = match orchestrator {
                Some(agent)
                    if store.rate_limit(&agent.id, now)?.is_some() || !self.has_capacity(agent) =>
                {
                    if planned_needs_review || simple_pipeline_review {
                        tracing_skip(store, task.id, "review waits for the orchestrator")?;
                        continue;
                    }
                    None
                }
                other => other.cloned(),
            };
            if fallback {
                store.add_event(
                    "review",
                    Some(task.id),
                    orchestrator.as_ref().map(|agent| &agent.id),
                    "cross-model review unavailable: no logged-in agent with a different provider",
                )?;
            }
            if (planned_needs_review || simple_pipeline_review) && orchestrator.is_none() {
                self.verified(
                    store,
                    task.id,
                    Verified::Hold(if planned_needs_review {
                        "no eligible orchestrator is available to review this subtask".into()
                    } else {
                        "no eligible orchestrator is available to run required review".into()
                    }),
                    report,
                )?;
                report.finished.push(task.id);
                continue;
            }
            // A result the person accepted is not stopped by the safety net again.
            let accepted = store
                .events_for_task(task.id)?
                .iter()
                .rev()
                .find(|e| matches!(e.kind.as_str(), "accept" | "dispatch" | "retry"))
                .is_some_and(|e| e.kind == "accept");
            let (reviewer, acceptance, safety) = match spec {
                Some(spec) => (
                    if planned_needs_review {
                        orchestrator
                    } else {
                        None
                    },
                    if planned_needs_review {
                        spec.acceptance
                    } else {
                        Vec::new()
                    },
                    None,
                ),
                None if accepted => (None, Vec::new(), None),
                // Simple tasks get no review, only the safety net: a run that strays into
                // another task's locked files, or changes more files than a simple task should,
                // does not merge on its own. A [verify] profile that lists review is the
                // exception and reviews every simple task.
                None => (
                    if simple_pipeline_review {
                        orchestrator.clone()
                    } else {
                        None
                    },
                    if simple_pipeline_review {
                        vec![
                            format!(
                                "The change does what was asked: {}",
                                overrides_of(&task.prompt).rest
                            ),
                            "The diff is focused and avoids unrelated edits".to_owned(),
                        ]
                    } else {
                        Vec::new()
                    },
                    Some(Safety {
                        limit: self.cfg.simple_file_limit,
                        locks: self.locks.clone(),
                        owner: task.id.to_string(),
                        reviewer: orchestrator,
                        task: overrides_of(&task.prompt).rest.to_owned(),
                    }),
                ),
            };
            if reviewer.is_none() && safety.is_none() && self.cfg.profile.checks().is_empty() {
                store.add_event(
                    "review",
                    Some(task.id),
                    None,
                    "approved: no checks, and no orchestrator to review",
                )?;
                store.finish_worker_attempt(task.id, RunOutcome::Passed)?;
                self.approved.insert(task.id, None);
                report.approved.push(task.id);
                continue;
            }
            let reviewer_id = reviewer.as_ref().map(|agent| agent.id.clone());
            if let Some(agent) = &reviewer_id {
                let running = self.running.entry(agent.clone()).or_default();
                *running = running.saturating_add(1);
            }
            self.active.insert(task.id);
            let id = task.id;
            let job = VerifyJob {
                cfg: self.cfg.clone(),
                orchestrator_checkouts: Arc::clone(&self.orchestrator_checkouts),
                task: id,
                worktree: run.worktree,
                reviewer,
                acceptance,
                safety,
                verify_configured: self.cfg.profile.has_verify_config(),
                verify_steps,
                task_type,
                bug_mode: overrides_of(&task.prompt).bug,
                cancel: self.cancel.clone(),
            };
            self.verifications.spawn(async move {
                let result = verify(job).await;
                Done::Verify {
                    task: id,
                    reviewer: reviewer_id,
                    result,
                }
            });
        }
        Ok(())
    }

    fn merge_approved(&mut self, store: &mut Store) -> Result<(), RunnerError> {
        for task in store.tasks()? {
            // A planned task waits in `running` while its subtasks work; it never merges itself.
            if task.state() != &TaskState::Reviewing
                || !self.approved.contains_key(&task.id)
                || self.active.contains(&task.id)
                || store.task_run(task.id)?.is_none()
            {
                continue;
            }
            self.active.insert(task.id);
            let checked_head = self.approved.get(&task.id).cloned().flatten();
            let db = self.cfg.db.clone();
            let queue = Arc::clone(&self.queue);
            let profile = self.cfg.profile.clone();
            let worktrees = Arc::clone(&self.worktrees);
            let cancel = self.cancel.clone();
            let id = task.id;
            self.work.spawn(async move {
                let result = async {
                    let mut store = Store::open(&db)?;
                    queue
                        .merge_checked(
                            &mut store,
                            id,
                            &profile,
                            &worktrees,
                            checked_head.as_deref(),
                            cancel,
                        )
                        .await
                        .map(drop)
                }
                .await;
                Done::Merge { task: id, result }
            });
        }
        Ok(())
    }

    fn close_parents(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        let tasks = store.tasks()?;
        for parent in tasks.iter().filter(|t| t.state() == &TaskState::Running) {
            let children = store.children(parent.id)?;
            if children.is_empty() {
                continue;
            }
            let states: Vec<(TaskId, &TaskState)> = children
                .iter()
                .filter_map(|id| state_of(&tasks, *id).map(|s| (*id, s)))
                .collect();
            if states.iter().all(|(_, s)| **s == TaskState::Merged) {
                store.transition_task(parent.id, TaskState::Reviewing)?;
                store.transition_task(parent.id, TaskState::Merged)?;
                store.add_event(
                    "plan",
                    Some(parent.id),
                    None,
                    &format!("all {} subtask(s) merged", states.len()),
                )?;
                report.closed.push(parent.id);
            } else if let Some((id, state)) = states
                .iter()
                // A held subtask waiting for its retry is not stuck, nor is one whose run has
                // not been collected yet (it may be about to go back to its agent).
                .find(|(id, s)| {
                    matches!(s, TaskState::Failed { .. } | TaskState::Held { .. })
                        && !self.retries.contains_key(id)
                        && !self.active.contains(id)
                })
            {
                let reason = format!(
                    "subtask {id} is {}: {}",
                    state.name(),
                    state.reason().unwrap_or("")
                );
                store.add_event("hold", Some(parent.id), None, &reason)?;
                store.transition_task(parent.id, held(&reason))?;
                report.closed.push(parent.id);
            }
        }
        Ok(())
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Keep running reviews alive long enough to stop their provider and release the lease.
        self.verifications.detach_all();
    }
}

fn cli<'a>(
    agent: &'a RunnerAgent,
    cfg: &'a RunnerConfig,
    pool: &'a OrchestratorCheckouts,
    task: TaskId,
    cancel: CancellationToken,
) -> CliOrchestrator<'a> {
    CliOrchestrator::new(
        agent.provider.as_ref(),
        &agent.context,
        OrchestratorCheckout {
            pool,
            repo: &cfg.repo,
            target: &cfg.target,
            timeout: cfg.orchestrator_timeout,
            task,
            agent: &agent.id,
        },
        cancel,
    )
}

fn heavy_rule(
    profile: &ProjectProfile,
    overrides: Overrides<'_>,
    owns: &[String],
) -> Option<String> {
    let reason = profile
        .heavy_keyword(overrides.rest)
        .map(|keyword| format!("profile keyword {keyword:?}"))
        .or_else(|| {
            profile
                .heavy_path(owns)
                .map(|path| format!("profile path {path:?}"))
        })?;
    Some(format!("{reason}{}", light_override_note(overrides)))
}

fn light_override_note(overrides: Overrides<'_>) -> &'static str {
    if overrides.tier == Some(EffortTier::Light) {
        "; overrides !light"
    } else {
        ""
    }
}

/// The prompt and owned paths for one run.
fn reserve_slot(slots: &mut [AgentSlot], agent: &AgentId) {
    if let Some(slot) = slots.iter_mut().find(|slot| &slot.id == agent) {
        slot.running_count = slot.running_count.saturating_add(1);
    }
}

fn job_for(
    task: &TaskRecord,
    spec: Option<&SubtaskSpec>,
    provider: &dyn Provider,
    profile: &ProjectProfile,
) -> Result<Job, PromptError> {
    let Some(spec) = spec else {
        let parsed = overrides_of(&task.prompt);
        let prompt = if parsed.rest.is_empty() {
            &task.prompt
        } else {
            parsed.rest
        };
        let prompt = if parsed.bug {
            let tests = profile
                .bug_test_locations()
                .into_iter()
                .map(|line| format!("- {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "{prompt}\n\nBug task requirements:\n- First add or update a regression test under these profile test locations:\n{tests}\n- The test must fail before the fix and pass after.\n- Then implement the fix."
            )
        } else {
            prompt.to_owned()
        };
        return Ok(Job {
            task: task.id,
            prompt,
            owns: Vec::new(),
            hold_failed_run: true,
        });
    };
    let subtask = Subtask {
        id: spec.key.clone(),
        title: spec.title.clone(),
        prompt: task.prompt.clone(),
        owns: spec.owns.clone(),
        reads: spec.reads.clone(),
        resources: spec.resources.clone(),
        depends_on: Vec::new(),
        preferred_agent: spec.preferred_agent.clone(),
        acceptance: spec.acceptance.clone(),
    };
    let worker = WorkerInput {
        subtask: &subtask,
        attempt: 1,
        shell_commands: provider.allows_shell_commands(),
    };
    let test_locations = profile.bug_test_locations();
    let prompt = if overrides_of(&task.prompt).bug {
        render_worker_bug(&BugWorkerInput {
            worker,
            test_locations: &test_locations,
        })?
    } else {
        render_worker(&worker)?
    };
    Ok(Job {
        task: task.id,
        prompt,
        owns: spec.owns.clone(),
        hold_failed_run: true,
    })
}

async fn run_job(
    db: &std::path::Path,
    agent: &RunnerAgent,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    job: &Job,
    settings: RunSettings,
    cancel: CancellationToken,
) -> Result<(), String> {
    let mut store = Store::open(db).map_err(|e| e.to_string())?;
    let idle = IdleAgent {
        id: &agent.id,
        provider: agent.provider.as_ref(),
        context: &agent.context,
    };
    dispatch_with_settings(&mut store, &idle, worktrees, repo, job, settings, cancel)
        .await
        .map(drop)
        .map_err(|e: EngineError| e.to_string())
}

/// The safety net for a simple task (M4.7).
struct Safety {
    /// Most files a simple task may change before it needs a review.
    limit: usize,
    /// The runner's locks, to find files another running task owns.
    locks: swarm_locks::LockManager,
    /// This task's lock owner name (its own locks never count).
    owner: String,
    /// Reviews an oversized change, when there is a free orchestrator.
    reviewer: Option<RunnerAgent>,
    /// What the person asked for (the review's yardstick).
    task: String,
}

/// Everything one verification needs, owned so it can run on its own tokio task.
struct VerifyJob {
    cfg: RunnerConfig,
    orchestrator_checkouts: Arc<OrchestratorCheckouts>,
    task: TaskId,
    worktree: PathBuf,
    reviewer: Option<RunnerAgent>,
    acceptance: Vec<String>,
    safety: Option<Safety>,
    verify_configured: bool,
    verify_steps: Vec<VerifyStep>,
    task_type: String,
    bug_mode: bool,
    cancel: CancellationToken,
}

/// The safety net, then checks in the worktree, then (with a reviewer) the orchestrator's
/// review of the diff.
async fn verify(job: VerifyJob) -> Verified {
    let VerifyJob {
        cfg,
        orchestrator_checkouts,
        task,
        worktree,
        mut reviewer,
        mut acceptance,
        safety,
        verify_configured,
        verify_steps,
        task_type,
        bug_mode,
        cancel,
    } = job;
    let mut oversized = None;
    if let Some(safety) = safety {
        let paths = match branch_changed_paths(&worktree, &cfg.target).await {
            Ok(paths) => paths,
            Err(err) => return Verified::Error(format!("changed files: {err}")),
        };
        let locked: Vec<String> = paths
            .iter()
            .filter_map(|path| {
                safety
                    .locks
                    .owner_of_path(path)
                    .filter(|owner| owner != &safety.owner)
                    .map(|owner| format!("{path} (owned by {owner})"))
            })
            .collect();
        if !locked.is_empty() {
            return Verified::Hold(format!(
                "safety net: a simple task changed files another running task owns: {}",
                short_list(&locked)
            ));
        }
        if paths.len() > safety.limit {
            let why = format!(
                "safety net: a simple task changed {} files (limit {})",
                paths.len(),
                safety.limit
            );
            match safety.reviewer {
                Some(agent) => {
                    reviewer = Some(agent);
                    acceptance =
                        vec![
                        format!("The change does what was asked, and only that: {}", safety.task),
                        "Every changed file is needed for it; nothing unrelated is reformatted, \
                         renamed or rewritten"
                            .to_owned(),
                    ];
                    oversized = Some(why);
                }
                None => {
                    return Verified::Hold(format!(
                        "{why}; no free orchestrator to review it: {}",
                        short_list(&paths)
                    ));
                }
            }
        }
    }
    let head = rev_parse(&worktree, "HEAD").await.ok();
    let mut checks_summary = String::new();
    let mut reviewed = false;

    if bug_mode {
        let _ = log_verify_step(&cfg.db, task, "bug-proof", "running");
        let changed = match branch_changed_paths(&worktree, &cfg.target).await {
            Ok(paths) => paths,
            Err(err) => return Verified::Error(format!("changed files: {err}")),
        };
        let test_files: Vec<String> = changed
            .into_iter()
            .filter(|path| cfg.profile.is_test_file(path))
            .collect();
        if test_files.is_empty() {
            let _ = log_verify_step(&cfg.db, task, "bug-proof", "failed: no changed test files");
            return Verified::Hold(format!(
                "bug mode requires at least one changed test file under configured test folders ({task_type})"
            ));
        }
        let proof = match verify_bug_proof(&cfg, task, &worktree, &test_files, cancel.clone()).await
        {
            Ok(proof) => proof,
            Err(err) => return Verified::Error(err),
        };
        if !proof.base_failed {
            let _ = log_verify_step(&cfg.db, task, "bug-proof", "failed: tests passed on base");
            return Verified::Hold(format!(
                "bug mode: changed tests passed on base commit, so the bug was not reproduced first ({})",
                short_list(&test_files)
            ));
        }
        if !proof.task_passed {
            let _ = log_verify_step(&cfg.db, task, "bug-proof", "failed: tests failed on task");
            return rejected_check(
                "bug mode: changed tests still failing on task branch".to_owned(),
                proof.task_output,
            );
        }
        let _ = log_verify_step(&cfg.db, task, "bug-proof", "passed");
    }

    for step in verify_steps {
        match step {
            VerifyStep::Checks => {
                let _ = log_verify_step(&cfg.db, task, "checks", "running");
                let report = run_check_commands(&cfg.profile, &worktree, cancel.clone()).await;
                match report.status {
                    GateStatus::Passed => {
                        let _ = log_verify_step(&cfg.db, task, "checks", "passed");
                        checks_summary = format!("{} check(s) passed", report.checks.len())
                    }
                    GateStatus::Cancelled => {
                        let _ = log_verify_step(&cfg.db, task, "checks", "cancelled");
                        return Verified::Cancelled;
                    }
                    GateStatus::Failed => {
                        let _ = log_verify_step(&cfg.db, task, "checks", "failed");
                        let (why, output) = check_failure(&report);
                        return rejected_check(why, output);
                    }
                }
            }
            VerifyStep::Lune => {
                let _ = log_verify_step(&cfg.db, task, "lune", "running");
                let report = match run_lune_suites(&cfg.profile, &worktree, cancel.clone()).await {
                    Ok(report) => report,
                    Err(err) => return Verified::Error(err.to_string()),
                };
                match report.status {
                    GateStatus::Passed => {
                        let _ = log_verify_step(&cfg.db, task, "lune", "passed");
                    }
                    GateStatus::Cancelled => {
                        let _ = log_verify_step(&cfg.db, task, "lune", "cancelled");
                        return Verified::Cancelled;
                    }
                    GateStatus::Failed => {
                        let _ = log_verify_step(&cfg.db, task, "lune", "failed");
                        let (why, output) = check_failure(&report);
                        return rejected_check(why, output);
                    }
                }
            }
            VerifyStep::Jest => {
                let _ = log_verify_step(&cfg.db, task, "jest", "running");
                let report = run_jest_suites(&cfg.profile, &worktree, cancel.clone()).await;
                match report.status {
                    GateStatus::Passed => {
                        let _ = log_verify_step(&cfg.db, task, "jest", "passed");
                    }
                    GateStatus::Cancelled => {
                        let _ = log_verify_step(&cfg.db, task, "jest", "cancelled");
                        return Verified::Cancelled;
                    }
                    GateStatus::Failed => {
                        let _ = log_verify_step(&cfg.db, task, "jest", "failed");
                        let (why, output) = check_failure(&report);
                        return rejected_check(why, output);
                    }
                }
            }
            VerifyStep::Review => {
                if !verify_configured && reviewer.is_none() {
                    continue;
                }
                let _ = log_verify_step(&cfg.db, task, "review", "running");
                let Some(agent) = reviewer.clone() else {
                    let _ = log_verify_step(
                        &cfg.db,
                        task,
                        "review",
                        "failed: required reviewer unavailable",
                    );
                    return Verified::Hold(
                        "verify profile requires review but no orchestrator is available"
                            .to_owned(),
                    );
                };
                if checks_summary.is_empty() {
                    checks_summary = "checks were skipped by verify profile".to_owned();
                }
                let diff = match branch_diff(&worktree, &cfg.target).await {
                    Ok(diff) => diff,
                    Err(err) => return Verified::Error(format!("diff for review: {err}")),
                };
                let o = cli(&agent, &cfg, &orchestrator_checkouts, task, cancel.clone());
                let input = ReviewInput {
                    acceptance: &acceptance,
                    diff: &diff,
                    checks_summary: &checks_summary,
                };
                let outcome = review::review(&o, &input, None).await;
                if cancel.is_cancelled() {
                    return Verified::Cancelled;
                }
                if o.had_success()
                    && let Err(err) = Store::open(&cfg.db)
                        .and_then(|store| store.reset_rate_limit_streak(&agent.id))
                {
                    return Verified::Error(format!(
                        "could not reset the reviewer's limit streak: {err}"
                    ));
                }
                match outcome {
                    Ok(outcome) => match outcome.review.verdict {
                        Verdict::Pass => {
                            let _ = log_verify_step(&cfg.db, task, "review", "passed");
                            reviewed = true;
                        }
                        Verdict::Fail => {
                            let _ = log_verify_step(&cfg.db, task, "review", "failed");
                            let reasons = outcome.review.reasons;
                            let why = format!("review failed: {}", reasons.join("; "));
                            if let Some(oversized) = oversized.clone() {
                                return Verified::Hold(format!("{oversized}; {why}"));
                            }
                            let feedback = reasons
                                .iter()
                                .map(|r| format!("- {r}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            return Verified::Rejected {
                                why,
                                feedback,
                                outcome: RunOutcome::Rejected,
                            };
                        }
                    },
                    Err(ReviewError::Orchestrator(OrchestratorError::RateLimited { reset_at })) => {
                        let _ = log_verify_step(&cfg.db, task, "review", "rate-limited");
                        return Verified::OrchestratorLimited {
                            agent: agent.id.clone(),
                            reset_at,
                        };
                    }
                    Err(err) => {
                        let _ = log_verify_step(&cfg.db, task, "review", "failed");
                        return Verified::Error(format!("review: {err}"));
                    }
                }
            }
        }
    }
    Verified::Approved {
        note: match (&oversized, reviewed) {
            (Some(why), true) => format!("{checks_summary}; {why}, and the review passed it"),
            (Some(why), false) => format!("{checks_summary}; {why}, and verification passed"),
            (None, true) => format!("{checks_summary}; review passed"),
            (None, false) if checks_summary.is_empty() => "verification passed".to_owned(),
            (None, false) => checks_summary,
        },
        head,
    }
}

fn log_verify_step(
    db: &std::path::Path,
    task: TaskId,
    step: &str,
    status: &str,
) -> Result<(), String> {
    let store = Store::open(db).map_err(|e| e.to_string())?;
    store
        .add_event("verify", Some(task), None, &format!("{step}: {status}"))
        .map(drop)
        .map_err(|e| e.to_string())
}

struct BugProof {
    base_failed: bool,
    task_passed: bool,
    task_output: String,
}

async fn verify_bug_proof(
    cfg: &RunnerConfig,
    task: TaskId,
    task_worktree: &std::path::Path,
    test_files: &[String],
    cancel: CancellationToken,
) -> Result<BugProof, String> {
    let manager = Worktrees::new(cfg.worktree_root.clone()).map_err(|e| e.to_string())?;
    let detached = manager
        .create_detached(&cfg.repo, &cfg.target)
        .await
        .map_err(|e| format!("bug proof checkout: {e}"))?;
    // Whatever happens inside, the scratch base checkout is removed, and a failed removal is
    // reported in the event log rather than swallowed.
    let proof = bug_proof_in(cfg, &detached.path, task_worktree, test_files, cancel).await;
    if let Err(err) = manager.remove_detached(&detached).await {
        let _ = log_verify_step(
            &cfg.db,
            task,
            "bug-proof",
            &format!(
                "could not remove scratch checkout {}: {err}",
                detached.path.display()
            ),
        );
    }
    proof
}

async fn bug_proof_in(
    cfg: &RunnerConfig,
    base: &std::path::Path,
    task_worktree: &std::path::Path,
    test_files: &[String],
    cancel: CancellationToken,
) -> Result<BugProof, String> {
    for rel in test_files {
        let src = task_worktree.join(rel);
        if !src.is_file() {
            continue;
        }
        let dst = base.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("bug proof create dir {parent:?}: {e}"))?;
        }
        std::fs::copy(&src, &dst).map_err(|e| format!("bug proof copy {rel}: {e}"))?;
    }

    let base_report = run_test_files(&cfg.profile, base, test_files, cancel.clone())
        .await
        .map_err(|e| format!("bug proof base tests: {e}"))?;
    let base_failed = base_report.status == GateStatus::Failed;

    let task_report = run_test_files(&cfg.profile, task_worktree, test_files, cancel)
        .await
        .map_err(|e| format!("bug proof task tests: {e}"))?;
    let task_passed = task_report.status == GateStatus::Passed;
    let task_output = task_report
        .checks
        .last()
        .map(|check| {
            check
                .output
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join(
                    "
",
                )
        })
        .unwrap_or_default();

    Ok(BugProof {
        base_failed,
        task_passed,
        task_output,
    })
}

/// The first few entries of `items`, and how many more.
fn short_list(items: &[String]) -> String {
    const SHOWN: usize = 10;
    let head = items
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > SHOWN {
        format!("{head} and {} more", items.len() - SHOWN)
    } else {
        head
    }
}

fn rejected_check(why: String, output: String) -> Verified {
    let feedback = if output.is_empty() {
        why.clone()
    } else {
        format!("{why}\n\n{output}")
    };
    Verified::Rejected {
        why,
        feedback,
        outcome: RunOutcome::FailedChecks,
    }
}

/// Retries charged to `task`, including across restarts.
fn retries_used(store: &Store, task: TaskId) -> Result<u32, StoreError> {
    Ok(store
        .events_for_task(task)?
        .iter()
        .fold(0_u32, |used, event| match event.kind.as_str() {
            "retry" => used.saturating_add(1),
            "retry_refund" => used.saturating_sub(1),
            _ => used,
        }))
}

fn state_of(tasks: &[TaskRecord], id: TaskId) -> Option<&TaskState> {
    tasks.iter().find(|t| t.id == id).map(TaskRecord::state)
}

/// Log why a ready task waits, once per reason (the same reason is not logged every step).
fn tracing_skip(store: &Store, task: TaskId, reason: &str) -> Result<(), StoreError> {
    let message = format!("waiting: {reason}");
    let last = store
        .events_for_task(task)?
        .into_iter()
        .rev()
        .find(|e| e.kind == "wait");
    if last.is_some_and(|e| e.message == message) {
        return Ok(());
    }
    store
        .add_event("wait", Some(task), None, &message)
        .map(drop)
}

fn fail_if_open(store: &mut Store, task: TaskId, reason: &str) -> Result<(), StoreError> {
    let Some(record) = store.task(task)? else {
        return Ok(());
    };
    if record.state().is_finished() || matches!(record.state(), TaskState::Held { .. }) {
        return Ok(());
    }
    store.add_event("error", Some(task), None, reason)?;
    store.transition_task(task, failed(reason)).map(drop)
}

fn failed(reason: &str) -> TaskState {
    TaskState::Failed {
        reason: clip(reason),
    }
}

fn held(reason: &str) -> TaskState {
    TaskState::Held {
        reason: clip(reason),
    }
}

fn clip(text: &str) -> String {
    let text = text.replace('\0', " ");
    let text = text.trim();
    let text = if text.is_empty() { "unknown" } else { text };
    if text.chars().count() <= 500 {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(499).collect();
    out.push('…');
    out
}
