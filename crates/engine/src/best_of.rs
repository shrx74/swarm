use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use swarm_core::{EffortTier, TaskId};
use swarm_store::{RunRole, Store, StoreError};

use crate::orchestrator::{Answer, Orchestrator, OrchestratorError, strip_fence, succeeded};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Selection {
    candidate: String,
}

pub(crate) fn selection_from(answer: &Answer, allowed: &Value) -> Result<String, String> {
    let selection: Selection = match &answer.structured {
        Some(value) => serde_json::from_value(value.clone()),
        None => serde_json::from_str(strip_fence(answer.text.as_deref().unwrap_or_default())),
    }
    .map_err(|err| format!("invalid selection JSON: {err}"))?;
    if !allowed
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == &selection.candidate))
    {
        return Err("candidate must be one of the listed IDs".into());
    }
    Ok(selection.candidate)
}

pub(crate) fn allowed_candidates(schema: &Value) -> Option<&Value> {
    schema.pointer("/properties/candidate/enum")
}

pub(crate) async fn select(
    orchestrator: &impl Orchestrator,
    prompt: String,
    candidates: &[TaskId],
) -> Result<TaskId, OrchestratorError> {
    let allowed = json!(
        candidates
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    let mut schema = json!(schemars::schema_for!(Selection));
    if let Some(candidate) = schema.pointer_mut("/properties/candidate") {
        *candidate = json!({"type": "string", "enum": allowed});
    }
    let ask = |prompt, resume| {
        orchestrator.ask_for_role(
            RunRole::Review,
            prompt,
            Some(schema.clone()),
            resume,
            EffortTier::Heavy,
        )
    };
    let first = succeeded(ask(prompt.clone(), None).await?)?;
    let id = match selection_from(&first, &allowed) {
        Ok(id) => id,
        Err(reason) => {
            let correction =
                format!("Your selection was rejected: {reason}\nReturn a corrected JSON object.");
            let reask = if first.session_id.is_some() {
                correction
            } else {
                format!("{prompt}\n\n{correction}")
            };
            let second = succeeded(ask(reask, first.session_id).await?)?;
            selection_from(&second, &allowed).map_err(|reason| {
                OrchestratorError::RunFailed(format!("selection was rejected twice: {reason}"))
            })?
        }
    };
    candidates
        .iter()
        .copied()
        .find(|candidate| candidate.to_string() == id)
        .ok_or_else(|| OrchestratorError::RunFailed("selection has no eligible candidate".into()))
}

/// Select a verified candidate for a held task. The runner merges it through its normal queue.
pub fn pick_candidate(
    store: &mut Store,
    task: TaskId,
    candidate: TaskId,
) -> Result<(), StoreError> {
    store.select_best_candidate(task, candidate, true)?;
    store.add_event(
        "best_of",
        Some(task),
        None,
        &format!("you picked {candidate}"),
    )?;
    crate::recover::reopen_parent(store, task)
}
