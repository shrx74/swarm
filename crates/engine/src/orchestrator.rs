//! Talking to the orchestrator agent: cheap triage and validated plans.
//!
//! Triage is one short call answered with one word (`simple` or `multi`); a task starting with
//! `!quick` or `!plan` skips the call. Planning asks for JSON matching
//! [`swarm_core::plan_json_schema`], validates it with [`swarm_core::parse_plan`] and, when the
//! answer is missing or invalid, re-asks once in the same conversation with the exact problems.
//! A second bad answer fails visibly. Decisions come from typed fields only: the triage word is
//! matched exactly, never searched for in free text.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use swarm_core::{AgentId, Plan, PlanError, SessionId, TaskId, Timestamp, parse_plan};
use swarm_git::{DetachedWorktree, GitError, Worktrees, changed_paths, committed_changed_paths};
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{Provider, ProviderError, RunRequest, RunStatus};
use swarm_store::{Store, StoreError};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::prompts::{PlanInput, PromptError, TriageInput, render_plan, render_triage};

/// Prefix that forces a task to be treated as simple.
pub const QUICK_PREFIX: &str = "!quick";
/// Prefix that forces a task to be planned.
pub const PLAN_PREFIX: &str = "!plan";

/// How a task will be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Triage {
    /// Straight to one worker, no plan.
    Simple,
    /// Plan subtasks first.
    Multi,
}

/// Who decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageSource {
    /// The user's `!quick` / `!plan` prefix.
    Override,
    /// The orchestrator's one-word answer.
    Orchestrator,
}

/// The triage result for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageDecision {
    /// Simple or multi.
    pub triage: Triage,
    /// Who decided.
    pub source: TriageSource,
    /// The task text to work on (an override prefix removed).
    pub task: String,
}

/// One answer from the orchestrator.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// How the run ended.
    pub status: RunStatus,
    /// The conversation, to ask a follow-up in.
    pub session_id: Option<SessionId>,
    /// The final message.
    pub text: Option<String>,
    /// Structured output, when a schema was requested and the provider supports it.
    pub structured: Option<serde_json::Value>,
}

/// Something that can put one question to the orchestrator agent.
pub trait Orchestrator {
    /// Ask `prompt`, optionally requiring an answer matching `schema`, optionally continuing
    /// the conversation `resume`.
    fn ask(
        &self,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
    ) -> impl Future<Output = Result<Answer, ProviderError>> + Send;
}

/// Why the orchestrator could not give a usable answer.
#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    /// The CLI could not be run.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// A prompt template could not be rendered.
    #[error(transparent)]
    Prompt(#[from] PromptError),
    /// The orchestrator hit its usage limit.
    #[error("the orchestrator hit its usage limit")]
    RateLimited {
        /// When it may be tried again, if the provider said.
        reset_at: Option<Timestamp>,
    },
    /// The run did not succeed (timeout, cancel, CLI error).
    #[error("the orchestrator run did not finish: {0}")]
    RunFailed(String),
    /// Two answers in a row were not `simple` or `multi`.
    #[error("triage answer was not `simple` or `multi`: {answer:?}")]
    BadTriage {
        /// The last answer (clipped).
        answer: String,
    },
    /// Two plans in a row were missing or invalid.
    #[error("the orchestrator's plan was rejected twice: {reason}")]
    InvalidPlan {
        /// The last validation error.
        reason: String,
    },
}

/// A validated plan and the conversation it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOutcome {
    /// The plan.
    pub plan: Plan,
    /// The orchestrator conversation (for later review or re-planning).
    pub session_id: Option<SessionId>,
    /// How many answers it took (1 or 2).
    pub attempts: u32,
}

/// `!quick` / `!plan` at the very start (case-insensitive, then whitespace or the end).
/// Returns the forced triage and the task without the prefix.
pub fn override_of(task: &str) -> Option<(Triage, &str)> {
    let trimmed = task.trim_start();
    for (prefix, triage) in [(QUICK_PREFIX, Triage::Simple), (PLAN_PREFIX, Triage::Multi)] {
        let Some(head) = trimmed.get(..prefix.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(prefix) {
            continue;
        }
        let rest = trimmed.get(prefix.len()..).unwrap_or_default();
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some((triage, rest.trim()));
        }
    }
    None
}

/// The triage word, if the whole answer is exactly `simple` or `multi` (case, surrounding
/// whitespace, quotes, backticks and a final full stop are ignored).
pub fn parse_triage_word(answer: &str) -> Option<Triage> {
    let word = answer
        .trim()
        .trim_matches(|c: char| c == '`' || c == '"' || c == '\'' || c == '*')
        .trim_end_matches('.')
        .trim();
    if word.eq_ignore_ascii_case("simple") {
        Some(Triage::Simple)
    } else if word.eq_ignore_ascii_case("multi") {
        Some(Triage::Multi)
    } else {
        None
    }
}

const TRIAGE_REASK: &str =
    "That was not a valid answer. Reply with exactly one word: simple or multi.";

/// Decide whether `task` is simple or needs a plan. Overrides make no call at all.
pub async fn triage(
    orchestrator: &impl Orchestrator,
    task: &str,
) -> Result<TriageDecision, OrchestratorError> {
    if let Some((triage, rest)) = override_of(task) {
        return Ok(TriageDecision {
            triage,
            source: TriageSource::Override,
            task: rest.to_owned(),
        });
    }
    let prompt = render_triage(&TriageInput { task })?;
    let first = succeeded(orchestrator.ask(prompt, None, None).await?)?;
    let first_text = first.text.clone().unwrap_or_default();
    let decided = match parse_triage_word(&first_text) {
        Some(triage) => triage,
        None => {
            let again = succeeded(
                orchestrator
                    .ask(TRIAGE_REASK.to_owned(), None, first.session_id.clone())
                    .await?,
            )?;
            let text = again.text.unwrap_or_default();
            parse_triage_word(&text).ok_or_else(|| OrchestratorError::BadTriage {
                answer: clip(&text, 200),
            })?
        }
    };
    Ok(TriageDecision {
        triage: decided,
        source: TriageSource::Orchestrator,
        task: task.trim().to_owned(),
    })
}

/// Ask for a plan, validate it, and re-ask once with the problems if it is missing or invalid.
pub async fn plan(
    orchestrator: &impl Orchestrator,
    input: &PlanInput<'_>,
) -> Result<PlanOutcome, OrchestratorError> {
    let schema = swarm_core::plan_json_schema();
    let prompt = render_plan(input)?;
    let first = succeeded(orchestrator.ask(prompt, Some(schema.clone()), None).await?)?;
    let reason = match plan_from(&first) {
        Ok(plan) => {
            return Ok(PlanOutcome {
                plan,
                session_id: first.session_id,
                attempts: 1,
            });
        }
        Err(reason) => reason,
    };
    let reask = format!(
        "Your plan was rejected:\n{reason}\n\nAnswer again with the corrected plan: one JSON \
         object matching the schema, nothing else."
    );
    let session = first.session_id.clone();
    let second = succeeded(orchestrator.ask(reask, Some(schema), session).await?)?;
    match plan_from(&second) {
        Ok(plan) => Ok(PlanOutcome {
            plan,
            session_id: second.session_id.or(first.session_id),
            attempts: 2,
        }),
        Err(reason) => Err(OrchestratorError::InvalidPlan {
            reason: clip(&reason, 2_000),
        }),
    }
}

/// The plan in an answer: the structured output, else a JSON object that is the whole final
/// message (optionally inside one Markdown code fence).
fn plan_from(answer: &Answer) -> Result<Plan, String> {
    let json = match &answer.structured {
        Some(value) => value.to_string(),
        None => match answer.text.as_deref().map(strip_fence) {
            Some(text) if text.starts_with('{') => text.to_owned(),
            _ => return Err("no JSON plan in the answer".to_owned()),
        },
    };
    parse_plan(&json).map_err(|err| match err {
        PlanError::Json(e) => format!("not valid plan JSON: {e}"),
        other => other.to_string(),
    })
}

pub(crate) fn strip_fence(text: &str) -> &str {
    let text = text.trim();
    let Some(body) = text.strip_prefix("```") else {
        return text;
    };
    let Some(body) = body.strip_suffix("```") else {
        return text;
    };
    // Drop an info string such as `json` on the opening line.
    match body.split_once('\n') {
        Some((info, rest)) if !info.trim_start().starts_with('{') => rest.trim(),
        _ => body.trim(),
    }
}

fn succeeded(answer: Answer) -> Result<Answer, OrchestratorError> {
    match &answer.status {
        RunStatus::Success => Ok(answer),
        RunStatus::RateLimited { reset_at } => Err(OrchestratorError::RateLimited {
            reset_at: *reset_at,
        }),
        RunStatus::TimedOut => Err(OrchestratorError::RunFailed("timed out".into())),
        RunStatus::Cancelled => Err(OrchestratorError::RunFailed("cancelled".into())),
        RunStatus::Failed { reason } => Err(OrchestratorError::RunFailed(clip(reason, 500))),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The real orchestrator: one provider CLI run per question.
pub struct CliOrchestrator<'a> {
    provider: &'a dyn Provider,
    ctx: &'a AgentContext,
    checkout: OrchestratorCheckout<'a>,
    cancel: CancellationToken,
    had_success: std::sync::atomic::AtomicBool,
}

/// Where questions run and how their worktree events are attributed.
pub struct OrchestratorCheckout<'a> {
    /// Shared worktree manager for this runner.
    pub worktrees: &'a Worktrees,
    /// The game's main checkout.
    pub repo: &'a Path,
    /// Local branch to snapshot for each question.
    pub target: &'a str,
    /// Deadline for the provider process.
    pub timeout: Duration,
    /// Database for the event log.
    pub db: &'a Path,
    /// Task being triaged, planned or reviewed.
    pub task: TaskId,
    /// Agent answering the question.
    pub agent: &'a AgentId,
}

impl<'a> CliOrchestrator<'a> {
    /// Ask through `provider`, creating a disposable checkout for each question.
    pub fn new(
        provider: &'a dyn Provider,
        ctx: &'a AgentContext,
        checkout: OrchestratorCheckout<'a>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            provider,
            ctx,
            checkout,
            cancel,
            had_success: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the provider completed a call, even if its answer failed validation.
    pub(crate) fn had_success(&self) -> bool {
        self.had_success.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn log(&self, store: &Store, kind: &str, message: &str) -> Result<(), StoreError> {
        store.add_event(
            kind,
            Some(self.checkout.task),
            Some(self.checkout.agent),
            message,
        )?;
        Ok(())
    }

    async fn inspect(
        &self,
        store: &mut Store,
        worktree: &DetachedWorktree,
    ) -> Result<(), StoreError> {
        let path = worktree.path.display();
        match checkout_changes(worktree).await {
            Ok(paths) => {
                for file in paths {
                    self.log(
                        store,
                        "warning",
                        &format!("orchestrator changed {file:?} in {path}"),
                    )?;
                }
                Ok(())
            }
            Err(err) => self.log(
                store,
                "warning",
                &format!("could not inspect orchestrator worktree {path}: {err}"),
            ),
        }
    }
}

async fn checkout_changes(worktree: &DetachedWorktree) -> Result<Vec<String>, GitError> {
    let mut paths = changed_paths(&worktree.path).await?;
    paths.extend(committed_changed_paths(&worktree.path, &worktree.commit).await?);
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

fn worktree_error(err: impl std::fmt::Display) -> ProviderError {
    ProviderError::InvalidRequest(format!("orchestrator worktree: {err}"))
}

impl Orchestrator for CliOrchestrator<'_> {
    async fn ask(
        &self,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
    ) -> Result<Answer, ProviderError> {
        let checkout = &self.checkout;
        let mut store = Store::open(checkout.db).map_err(worktree_error)?;
        let worktree = checkout
            .worktrees
            .create_detached(checkout.repo, checkout.target)
            .await
            .map_err(worktree_error)?;
        let path = worktree.path.display();
        let summary = match self.log(
            &store,
            "worktree",
            &format!("created orchestrator worktree {path}"),
        ) {
            Ok(()) => {
                let request = RunRequest {
                    prompt,
                    worktree: worktree.path.clone(),
                    read_only: true,
                    resume,
                    output_schema: schema,
                    timeout: checkout.timeout,
                };
                // Nobody watches the live events of an orchestrator question.
                let (events, _) = mpsc::channel(1);
                driver::run(
                    self.provider,
                    self.ctx,
                    request,
                    events,
                    self.cancel.clone(),
                )
                .await
            }
            Err(err) => Err(worktree_error(err)),
        };
        // Finish both steps even when the provider fails, times out, or is cancelled.
        let inspection = self.inspect(&mut store, &worktree).await;
        let removal_log = match checkout.worktrees.remove_detached(&worktree).await {
            Ok(()) => self.log(
                &store,
                "worktree",
                &format!("orchestrator worktree removed: {path}"),
            ),
            Err(err) => self.log(
                &store,
                "error",
                &format!("orchestrator worktree not removed: {path}: {err}"),
            ),
        };
        removal_log.map_err(worktree_error)?;
        inspection.map_err(worktree_error)?;
        let summary = summary?;
        if summary.status == RunStatus::Success {
            self.had_success
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Answer {
            status: summary.status,
            session_id: summary.session_id,
            text: summary.final_text,
            structured: summary.structured,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn overrides_need_a_word_boundary() {
        assert_eq!(
            override_of("!quick fix the button"),
            Some((Triage::Simple, "fix the button"))
        );
        assert_eq!(
            override_of("  !PLAN\nshop + ui"),
            Some((Triage::Multi, "shop + ui"))
        );
        assert_eq!(override_of("!quick"), Some((Triage::Simple, "")));
        assert_eq!(override_of("!quickly fix"), None);
        assert_eq!(override_of("fix !quick"), None);
        assert_eq!(override_of("!pl"), None);
        assert_eq!(override_of("!é"), None);
    }

    #[test]
    fn triage_word_is_matched_exactly() {
        for ok in [
            "simple",
            " Simple\n",
            "`multi`",
            "\"MULTI\"",
            "simple.",
            "**multi**",
        ] {
            assert!(parse_triage_word(ok).is_some(), "{ok:?}");
        }
        for bad in [
            "",
            "simple or multi",
            "I think simple",
            "multiple",
            "not simple",
        ] {
            assert_eq!(parse_triage_word(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn fences_are_stripped() {
        assert_eq!(strip_fence("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(strip_fence("```{\"a\":1}```"), "{\"a\":1}");
        assert_eq!(strip_fence(" {\"a\":1} "), "{\"a\":1}");
        assert_eq!(strip_fence("```"), "```");
    }
}
