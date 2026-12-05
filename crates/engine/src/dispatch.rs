//! Give the oldest queued task to one idle agent.
//!
//! The caller has already decided the agent is idle (logged in and not busy). This starts a
//! worktree, locks it, runs the agent with the prompt on stdin, writes the events, then
//! unlocks. On success, Swarm checks ownership on the real diff and makes the commit. The
//! worktree stays until a later merge removes it.
//!
//! A run that hits the provider's usage limit is not a failure of the task: the agent is
//! marked rate limited (until the provider's reset time, or an exponential backoff), the
//! worktree and branch are thrown away, and the task goes back to the queue for another agent.
//!
//! The run stops at `timeout`, when `cancel` fires, or when another process asks through the
//! store ([`Store::request_cancel`]); each kills the agent's whole process tree. A run that does
//! not succeed keeps the tail of the agent's output on the task.

use std::time::Duration;

use swarm_core::{AgentId, EffortTier, TaskId, TaskState, Timestamp};
use swarm_git::{
    CommitOutcome, Worktree, Worktrees, changed_paths, commit_all, discard_task_branch,
};
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{AgentEvent, Provider, RunRequest, RunStatus, Usage};
use swarm_store::{
    AttemptId, Backoff, RunOutcome, RunRole, Store, StoreError, TaskRun, UsageRecord, task_type_of,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cancel;
use crate::ownership::{self, OwnershipError};

/// An agent that is logged in and free. Dispatch does not check the login again.
pub struct IdleAgent<'a> {
    /// Which agent.
    pub id: &'a AgentId,
    /// Its CLI adapter.
    pub provider: &'a dyn Provider,
    /// Profile and resolved program.
    pub context: &'a AgentContext,
}

/// What one dispatch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatched {
    /// The task.
    pub task: TaskId,
    /// The agent it was given to.
    pub agent: AgentId,
    /// Worktree, when one was created.
    pub worktree: Option<Worktree>,
    /// State after the run (or after a failed start).
    pub state: TaskState,
}

/// Why dispatch could not record what happened.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The database rejected a write.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Git failed before the task could be marked failed.
    #[error(transparent)]
    Git(#[from] swarm_git::GitError),
    /// An owns glob was invalid.
    #[error(transparent)]
    Ownership(#[from] OwnershipError),
}

/// One queued task to run: what the agent is told and which paths it may change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The task (must be queued).
    pub task: TaskId,
    /// The full prompt given to the agent.
    pub prompt: String,
    /// Path globs the task may change. Empty means any path except `.git` and lock files
    /// (simple tasks, which have no plan).
    pub owns: Vec<String>,
    /// A run that fails (error exit, timeout) is held, not failed, with a `run_failed` event,
    /// so the caller can send it back to the agent. Off for one-shot dispatch.
    pub hold_failed_run: bool,
}

/// Dispatch the oldest queued task to `agent`. `Ok(None)` when the inbox is empty.
///
/// `owns` are path globs the task may change. Empty means any path except `.git` and lock files
/// (simple tasks before a plan exists).
pub async fn dispatch_one(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    owns: &[String],
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    let mut next = None;
    for task in store.tasks()? {
        if task.state() == &TaskState::Queued && store.best_candidate(task.id)?.is_none() {
            if crate::overrides_of(&task.prompt).best_of.is_some() {
                return Err(StoreError::InvalidValue(
                    "best-of tasks need the inbox runner (swarm-cli run)".into(),
                )
                .into());
            }
            next = Some(task);
            break;
        }
    }
    let Some(queued) = next else {
        return Ok(None);
    };
    let job = Job {
        task: queued.id,
        prompt: queued.prompt.clone(),
        owns: owns.to_vec(),
        hold_failed_run: false,
    };
    dispatch_task(store, agent, worktrees, repo, &job, timeout, cancel).await
}

/// Run one specific queued task on `agent` (see [`dispatch_one`] for what happens). Returns
/// `Some` whenever the task was started; an error only when the store could not record it.
pub async fn dispatch_task(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    job: &Job,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    dispatch_with_settings(
        store,
        agent,
        worktrees,
        repo,
        job,
        RunSettings::defaults(timeout),
        cancel,
    )
    .await
}

pub(crate) async fn dispatch_with_settings(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    job: &Job,
    settings: RunSettings,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    let id = job.task;
    let prompt = job.prompt.clone();
    let owns = job.owns.as_slice();
    let tier = store.task_tier(id)?;
    store.transition_task(id, TaskState::Running)?;
    store.add_event(
        "dispatch",
        Some(id),
        Some(agent.id),
        &format!("started on {}", agent.id),
    )?;

    let worktree = match worktrees.create(repo, id).await {
        Ok(worktree) => worktree,
        Err(err) => return fail(store, id, agent.id, None, &err.to_string()),
    };
    store.set_task_run(&TaskRun {
        task: id,
        agent: AgentId::clone(agent.id),
        worktree: worktree.path.clone(),
        branch: worktree.branch.clone(),
        session_id: None,
    })?;
    store.add_event(
        "worktree",
        Some(id),
        Some(agent.id),
        &format!("{} {}", worktree.branch, worktree.path.display()),
    )?;

    run_in_worktree(
        store,
        agent,
        worktrees,
        &worktree,
        RunPlan {
            prompt,
            resume: None,
            owns,
            settings,
            tier,
            is_retry: false,
            hold_failed_run: job.hold_failed_run,
        },
        cancel,
    )
    .await
}

/// A task that failed verification, sent back to the agent that ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryJob {
    /// The task (must be reviewing, with a recorded run on this agent).
    pub task: TaskId,
    /// What the agent is told now: the retry prompt with the failure feedback. When the run
    /// has no session to resume, the caller puts the original instructions in here too.
    pub prompt: String,
    /// Path globs the task may change (as for the first run).
    pub owns: Vec<String>,
    /// Which retry this is (1 for the first).
    pub attempt: u32,
    /// Why the attempt is being retried, for the event log.
    pub reason: String,
}

/// Send a reviewed task back to the agent that made it, in the same worktree, resuming the
/// agent's session when one was recorded. The result is checked and committed like a first
/// run, so the task ends `reviewing` again (or held, failed, or re-queued on a rate limit).
pub async fn retry_task(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    job: &RetryJob,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    retry_with_settings(
        store,
        agent,
        worktrees,
        repo,
        job,
        RunSettings::defaults(timeout),
        cancel,
    )
    .await
}

pub(crate) async fn retry_with_settings(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    job: &RetryJob,
    settings: RunSettings,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    let id = job.task;
    let Some(run) = store.task_run(id)? else {
        return fail(
            store,
            id,
            agent.id,
            None,
            "retry: the task has no recorded worktree",
        );
    };
    let worktree = Worktree {
        repo: repo.to_path_buf(),
        path: run.worktree.clone(),
        branch: run.branch.clone(),
        task: id,
    };
    store.transition_task(id, TaskState::Running)?;
    let how = match &run.session_id {
        Some(session) => format!("resuming session {session}"),
        None => "no session to resume; starting fresh in the same worktree".to_owned(),
    };
    let previous = if job.attempt <= 1 {
        store.task_tier(id)?
    } else {
        EffortTier::Heavy
    };
    let effort = if previous == EffortTier::Heavy {
        "retrying at heavy".to_owned()
    } else {
        format!("retrying at heavy (was {previous})")
    };
    store.add_event(
        "retry",
        Some(id),
        Some(agent.id),
        &format!(
            "attempt {} on {}: {how}. {effort}. Reason: {}",
            job.attempt, agent.id, job.reason
        ),
    )?;
    run_in_worktree(
        store,
        agent,
        worktrees,
        &worktree,
        RunPlan {
            prompt: job.prompt.clone(),
            resume: run.session_id.clone(),
            owns: &job.owns,
            settings,
            tier: EffortTier::Heavy,
            is_retry: true,
            hold_failed_run: true,
        },
        cancel,
    )
    .await
}

pub(crate) struct RunSettings {
    pub timeout: Duration,
    pub backoff: Backoff,
}

impl RunSettings {
    fn defaults(timeout: Duration) -> Self {
        Self {
            timeout,
            backoff: Backoff::DEFAULT,
        }
    }
}

struct RunPlan<'a> {
    prompt: String,
    resume: Option<swarm_core::SessionId>,
    owns: &'a [String],
    settings: RunSettings,
    tier: EffortTier,
    is_retry: bool,
    hold_failed_run: bool,
}

/// Lock the worktree, run the agent there, record what it said as it says it, unlock, then
/// check and commit the result.
async fn run_in_worktree(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    worktree: &Worktree,
    plan: RunPlan<'_>,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    let id = worktree.task;
    if let Err(err) = worktrees.lock(worktree).await {
        return fail(store, id, agent.id, Some(worktree), &err.to_string());
    }
    store.add_event("lock", Some(id), Some(agent.id), "worktree locked")?;

    let attempt = store.start_attempt(
        id,
        agent.id,
        RunRole::Worker,
        plan.tier,
        &task_type_of(plan.owns),
        Timestamp::now(),
    )?;
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let run_token = cancel.child_token();
    let run = driver::run(
        agent.provider,
        agent.context,
        RunRequest {
            tier: plan.tier,
            prompt: plan.prompt,
            worktree: worktree.path.clone(),
            read_only: false,
            resume: plan.resume,
            output_schema: None,
            timeout: plan.settings.timeout,
        },
        tx,
        run_token.clone(),
    );
    let group = store.best_candidate(id)?.map(|candidate| candidate.group);
    let run = cancel::watch(run, &run_token, cancel::CANCEL_POLL, || {
        store.cancel_requested(id).unwrap_or(false)
            || group.is_some_and(|group| store.cancel_requested(group).unwrap_or(false))
    });
    // Each event is written as it arrives, so the board and the app see the agent work live.
    let record = async {
        let mut all = Vec::new();
        let mut first_error = None;
        while let Some(event) = rx.recv().await {
            if first_error.is_none()
                && let Err(err) = record_agent_event(store, id, agent.id, &event)
            {
                first_error = Some(err);
            }
            all.push(event);
        }
        (all, first_error)
    };
    let (run, (events, record_error)) = tokio::join!(run, record);
    let usage = events
        .last()
        .filter(|event| event.is_finished())
        .and_then(|event| agent.provider.usage(event));
    record_run(store, id, agent.id, plan.tier, Some(attempt), usage);
    let outcome = run.as_ref().map_or(RunOutcome::RunFailed, |summary| {
        if summary.status == RunStatus::Success {
            RunOutcome::Running
        } else {
            run_outcome(&summary.status)
        }
    });
    if outcome != RunOutcome::Running {
        store.finish_attempt(attempt, outcome, Timestamp::now())?;
    }
    if let Some(err) = record_error {
        return Err(err.into());
    }
    if run_token.is_cancelled() && !cancel.is_cancelled() {
        store.add_event(
            "cancel",
            Some(id),
            Some(agent.id),
            "cancel requested; process tree killed",
        )?;
    }

    match worktrees.unlock(worktree).await {
        Ok(()) => store.add_event("unlock", Some(id), Some(agent.id), "worktree unlocked")?,
        Err(err) => store.add_event("unlock", Some(id), Some(agent.id), &err.to_string())?,
    };

    let summary = match run {
        Ok(summary) => summary,
        Err(err) => {
            store.set_task_output(id, &cancel::failure_output(&events, None))?;
            return fail(store, id, agent.id, Some(worktree), &err.to_string());
        }
    };
    if let Some(session) = &summary.session_id {
        store.set_task_session(id, session)?;
    }
    store.add_event(
        "finished",
        Some(id),
        Some(agent.id),
        &finish_message(&summary.status, summary.final_text.as_deref()),
    )?;
    if let RunStatus::RateLimited { reset_at } = summary.status {
        log_rate_limit(
            store,
            id,
            agent.id,
            reset_at,
            plan.settings.backoff,
            "worker run",
        )?;
        if plan.is_retry {
            store.add_event(
                "retry_refund",
                Some(id),
                Some(agent.id),
                "rate-limited retry did not use the retry budget",
            )?;
        }
        return requeue_rate_limited(store, agent.id, worktrees, worktree).await;
    }
    if matches!(summary.status, RunStatus::Success) {
        store.reset_rate_limit_streak(agent.id)?;
    }

    if !matches!(summary.status, RunStatus::Success) {
        let output = cancel::failure_output(&events, summary.final_text.as_deref());
        store.set_task_output(id, &output)?;
        let retryable = matches!(
            summary.status,
            RunStatus::Failed { .. } | RunStatus::TimedOut
        );
        let state = if plan.hold_failed_run && retryable {
            let reason = clip(&format!(
                "run failed: {}",
                finish_message(&summary.status, None)
            ));
            store.add_event("run_failed", Some(id), Some(agent.id), &reason)?;
            TaskState::Held { reason }
        } else {
            task_state(&summary.status)
        };
        store.transition_task(id, state.clone())?;
        return Ok(Some(Dispatched {
            task: id,
            agent: AgentId::clone(agent.id),
            worktree: Some(worktree.clone()),
            state,
        }));
    }

    let result = finish_success(store, agent.id, worktree, plan.owns).await;
    match &result {
        Ok(Some(dispatched)) if matches!(dispatched.state, TaskState::Held { .. }) => {
            store.finish_attempt(attempt, RunOutcome::Held, Timestamp::now())?;
        }
        Ok(Some(dispatched)) if dispatched.state == TaskState::Reviewing => {}
        _ => store.finish_attempt(attempt, RunOutcome::RunFailed, Timestamp::now())?,
    }
    result
}

pub(crate) fn run_outcome(status: &RunStatus) -> RunOutcome {
    match status {
        RunStatus::Success => RunOutcome::Passed,
        RunStatus::Failed { .. } => RunOutcome::RunFailed,
        RunStatus::RateLimited { .. } => RunOutcome::RateLimited,
        RunStatus::Cancelled => RunOutcome::Cancelled,
        RunStatus::TimedOut => RunOutcome::TimedOut,
    }
}

/// Keep a run in history even if the provider reported no token counts or cost.
pub(crate) fn record_run(
    store: &Store,
    task: TaskId,
    agent: &AgentId,
    tier: EffortTier,
    attempt: Option<AttemptId>,
    usage: Option<Usage>,
) {
    let usage = usage.map_or_else(UsageRecord::default, |usage| UsageRecord {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cost_usd_micros: usage.cost_usd_micros,
    });
    let record = |usage: &UsageRecord| match attempt {
        Some(id) => store.record_attempt_usage(id, task, agent, tier, usage),
        None => store.record_run(task, agent, tier, usage),
    };
    let (kind, message) = match record(&usage) {
        Ok(()) if usage == UsageRecord::default() => return,
        Ok(()) => ("usage", "usage was recorded".to_owned()),
        Err(err @ StoreError::InvalidValue(_)) => {
            let warning = match record(&UsageRecord::default()) {
                Ok(()) => format!("could not record usage: {err}"),
                Err(record_err) => {
                    format!("could not record usage: {err}. Could not record tier: {record_err}")
                }
            };
            ("warning", warning)
        }
        Err(err) => ("warning", format!("could not record run: {err}")),
    };
    // Recording usage and logging it must never block a task's state transition.
    let _ = store.add_event(kind, Some(task), Some(agent), &message);
}

async fn finish_success(
    store: &mut Store,
    agent: &AgentId,
    worktree: &Worktree,
    owns: &[String],
) -> Result<Option<Dispatched>, EngineError> {
    let id = worktree.task;
    let changed = match changed_paths(&worktree.path).await {
        Ok(paths) => paths,
        Err(err) => return fail(store, id, agent, Some(worktree), &err.to_string()),
    };
    store.add_event(
        "diff",
        Some(id),
        Some(agent),
        &format!("{} path(s) changed", changed.len()),
    )?;

    let stray = ownership::stray_paths(&changed, owns)?;
    if !stray.is_empty() {
        let reason = ownership::hold_reason(&stray);
        store.add_event("ownership", Some(id), Some(agent), &reason)?;
        let state = TaskState::Held {
            reason: reason.clone(),
        };
        store.transition_task(id, state.clone())?;
        return Ok(Some(Dispatched {
            task: id,
            agent: agent.clone(),
            worktree: Some(worktree.clone()),
            state,
        }));
    }

    let message = format!("swarm: {id}");
    match commit_all(&worktree.path, &message).await {
        Ok(CommitOutcome::Empty) => {
            store.add_event("commit", Some(id), Some(agent), "nothing to commit")?;
        }
        Ok(CommitOutcome::Committed { sha }) => {
            store.add_event(
                "commit",
                Some(id),
                Some(agent),
                &format!("swarm commit {sha}"),
            )?;
        }
        Err(err) => return fail(store, id, agent, Some(worktree), &err.to_string()),
    }

    let state = TaskState::Reviewing;
    store.transition_task(id, state.clone())?;
    Ok(Some(Dispatched {
        task: id,
        agent: agent.clone(),
        worktree: Some(worktree.clone()),
        state,
    }))
}

pub(crate) fn log_rate_limit(
    store: &Store,
    task: TaskId,
    agent: &AgentId,
    reset_at: Option<Timestamp>,
    backoff: Backoff,
    context: &str,
) -> Result<(), StoreError> {
    let now = Timestamp::now();
    let message = match store.record_rate_limit(agent, reset_at, now, backoff) {
        Ok(limit) => {
            let source = if reset_at.is_some() {
                "provider reset time".to_owned()
            } else {
                format!("{}ms backoff", backoff.wait(limit.streak).as_millis())
            };
            format!(
                "{agent} hit its usage limit during {context} (#{} in a row), lifts at {} ({source})",
                limit.streak, limit.until
            )
        }
        Err(err) => format!(
            "{agent} hit its usage limit during {context}, but it could not be recorded ({err})"
        ),
    };
    store.add_event("rate_limit", Some(task), Some(agent), &message)?;
    Ok(())
}

/// Throw the limited attempt away and put the task back in the queue.
///
/// If the worktree or branch cannot be removed, the task is held instead: a later dispatch
/// would trip over them.
async fn requeue_rate_limited(
    store: &mut Store,
    agent: &AgentId,
    worktrees: &Worktrees,
    worktree: &Worktree,
) -> Result<Option<Dispatched>, EngineError> {
    let id = worktree.task;

    let cleanup = async {
        worktrees.remove(worktree).await?;
        discard_task_branch(&worktree.repo, &worktree.branch).await
    };
    if let Err(err) = cleanup.await {
        let reason = clip(&format!(
            "rate limited, and the attempt could not be cleaned up: {err}"
        ));
        store.add_event("error", Some(id), Some(agent), &reason)?;
        let state = TaskState::Held { reason };
        store.transition_task(id, state.clone())?;
        return Ok(Some(Dispatched {
            task: id,
            agent: agent.clone(),
            worktree: Some(worktree.clone()),
            state,
        }));
    }
    store.clear_task_run(id)?;
    store.add_event(
        "requeue",
        Some(id),
        Some(agent),
        &format!("removed {} and its worktree", worktree.branch),
    )?;
    let state = TaskState::Queued;
    store.transition_task(id, state.clone())?;
    Ok(Some(Dispatched {
        task: id,
        agent: agent.clone(),
        worktree: None,
        state,
    }))
}

fn task_state(status: &RunStatus) -> TaskState {
    match status {
        RunStatus::Success => TaskState::Reviewing,
        RunStatus::TimedOut => TaskState::Failed {
            reason: "timed out".into(),
        },
        RunStatus::Cancelled => TaskState::Failed {
            reason: "cancelled".into(),
        },
        RunStatus::RateLimited { .. } => TaskState::Failed {
            reason: "rate limited".into(),
        },
        RunStatus::Failed { reason } => TaskState::Failed {
            reason: reason.clone(),
        },
    }
}

fn finish_message(status: &RunStatus, final_text: Option<&str>) -> String {
    let label = match status {
        RunStatus::Success => "success",
        RunStatus::TimedOut => "timed out",
        RunStatus::Cancelled => "cancelled",
        RunStatus::RateLimited { .. } => "rate limited",
        RunStatus::Failed { reason } => return format!("failed: {reason}"),
    };
    match final_text {
        Some(text) if !text.is_empty() => format!("{label}: {text}"),
        _ => label.to_owned(),
    }
}

fn fail(
    store: &mut Store,
    task: TaskId,
    agent: &AgentId,
    worktree: Option<&Worktree>,
    reason: &str,
) -> Result<Option<Dispatched>, EngineError> {
    let reason = clip(reason);
    store.add_event("error", Some(task), Some(agent), &reason)?;
    let state = TaskState::Failed {
        reason: reason.clone(),
    };
    store.transition_task(task, state.clone())?;
    Ok(Some(Dispatched {
        task,
        agent: agent.clone(),
        worktree: worktree.cloned(),
        state,
    }))
}

fn clip(text: &str) -> String {
    let text = text.replace('\0', " ");
    const MAX: usize = 2_000;
    if text.chars().count() <= MAX {
        return text;
    }
    let mut short: String = text.chars().take(MAX - 1).collect();
    short.push('…');
    short
}

fn record_agent_event(
    store: &Store,
    task: TaskId,
    agent: &AgentId,
    event: &AgentEvent,
) -> Result<(), StoreError> {
    let (kind, message) = match event {
        AgentEvent::Text { text } => ("text", text.clone()),
        AgentEvent::ToolUse { name, summary } => ("tool", format!("{name} {summary}")),
        AgentEvent::Error { message } => ("error", message.clone()),
        AgentEvent::Stderr { text } => ("warning", text.clone()),
        AgentEvent::Warning { message } => ("warning", message.clone()),
        AgentEvent::RateLimited { reset_at: Some(at) } => (
            "rate_limit_signal",
            format!("provider reported a usage limit until {at}"),
        ),
        _ => return Ok(()),
    };
    store
        .add_event(kind, Some(task), Some(agent), &message)
        .map(drop)
}
