//! Talking to the orchestrator agent: cheap triage and validated plans.
//!
//! Triage is one short call answered with the task kind and effort tier; a task starting with
//! `!quick` or `!plan` skips the call. Planning asks for JSON matching
//! [`swarm_core::plan_json_schema`], validates it with [`swarm_core::parse_plan`] and, when the
//! answer is missing or invalid, re-asks once in the same conversation with the exact problems.
//! A second bad answer fails visibly. Decisions come from typed fields only: the triage answer is
//! matched exactly, never searched for in free text.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use swarm_core::{AgentId, EffortTier, Plan, PlanError, SessionId, TaskId, Timestamp, parse_plan};
use swarm_git::{DetachedWorktree, GitError, Worktrees, changed_paths, committed_changed_paths};
use swarm_providers::driver::{self, AgentContext};
use swarm_providers::{Provider, ProviderError, RunRequest, RunStatus};
use swarm_store::{RunOutcome, RunRole, Store, StoreError, task_type_of};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::prompts::{PlanInput, PromptError, TriageInput, render_plan, render_triage};

/// Prefix that forces a task to be treated as simple.
pub const QUICK_PREFIX: &str = "!quick";
/// Prefix that forces a task to be planned.
pub const PLAN_PREFIX: &str = "!plan";
/// Prefix that forces a task to run at the light effort tier.
pub const LIGHT_PREFIX: &str = "!light";
/// Prefix that forces a task to run at the heavy effort tier.
pub const HEAVY_PREFIX: &str = "!heavy";
/// Prefix that marks a task as a bug fix requiring test-first verification.
pub const BUG_PREFIX: &str = "!bug";

/// User override prefixes parsed from the start of a task prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overrides<'a> {
    /// Forced triage (`!quick` or `!plan`), if present.
    pub triage: Option<Triage>,
    /// Forced effort tier (`!light` or `!heavy`), if present.
    pub tier: Option<EffortTier>,
    /// Whether `!bug` was present at the start.
    pub bug: bool,
    /// The remaining task text after the parsed prefixes (trimmed).
    pub rest: &'a str,
    /// Number of independently verified candidates requested.
    pub best_of: Option<usize>,
}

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
    /// The orchestrator's classification.
    Orchestrator,
}

/// The triage result for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageDecision {
    /// Simple or multi.
    pub triage: Triage,
    /// Effort selected for the task before applying project rules.
    pub tier: EffortTier,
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
        tier: EffortTier,
    ) -> impl Future<Output = Result<Answer, ProviderError>> + Send;

    /// Ask as part of a typed operation. Scripted implementations can use the ordinary call.
    fn ask_for_role(
        &self,
        _role: RunRole,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
        tier: EffortTier,
    ) -> impl Future<Output = Result<Answer, ProviderError>> + Send {
        self.ask(prompt, schema, resume, tier)
    }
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
    /// Two answers in a row failed triage validation.
    #[error(
        "invalid triage answer (expected simple or multi, optionally followed by an effort tier): {answer:?}"
    )]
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

fn strip_prefix_word<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let after = input.get(prefix.len()..)?;
    if after.is_empty() || after.starts_with(char::is_whitespace) {
        Some(after.trim_start())
    } else {
        None
    }
}

/// Parse zero or one triage prefix (`!quick` / `!plan`) and zero or one effort-tier prefix
/// (`!light` / `!heavy`) from the start of `task`, in either order, case-insensitive.
///
/// Each prefix must be followed by whitespace or the end of the string. A repeated or conflicting
/// prefix stops parsing at that word and leaves it in `rest`.
pub fn overrides_of(task: &str) -> Overrides<'_> {
    let mut triage = None;
    let mut tier = None;
    let mut bug = false;
    let mut best_of = None;
    let mut rest = task.trim();

    loop {
        if let Some(after) = strip_prefix_word(rest, QUICK_PREFIX) {
            if triage.is_some() {
                break;
            }
            triage = Some(Triage::Simple);
            rest = after;
        } else if let Some(after) = strip_prefix_word(rest, PLAN_PREFIX) {
            if triage.is_some() {
                break;
            }
            triage = Some(Triage::Multi);
            rest = after;
        } else if let Some(after) = strip_prefix_word(rest, LIGHT_PREFIX) {
            if tier.is_some() {
                break;
            }
            tier = Some(EffortTier::Light);
            rest = after;
        } else if let Some(after) = strip_prefix_word(rest, HEAVY_PREFIX) {
            if tier.is_some() {
                break;
            }
            tier = Some(EffortTier::Heavy);
            rest = after;
        } else if let Some(after) = strip_prefix_word(rest, BUG_PREFIX) {
            if bug {
                break;
            }
            bug = true;
            rest = after;
        } else if best_of.is_none()
            && let Some((count, after)) = [(2, "!best2"), (3, "!best3"), (4, "!best4")]
                .into_iter()
                .find_map(|(count, word)| strip_prefix_word(rest, word).map(|after| (count, after)))
        {
            best_of = Some(count);
            rest = after;
        } else {
            break;
        }
    }

    Overrides {
        triage,
        tier,
        bug,
        rest,
        best_of,
    }
}

/// `!quick` / `!plan` at the very start (case-insensitive, then whitespace or the end),
/// optionally combined with `!light` / `!heavy`. Returns the forced triage and the task without
/// any parsed override prefixes.
pub fn override_of(task: &str) -> Option<(Triage, &str)> {
    let parsed = overrides_of(task);
    parsed.triage.map(|triage| (triage, parsed.rest))
}

/// The triage word, if the whole answer is exactly `simple` or `multi` (case, surrounding
/// whitespace, quotes, backticks and a final full stop are ignored).
pub fn parse_triage_word(answer: &str) -> Option<Triage> {
    parse_kind(trim_triage(answer))
}

fn trim_triage(answer: &str) -> &str {
    answer
        .trim()
        .trim_matches(|c: char| c == '`' || c == '"' || c == '\'' || c == '*')
        .trim_end_matches('.')
        .trim()
}

fn parse_kind(word: &str) -> Option<Triage> {
    if word.eq_ignore_ascii_case("simple") {
        Some(Triage::Simple)
    } else if word.eq_ignore_ascii_case("multi") {
        Some(Triage::Multi)
    } else {
        None
    }
}

fn parse_triage(answer: &str) -> Option<(Triage, EffortTier)> {
    let text = trim_triage(answer);
    if text.contains(['\r', '\n']) {
        return None;
    }
    let mut words = text.split_whitespace();
    let kind = parse_kind(words.next()?)?;
    let tier = match words.next() {
        Some(word) => word.parse().ok()?,
        None => EffortTier::Standard,
    };
    if words.next().is_some() {
        return None;
    }
    Some((kind, tier))
}

const TRIAGE_REASK: &str = "That was not a valid answer. Reply on one line with a kind \
    (simple or multi), a space, and an effort tier (light, standard, or heavy).";

/// Decide whether `task` is simple or needs a plan. Overrides make no call at all.
pub async fn triage(
    orchestrator: &impl Orchestrator,
    task: &str,
) -> Result<TriageDecision, OrchestratorError> {
    let overrides = overrides_of(task);
    if let Some(triage) = overrides.triage {
        return Ok(TriageDecision {
            triage,
            source: TriageSource::Override,
            tier: overrides.tier.unwrap_or_default(),
            task: overrides.rest.to_owned(),
        });
    }
    let prompt = render_triage(&TriageInput {
        task: overrides.rest,
    })?;
    let first = succeeded(
        orchestrator
            .ask_for_role(RunRole::Triage, prompt, None, None, EffortTier::Light)
            .await?,
    )?;
    let first_text = first.text.clone().unwrap_or_default();
    let (kind, tier) = match parse_triage(&first_text) {
        Some(decision) => decision,
        None => {
            let again = succeeded(
                orchestrator
                    .ask_for_role(
                        RunRole::Triage,
                        TRIAGE_REASK.to_owned(),
                        None,
                        first.session_id.clone(),
                        EffortTier::Light,
                    )
                    .await?,
            )?;
            let text = again.text.unwrap_or_default();
            parse_triage(&text).ok_or_else(|| OrchestratorError::BadTriage {
                answer: clip(&text, 200),
            })?
        }
    };
    Ok(TriageDecision {
        triage: kind,
        tier: overrides.tier.unwrap_or(tier),
        source: TriageSource::Orchestrator,
        task: overrides.rest.to_owned(),
    })
}

/// Ask for a plan, validate it, and re-ask once with the problems if it is missing or invalid.
pub async fn plan(
    orchestrator: &impl Orchestrator,
    input: &PlanInput<'_>,
) -> Result<PlanOutcome, OrchestratorError> {
    let schema = swarm_core::plan_json_schema();
    let prompt = render_plan(input)?;
    let first = succeeded(
        orchestrator
            .ask_for_role(
                RunRole::Plan,
                prompt,
                Some(schema.clone()),
                None,
                EffortTier::Heavy,
            )
            .await?,
    )?;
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
    let second = succeeded(
        orchestrator
            .ask_for_role(
                RunRole::Plan,
                reask,
                Some(schema),
                session,
                EffortTier::Heavy,
            )
            .await?,
    )?;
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

fn answer_outcome(
    role: RunRole,
    answer: &Answer,
    selection: Option<&serde_json::Value>,
) -> RunOutcome {
    if answer.status != RunStatus::Success {
        return crate::dispatch::run_outcome(&answer.status);
    }
    let passed = match role {
        RunRole::Triage => answer.text.as_deref().and_then(parse_triage).is_some(),
        RunRole::Plan => plan_from(answer).is_ok(),
        RunRole::Review => match selection {
            Some(allowed) => crate::best_of::selection_from(answer, allowed).is_ok(),
            None => crate::review::review_from(answer)
                .is_ok_and(|review| review.verdict == crate::review::Verdict::Pass),
        },
        RunRole::Worker => true,
    };
    if passed {
        RunOutcome::Passed
    } else {
        RunOutcome::Rejected
    }
}

pub(crate) fn succeeded(answer: Answer) -> Result<Answer, OrchestratorError> {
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

/// Detached checkouts shared by questions for one runner.
pub struct OrchestratorCheckouts {
    worktrees: Arc<Worktrees>,
    db: PathBuf,
    available: Mutex<Vec<PooledCheckout>>,
}

struct PooledCheckout {
    worktree: DetachedWorktree,
    owner: Option<(TaskId, AgentId)>,
    reusable: bool,
}

impl PooledCheckout {
    async fn remove(&self, worktrees: &Worktrees, store: &mut Store) -> Result<bool, StoreError> {
        let path = self.worktree.path.display();
        let result = worktrees.remove_detached(&self.worktree).await;
        let (kind, message) = match &result {
            Ok(()) => ("worktree", format!("orchestrator worktree removed: {path}")),
            Err(err) => (
                "error",
                format!("orchestrator worktree not removed: {path}: {err}"),
            ),
        };
        store.add_event(
            kind,
            self.owner.as_ref().map(|(task, _)| *task),
            self.owner.as_ref().map(|(_, agent)| agent),
            &message,
        )?;
        Ok(result.is_ok())
    }
}

/// A question has exclusive use of its checkout until its final reset has finished.
struct CheckoutLease<'a> {
    pool: &'a OrchestratorCheckouts,
    checkout: Option<PooledCheckout>,
}

impl Drop for CheckoutLease<'_> {
    fn drop(&mut self) {
        if let Some(checkout) = self.checkout.take() {
            self.pool.available().push(checkout);
        }
    }
}

impl OrchestratorCheckouts {
    /// Use the runner's worktree manager and event log.
    pub fn new(worktrees: Arc<Worktrees>, db: PathBuf) -> Self {
        Self {
            worktrees,
            db,
            available: Mutex::default(),
        }
    }

    fn available(&self) -> MutexGuard<'_, Vec<PooledCheckout>> {
        self.available
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lease(&self, checkout: PooledCheckout) -> CheckoutLease<'_> {
        CheckoutLease {
            pool: self,
            checkout: Some(checkout),
        }
    }

    fn take_reusable(&self) -> Option<CheckoutLease<'_>> {
        let mut available = self.available();
        let index = available.iter().rposition(|checkout| checkout.reusable)?;
        let mut checkout = available.swap_remove(index);
        // A dropped question still returns the checkout for shutdown cleanup.
        checkout.reusable = false;
        Some(self.lease(checkout))
    }

    pub(crate) async fn recover(&self, repo: &Path, store: &mut Store) -> Result<(), StoreError> {
        match self.worktrees.abandoned_detached(repo).await {
            Ok(worktrees) => {
                let mut result = Ok(());
                for worktree in worktrees {
                    let mut lease = self.lease(PooledCheckout {
                        worktree,
                        owner: None,
                        reusable: false,
                    });
                    result = self.remove_lease(&mut lease, store).await.and(result);
                }
                result
            }
            Err(err) => {
                store.add_event(
                    "warning",
                    None,
                    None,
                    &format!("could not find abandoned orchestrator worktrees: {err}"),
                )?;
                Ok(())
            }
        }
    }

    async fn remove_lease(
        &self,
        lease: &mut CheckoutLease<'_>,
        store: &mut Store,
    ) -> Result<(), StoreError> {
        if let Some(checkout) = &lease.checkout
            && checkout.remove(&self.worktrees, store).await?
        {
            lease.checkout = None;
        }
        Ok(())
    }

    /// Remove all checkouts after the runner has waited for its questions to finish.
    pub async fn cleanup(&self, store: &mut Store) -> Result<(), StoreError> {
        let mut available = std::mem::take(&mut *self.available());
        for checkout in &mut available {
            checkout.reusable = false;
        }
        let pending = available
            .into_iter()
            .map(|checkout| self.lease(checkout))
            .collect::<Vec<_>>();
        let mut result = Ok(());
        for mut lease in pending {
            result = self.remove_lease(&mut lease, store).await.and(result);
        }
        result
    }
}

impl Drop for OrchestratorCheckouts {
    fn drop(&mut self) {
        let checkouts = std::mem::take(
            self.available
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if checkouts.is_empty() {
            return;
        }
        let root = self.worktrees.root().to_path_buf();
        let db = self.db.clone();
        // The caller's runtime may itself be shutting down. Join a cleanup thread with its
        // own runtime so Git can finish even when dropped from a current-thread runtime.
        let thread = std::thread::Builder::new()
            .name("swarm-orchestrator-cleanup".into())
            .spawn(move || {
                // A worker may still hold the old manager's gate while its runtime is
                // dropping it. These removals only touch this pool's own checkouts.
                let worktrees = Worktrees::new(root).map_err(std::io::Error::other)?;
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let mut store = Store::open(&db);
                    for checkout in checkouts {
                        match &mut store {
                            Ok(store) => {
                                if let Err(err) = checkout.remove(&worktrees, store).await {
                                    eprintln!("could not log orchestrator worktree cleanup: {err}");
                                }
                            }
                            Err(err) => {
                                eprintln!("could not open orchestrator worktree event log: {err}");
                                if let Err(err) =
                                    worktrees.remove_detached(&checkout.worktree).await
                                {
                                    eprintln!(
                                        "orchestrator worktree not removed: {}: {err}",
                                        checkout.worktree.path.display()
                                    );
                                }
                            }
                        }
                    }
                });
                Ok::<_, std::io::Error>(())
            });
        match thread.map(|thread| thread.join()) {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) | Err(err) => {
                eprintln!("could not start orchestrator worktree cleanup: {err}")
            }
            Ok(Err(_)) => eprintln!("orchestrator worktree cleanup thread stopped"),
        }
    }
}

/// Where questions run and how their worktree events are attributed.
pub struct OrchestratorCheckout<'a> {
    /// Shared checkout pool for this runner.
    pub pool: &'a OrchestratorCheckouts,
    /// The game's main checkout.
    pub repo: &'a Path,
    /// Local branch to snapshot for each question.
    pub target: &'a str,
    /// Deadline for the provider process.
    pub timeout: Duration,
    /// Task being triaged, planned or reviewed.
    pub task: TaskId,
    /// Agent answering the question.
    pub agent: &'a AgentId,
}

impl<'a> CliOrchestrator<'a> {
    /// Ask through `provider`, leasing a detached checkout for each question.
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

    async fn discard(
        &self,
        store: &mut Store,
        lease: &mut CheckoutLease<'_>,
        err: &GitError,
    ) -> Result<(), StoreError> {
        let warning = if let Some(checkout) = &lease.checkout {
            self.log(
                store,
                "warning",
                &format!(
                    "could not reset orchestrator worktree {}: {err}",
                    checkout.worktree.path.display()
                ),
            )
        } else {
            Ok(())
        };
        self.checkout
            .pool
            .remove_lease(lease, store)
            .await
            .and(warning)
    }

    async fn acquire(&self, store: &mut Store) -> Result<CheckoutLease<'_>, ProviderError> {
        let checkout = &self.checkout;
        let pool = checkout.pool;
        if let Some(mut lease) = pool.take_reusable()
            && let Some(entry) = &mut lease.checkout
        {
            match pool
                .worktrees
                .refresh_detached(&mut entry.worktree, checkout.target)
                .await
            {
                Ok(()) => return Ok(lease),
                Err(err) => self
                    .discard(store, &mut lease, &err)
                    .await
                    .map_err(worktree_error)?,
            }
        }
        let worktree = pool
            .worktrees
            .create_detached(checkout.repo, checkout.target)
            .await
            .map_err(worktree_error)?;
        let path = worktree.path.display();
        let created = self.log(
            store,
            "worktree",
            &format!("created orchestrator worktree {path}"),
        );
        let mut lease = pool.lease(PooledCheckout {
            worktree,
            owner: Some((checkout.task, checkout.agent.clone())),
            reusable: false,
        });
        if let Some(entry) = &lease.checkout
            && let Err(err) = pool.worktrees.reset_detached(&entry.worktree).await
        {
            self.discard(store, &mut lease, &err)
                .await
                .map_err(worktree_error)?;
            return Err(worktree_error(err));
        }
        created.map_err(worktree_error)?;
        Ok(lease)
    }
}

async fn checkout_changes(worktree: &DetachedWorktree) -> Result<Vec<String>, GitError> {
    worktree.validate()?;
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
        tier: EffortTier,
    ) -> Result<Answer, ProviderError> {
        self.run_question(None, prompt, schema, resume, tier).await
    }

    async fn ask_for_role(
        &self,
        role: RunRole,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
        tier: EffortTier,
    ) -> Result<Answer, ProviderError> {
        self.run_question(Some(role), prompt, schema, resume, tier)
            .await
    }
}

impl CliOrchestrator<'_> {
    async fn run_question(
        &self,
        role: Option<RunRole>,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
        tier: EffortTier,
    ) -> Result<Answer, ProviderError> {
        let checkout = &self.checkout;
        let mut store = Store::open(&checkout.pool.db).map_err(worktree_error)?;
        let mut lease = self.acquire(&mut store).await?;
        let entry = lease
            .checkout
            .as_mut()
            .ok_or_else(|| worktree_error("missing checkout"))?;
        let selection = schema
            .as_ref()
            .and_then(crate::best_of::allowed_candidates)
            .cloned();
        let request = RunRequest {
            tier,
            prompt,
            worktree: entry.worktree.path.clone(),
            read_only: true,
            resume,
            output_schema: schema,
            timeout: checkout.timeout,
        };
        // Nobody watches the live events of an orchestrator question.
        let (events, _) = mpsc::channel(1);
        let cancel = self.cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let attempt = role
            .map(|role| {
                let spec = store.subtask_spec(checkout.task)?;
                let task_type =
                    task_type_of(spec.as_ref().map_or(&[], |spec| spec.owns.as_slice()));
                store.start_attempt(
                    checkout.task,
                    checkout.agent,
                    role,
                    tier,
                    &task_type,
                    swarm_core::Timestamp::now(),
                )
            })
            .transpose()
            .map_err(worktree_error)?;
        let summary = driver::run(self.provider, self.ctx, request, events, cancel).await;
        crate::dispatch::record_run(
            &store,
            checkout.task,
            checkout.agent,
            tier,
            attempt,
            summary.as_ref().ok().and_then(|run| run.usage.clone()),
        );
        let answer = summary.map(|summary| Answer {
            status: summary.status,
            session_id: summary.session_id,
            text: summary.final_text,
            structured: summary.structured,
        });
        let recorded = match (attempt, role) {
            (Some(id), Some(role)) => {
                let outcome = answer.as_ref().map_or(RunOutcome::RunFailed, |answer| {
                    answer_outcome(role, answer, selection.as_ref())
                });
                store.finish_attempt(id, outcome, swarm_core::Timestamp::now())
            }
            _ => Ok(()),
        };
        // Finish both steps even when the provider fails, times out, or is cancelled.
        let inspection = self.inspect(&mut store, &entry.worktree).await;
        match checkout
            .pool
            .worktrees
            .reset_detached(&entry.worktree)
            .await
        {
            Ok(()) => entry.reusable = true,
            Err(err) => self
                .discard(&mut store, &mut lease, &err)
                .await
                .map_err(worktree_error)?,
        }
        inspection.map_err(worktree_error)?;
        recorded.map_err(worktree_error)?;
        let answer = answer?;
        if answer.status == RunStatus::Success {
            self.had_success
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(answer)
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
        assert_eq!(override_of("!light fix x"), None);
        assert_eq!(
            override_of("!heavy !plan add y"),
            Some((Triage::Multi, "add y"))
        );
    }

    #[test]
    fn overrides_of_parses_triage_and_tier_in_either_order() {
        assert_eq!(
            overrides_of("!light fix x"),
            Overrides {
                best_of: None,
                triage: None,
                tier: Some(EffortTier::Light),
                bug: false,
                rest: "fix x",
            }
        );
        assert_eq!(
            overrides_of("!heavy !plan add y"),
            Overrides {
                best_of: None,
                triage: Some(Triage::Multi),
                tier: Some(EffortTier::Heavy),
                bug: false,
                rest: "add y",
            }
        );
        assert_eq!(
            overrides_of("!PLAN   !Heavy add y"),
            Overrides {
                best_of: None,
                triage: Some(Triage::Multi),
                tier: Some(EffortTier::Heavy),
                bug: false,
                rest: "add y",
            }
        );
        assert_eq!(
            overrides_of("!quick !plan x"),
            Overrides {
                best_of: None,
                triage: Some(Triage::Simple),
                tier: None,
                bug: false,
                rest: "!plan x",
            }
        );
        assert_eq!(
            overrides_of("!light !heavy x"),
            Overrides {
                best_of: None,
                triage: None,
                tier: Some(EffortTier::Light),
                bug: false,
                rest: "!heavy x",
            }
        );
        assert_eq!(
            overrides_of("!lightweight x"),
            Overrides {
                best_of: None,
                triage: None,
                tier: None,
                bug: false,
                rest: "!lightweight x",
            }
        );
        assert_eq!(
            overrides_of("!bug !quick fix crash"),
            Overrides {
                triage: Some(Triage::Simple),
                tier: None,
                bug: true,
                rest: "fix crash",
                best_of: None,
            }
        );
        assert_eq!(
            overrides_of(""),
            Overrides {
                best_of: None,
                triage: None,
                tier: None,
                bug: false,
                rest: "",
            }
        );
        assert_eq!(
            overrides_of("!heavy"),
            Overrides {
                best_of: None,
                triage: None,
                tier: Some(EffortTier::Heavy),
                bug: false,
                rest: "",
            }
        );
    }

    #[test]
    fn triage_accepts_two_words_or_the_legacy_kind() {
        assert_eq!(
            parse_triage("simple light"),
            Some((Triage::Simple, EffortTier::Light))
        );
        assert_eq!(
            parse_triage(" `MuLTi HeAvY` "),
            Some((Triage::Multi, EffortTier::Heavy))
        );
        assert_eq!(
            parse_triage("simple."),
            Some((Triage::Simple, EffortTier::Standard))
        );
        for bad in [
            "simple light more",
            "multi medium",
            "simple\nlight",
            "light",
            "simple: light",
        ] {
            assert_eq!(parse_triage(bad), None, "{bad:?}");
        }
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
