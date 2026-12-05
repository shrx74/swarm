//! Review a planned subtask's diff and check results against its acceptance criteria.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swarm_core::{EffortTier, SessionId};
use swarm_providers::RunStatus;
use swarm_store::RunRole;

use crate::orchestrator::{Answer, Orchestrator, OrchestratorError, strip_fence};
use crate::prompts::{ReviewInput, render_review};

const MAX_REASONS: usize = 20;
const MAX_REASON_CHARS: usize = 500;

/// The orchestrator's decision on the subtask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// The subtask meets its acceptance criteria and checks passed.
    Pass,
    /// The subtask needs changes.
    Fail,
}

/// The orchestrator's decision and supporting feedback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    /// The typed pass or fail decision.
    pub verdict: Verdict,
    /// Feedback explaining the decision. Required to contain reasons for a failure.
    pub reasons: Vec<String>,
}

/// A validated review and the conversation it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewOutcome {
    /// The review.
    pub review: Review,
    /// The latest known conversation ID.
    pub session_id: Option<SessionId>,
    /// How many answers it took (1 or 2).
    pub attempts: u32,
}

/// Why the orchestrator could not give a usable review.
#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    /// The prompt or provider run failed.
    #[error(transparent)]
    Orchestrator(#[from] OrchestratorError),
    /// Two reviews in a row were missing or invalid.
    #[error("the orchestrator's review was rejected twice: {reason}")]
    InvalidReview {
        /// The last validation error.
        reason: String,
    },
}

/// Schema for provider structured output. Feedback limits are enforced when reading the answer.
pub fn review_json_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "reasons"],
        "properties": {
            "verdict": { "type": "string", "enum": ["pass", "fail"] },
            "reasons": {
                "type": "array",
                "items": { "type": "string" },
                "description": format!(
                    "At most {MAX_REASONS} reasons, each at most {MAX_REASON_CHARS} characters. \
                     Include at least one reason for a fail verdict."
                )
            }
        }
    })
}

/// Ask for a review, and re-ask once with the validation problem if the answer is invalid.
pub async fn review(
    orchestrator: &impl Orchestrator,
    input: &ReviewInput<'_>,
    resume: Option<SessionId>,
) -> Result<ReviewOutcome, ReviewError> {
    let prompt = render_review(input).map_err(OrchestratorError::from)?;
    let schema = review_json_schema();
    let first = ask(orchestrator, prompt.clone(), schema.clone(), resume.clone()).await?;
    let session_id = first.session_id.clone().or(resume);
    let reason = match review_from(&first) {
        Ok(review) => {
            return Ok(ReviewOutcome {
                review,
                session_id,
                attempts: 1,
            });
        }
        Err(reason) => reason,
    };

    let reask = format!(
        "Your review was rejected:\n{reason}\n\nAnswer again with the corrected review: one JSON \
         object matching the schema, nothing else."
    );
    // If the provider did not report a conversation we can resume, include the original input.
    let reask = if session_id.is_some() {
        reask
    } else {
        format!("{prompt}\n\n{reask}")
    };
    let second = ask(orchestrator, reask, schema, session_id.clone()).await?;
    let session_id = second.session_id.clone().or(session_id);
    let review = review_from(&second).map_err(|reason| ReviewError::InvalidReview { reason })?;

    Ok(ReviewOutcome {
        review,
        session_id,
        attempts: 2,
    })
}

async fn ask(
    orchestrator: &impl Orchestrator,
    prompt: String,
    schema: Value,
    resume: Option<SessionId>,
) -> Result<Answer, OrchestratorError> {
    let answer = orchestrator
        .ask_for_role(
            RunRole::Review,
            prompt,
            Some(schema),
            resume,
            EffortTier::Heavy,
        )
        .await?;
    match answer.status {
        RunStatus::Success => Ok(answer),
        RunStatus::RateLimited { reset_at } => Err(OrchestratorError::RateLimited { reset_at }),
        RunStatus::TimedOut => Err(OrchestratorError::RunFailed("timed out".into())),
        RunStatus::Cancelled => Err(OrchestratorError::RunFailed("cancelled".into())),
        RunStatus::Failed { mut reason } => {
            if let Some((end, _)) = reason.char_indices().nth(500) {
                reason.truncate(end);
            }
            Err(OrchestratorError::RunFailed(reason))
        }
    }
}

pub(crate) fn review_from(answer: &Answer) -> Result<Review, String> {
    let parsed = match &answer.structured {
        Some(value) if value.is_object() => serde_json::from_value(value.clone()),
        Some(_) => return Err("structured review must be a JSON object".into()),
        None => match answer.text.as_deref().map(strip_fence) {
            Some(text) if text.starts_with('{') => serde_json::from_str(text),
            _ => return Err("no JSON review object in the answer".into()),
        },
    };
    let mut review: Review = parsed.map_err(|err| {
        let problem: String = err.to_string().chars().take(2_000).collect();
        format!("not valid review JSON: {problem}")
    })?;
    if review.verdict == Verdict::Fail && review.reasons.is_empty() {
        return Err("a fail verdict requires at least one reason".into());
    }
    if review.reasons.len() > MAX_REASONS {
        return Err(format!(
            "a review may contain at most {MAX_REASONS} reasons"
        ));
    }
    for reason in &mut review.reasons {
        if let Some((end, _)) = reason.char_indices().nth(MAX_REASON_CHARS) {
            reason.truncate(end);
        }
    }
    Ok(review)
}
