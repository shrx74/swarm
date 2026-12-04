//! M4.2 / M4.3b: triage and plans through the orchestrator, re-asked once when invalid.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use swarm_core::{AgentId, PlanKind, SessionId};
use swarm_engine::orchestrator::{plan, triage};
use swarm_engine::{
    Answer, CliOrchestrator, Orchestrator, OrchestratorError, PlanInput, Triage, TriageSource,
};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_providers::{ProviderError, RunStatus};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

/// Replays scripted answers and records every question.
struct Scripted {
    answers: Mutex<Vec<Answer>>,
    asked: Mutex<Vec<(String, bool, Option<SessionId>)>>,
}

impl Scripted {
    fn new(mut answers: Vec<Answer>) -> Self {
        answers.reverse();
        Self {
            answers: Mutex::new(answers),
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<(String, bool, Option<SessionId>)> {
        self.asked.lock().unwrap().clone()
    }
}

impl Orchestrator for Scripted {
    async fn ask(
        &self,
        prompt: String,
        schema: Option<serde_json::Value>,
        resume: Option<SessionId>,
    ) -> Result<Answer, ProviderError> {
        self.asked
            .lock()
            .unwrap()
            .push((prompt, schema.is_some(), resume));
        Ok(self
            .answers
            .lock()
            .unwrap()
            .pop()
            .expect("no scripted answer left"))
    }
}

fn session() -> SessionId {
    SessionId::new("conv-1").unwrap()
}

fn text(t: &str) -> Answer {
    Answer {
        status: RunStatus::Success,
        session_id: Some(session()),
        text: Some(t.to_owned()),
        structured: None,
    }
}

fn structured(v: serde_json::Value) -> Answer {
    Answer {
        status: RunStatus::Success,
        session_id: Some(session()),
        text: Some("done".into()),
        structured: Some(v),
    }
}

fn good_plan() -> serde_json::Value {
    json!({
        "kind": "multi",
        "subtasks": [
            {"id": "s1", "title": "Types", "prompt": "Add shop types", "owns": ["src/shared/Types.luau"],
             "acceptance": ["types compile"]},
            {"id": "s2", "title": "Server", "prompt": "Validate purchases", "owns": ["src/server/Shop/**"],
             "depends_on": ["s1"], "acceptance": ["purchases validated server-side"]}
        ]
    })
}

fn input() -> PlanInput<'static> {
    PlanInput {
        task: "add a shop with server validation",
        profile_name: "roblox",
        checks: vec!["selene src".into()],
    }
}

#[tokio::test]
async fn overrides_skip_the_orchestrator() {
    let o = Scripted::new(vec![]);
    let d = triage(&o, "!quick fix the button").await.unwrap();
    assert_eq!(
        (d.triage, d.source, d.task.as_str()),
        (Triage::Simple, TriageSource::Override, "fix the button")
    );
    let d = triage(&o, "!plan shop and ui").await.unwrap();
    assert_eq!(d.triage, Triage::Multi);
    assert!(o.asked().is_empty());
}

#[tokio::test]
async fn triage_asks_once_without_a_schema() {
    let o = Scripted::new(vec![text("multi")]);
    let d = triage(&o, "add a shop").await.unwrap();
    assert_eq!(
        (d.triage, d.source),
        (Triage::Multi, TriageSource::Orchestrator)
    );
    let asked = o.asked();
    assert_eq!(asked.len(), 1);
    assert!(!asked[0].1, "triage never sends a schema");
    assert!(asked[0].0.contains("add a shop"));
}

#[tokio::test]
async fn a_rambling_triage_answer_is_reasked_once_in_the_same_conversation() {
    let o = Scripted::new(vec![text("I think this is simple."), text("simple")]);
    let d = triage(&o, "fix the button").await.unwrap();
    assert_eq!(d.triage, Triage::Simple);
    let asked = o.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].2, Some(session()));

    let o = Scripted::new(vec![text("hmm"), text("both?")]);
    let err = triage(&o, "fix the button").await.unwrap_err();
    assert!(matches!(err, OrchestratorError::BadTriage { .. }), "{err}");
}

#[tokio::test]
async fn a_valid_plan_is_accepted_first_time() {
    let o = Scripted::new(vec![structured(good_plan())]);
    let out = plan(&o, &input()).await.unwrap();
    assert_eq!(out.attempts, 1);
    assert_eq!(out.plan.kind, PlanKind::Multi);
    assert_eq!(out.plan.subtasks.len(), 2);
    assert!(o.asked()[0].1, "plans send the schema");
}

#[tokio::test]
async fn an_invalid_plan_is_reasked_with_the_problems_then_accepted() {
    let mut bad = good_plan();
    bad["subtasks"][1]["depends_on"] = json!(["nope"]);
    let o = Scripted::new(vec![structured(bad), structured(good_plan())]);
    let out = plan(&o, &input()).await.unwrap();
    assert_eq!(out.attempts, 2);
    let asked = o.asked();
    assert_eq!(
        asked[1].2,
        Some(session()),
        "re-ask continues the conversation"
    );
    assert!(asked[1].0.contains("nope"), "{}", asked[1].0);
    assert!(asked[1].1);
}

#[tokio::test]
async fn two_bad_plans_fail_visibly() {
    let o = Scripted::new(vec![
        text("sorry, no plan"),
        structured(json!({"kind": "multi"})),
    ]);
    let err = plan(&o, &input()).await.unwrap_err();
    let OrchestratorError::InvalidPlan { reason } = &err else {
        panic!("{err}");
    };
    assert!(reason.contains("subtasks"), "{reason}");
}

#[tokio::test]
async fn a_plan_in_a_fenced_final_message_is_used_when_there_is_no_structured_output() {
    let body = format!("```json\n{}\n```", good_plan());
    let o = Scripted::new(vec![text(&body)]);
    assert_eq!(plan(&o, &input()).await.unwrap().attempts, 1);
}

#[tokio::test]
async fn a_usage_limit_is_reported_as_such() {
    let limited = Answer {
        status: RunStatus::RateLimited { reset_at: None },
        session_id: None,
        text: None,
        structured: None,
    };
    let o = Scripted::new(vec![limited]);
    let err = plan(&o, &input()).await.unwrap_err();
    assert!(
        matches!(err, OrchestratorError::RateLimited { .. }),
        "{err}"
    );
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake(tag: &str, args: &[&str]) -> (Temp, FakeProvider, AgentContext) {
    let tmp =
        Temp(std::env::temp_dir().join(format!("swarm orchestrator {tag} {}", std::process::id())));
    let _ = std::fs::remove_dir_all(&tmp.0);
    std::fs::create_dir_all(&tmp.0).unwrap();
    let exe = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(args.to_vec());
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let profile = app
        .ensure_profile(&AgentId::new("orch").unwrap(), provider.kind)
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    (tmp, provider, ctx)
}

#[tokio::test]
async fn the_cli_orchestrator_returns_a_structured_plan_from_a_real_process() {
    let plan_json = good_plan().to_string();
    let (tmp, provider, ctx) = fake("plan", &["--structured", &plan_json]);
    let o = CliOrchestrator::new(
        &provider,
        &ctx,
        tmp.0.clone(),
        Duration::from_secs(30),
        CancellationToken::new(),
    );
    let out = plan(&o, &input()).await.unwrap();
    assert_eq!(out.attempts, 1);
    assert_eq!(out.plan.subtasks[1].depends_on, ["s1"]);
}

#[tokio::test]
async fn the_cli_orchestrator_fails_visibly_when_the_process_fails() {
    let (tmp, provider, ctx) = fake("fail", &["--exit-code", "1"]);
    let o = CliOrchestrator::new(
        &provider,
        &ctx,
        tmp.0.clone(),
        Duration::from_secs(30),
        CancellationToken::new(),
    );
    let err = triage(&o, "fix the button").await.unwrap_err();
    assert!(matches!(err, OrchestratorError::RunFailed(_)), "{err}");
}
