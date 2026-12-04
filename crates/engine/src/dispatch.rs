//! Give the oldest queued task to one idle agent.
//!
//! The caller has already decided the agent is idle (logged in and not busy). This starts a
//! worktree, locks it, runs the agent with the prompt on stdin, writes the events, then
//! unlocks. The worktree stays until a later merge removes it. A failed start marks the task
//! failed so it does not sit in `running`.

use std::time::Duration;

use swarm_core::{AgentId, TaskId, TaskState};
use swarm_git::{Worktree, Worktrees};
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{AgentEvent, Provider, RunRequest, RunStatus};
use swarm_store::{Store, StoreError, TaskRun};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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
}

/// Dispatch the oldest queued task to `agent`. `Ok(None)` when the inbox is empty.
pub async fn dispatch_one(
    store: &mut Store,
    agent: &IdleAgent<'_>,
    worktrees: &Worktrees,
    repo: &std::path::Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<Dispatched>, EngineError> {
    let Some(queued) = store
        .tasks()?
        .into_iter()
        .find(|task| task.state() == &TaskState::Queued)
    else {
        return Ok(None);
    };
    let id = queued.id;
    let prompt = queued.prompt.clone();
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

    if let Err(err) = worktrees.lock(&worktree).await {
        return fail(store, id, agent.id, Some(&worktree), &err.to_string());
    }
    store.add_event("lock", Some(id), Some(agent.id), "worktree locked")?;

    let (tx, collector) = collect_events();
    let run = driver::run(
        agent.provider,
        agent.context,
        RunRequest {
            prompt,
            worktree: worktree.path.clone(),
            resume: None,
            output_schema: None,
            timeout,
        },
        tx,
        cancel,
    )
    .await;
    let events = collector.await.unwrap_or_default();
    record_agent_events(store, id, agent.id, &events)?;

    match worktrees.unlock(&worktree).await {
        Ok(()) => store.add_event("unlock", Some(id), Some(agent.id), "worktree unlocked")?,
        Err(err) => store.add_event("unlock", Some(id), Some(agent.id), &err.to_string())?,
    };

    let summary = match run {
        Ok(summary) => summary,
        Err(err) => return fail(store, id, agent.id, Some(&worktree), &err.to_string()),
    };
    if let Some(session) = &summary.session_id {
        store.set_task_session(id, session)?;
    }
    let state = task_state(&summary.status);
    store.add_event(
        "finished",
        Some(id),
        Some(agent.id),
        &finish_message(&summary.status, summary.final_text.as_deref()),
    )?;
    store.transition_task(id, state.clone())?;
    Ok(Some(Dispatched {
        task: id,
        agent: AgentId::clone(agent.id),
        worktree: Some(worktree),
        state,
    }))
}

fn collect_events() -> (
    mpsc::Sender<AgentEvent>,
    tokio::task::JoinHandle<Vec<AgentEvent>>,
) {
    let (tx, mut rx) = mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut all = Vec::new();
        while let Some(event) = rx.recv().await {
            all.push(event);
        }
        all
    });
    (tx, handle)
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

fn record_agent_events(
    store: &Store,
    task: TaskId,
    agent: &AgentId,
    events: &[AgentEvent],
) -> Result<(), StoreError> {
    for event in events {
        let (kind, message) = match event {
            AgentEvent::Text { text } => ("text", text.clone()),
            AgentEvent::ToolUse { name, summary } => ("tool", format!("{name} {summary}")),
            AgentEvent::Error { message } => ("error", message.clone()),
            AgentEvent::Stderr { text } => ("warning", text.clone()),
            AgentEvent::Warning { message } => ("warning", message.clone()),
            AgentEvent::RateLimited { .. } => ("rate_limit", "rate limited".to_owned()),
            _ => continue,
        };
        store.add_event(kind, Some(task), Some(agent), &message)?;
    }
    Ok(())
}
