//! M4.5: structured review of a planned subtask.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use swarm_core::{AgentId, SessionId, Timestamp};
use swarm_engine::{
    Answer, CliOrchestrator, Orchestrator, OrchestratorError, Review, ReviewError, ReviewInput,
    Verdict, review, review_json_schema,
};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_providers::{ProviderError, RunStatus};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Question {
    prompt: String,
    schema: Option<Value>,
    resume: Option<SessionId>,
}

struct Scripted {
    answers: Mutex<VecDeque<Answer>>,
    asked: Mutex<Vec<Question>>,
}

impl Scripted {
    fn new(answers: Vec<Answer>) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl Orchestrator for Scripted {
    async fn ask(
        &self,
        prompt: String,
        schema: Option<Value>,
        resume: Option<SessionId>,
    ) -> Result<Answer, ProviderError> {
        self.asked.lock().unwrap().push(Question {
            prompt,
            schema,
            resume,
        });
        Ok(self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("no scripted answer left"))
    }
}

fn session() -> SessionId {
    SessionId::new("review-session").unwrap()
}

fn message(text: &str) -> Answer {
    Answer {
        status: RunStatus::Success,
        session_id: Some(session()),
        text: Some(text.to_owned()),
        structured: None,
    }
}

fn structured(value: Value) -> Answer {
    Answer {
        structured: Some(value),
        ..message("done")
    }
}

fn input(acceptance: &[String]) -> ReviewInput<'_> {
    ReviewInput {
        acceptance,
        diff: "+validate_purchase()",
        checks_summary: "selene: PASS",
    }
}

#[tokio::test]
async fn a_pass_uses_the_rendered_prompt_and_required_schema() {
    let o = Scripted::new(vec![structured(json!({"verdict": "pass", "reasons": []}))]);
    let plan_session = SessionId::new("plan-session").unwrap();
    let out = review(
        &o,
        &input(&["Reject invalid purchases".into()]),
        Some(plan_session.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        out.review,
        Review {
            verdict: Verdict::Pass,
            reasons: vec![],
        }
    );
    assert_eq!(out.attempts, 1);
    assert_eq!(out.session_id, Some(session()));
    let asked = o.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].resume, Some(plan_session));
    assert!(asked[0].prompt.contains("Reject invalid purchases"));
    assert!(asked[0].prompt.contains("+validate_purchase()"));
    assert!(asked[0].prompt.contains("selene: PASS"));
    let schema = asked[0].schema.as_ref().unwrap();
    assert_eq!(schema, &review_json_schema());
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["verdict", "reasons"]));
}

#[tokio::test]
async fn a_fail_returns_its_reasons_and_clips_long_unicode_feedback() {
    let reason = "🦀".repeat(501);
    let o = Scripted::new(vec![structured(json!({
        "verdict": "fail",
        "reasons": ["Missing balance validation", reason],
    }))]);
    let out = review(&o, &input(&[]), None).await.unwrap();
    assert_eq!(out.attempts, 1);
    assert_eq!(out.review.verdict, Verdict::Fail);
    assert_eq!(
        out.review.reasons,
        ["Missing balance validation".into(), "🦀".repeat(500)]
    );
}

#[tokio::test]
async fn a_fail_without_reasons_is_reasked_in_the_same_conversation() {
    let first = Answer {
        text: Some(r#"{"verdict":"pass","reasons":[]}"#.into()),
        ..structured(json!({"verdict": "fail", "reasons": []}))
    };
    let second = Answer {
        session_id: None,
        ..structured(json!({"verdict": "fail", "reasons": ["Missing balance validation"]}))
    };
    let o = Scripted::new(vec![first, second]);
    let out = review(&o, &input(&[]), None).await.unwrap();
    assert_eq!(out.attempts, 2);
    assert_eq!(out.session_id, Some(session()));
    assert_eq!(out.review.verdict, Verdict::Fail);
    assert_eq!(out.review.reasons, ["Missing balance validation"]);
    let asked = o.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].resume, Some(session()));
    assert_eq!(asked[1].schema, asked[0].schema);
    assert!(asked[1].prompt.contains("requires at least one reason"));
}

#[tokio::test]
async fn two_garbage_answers_fail_visibly() {
    let o = Scripted::new(vec![message("looks good"), message("{broken")]);
    let err = review(&o, &input(&[]), None).await.unwrap_err();
    assert!(matches!(
        err,
        ReviewError::InvalidReview { reason } if reason.contains("not valid review JSON")
    ));
    assert_eq!(o.asked.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn malformed_objects_and_too_many_reasons_are_rejected() {
    for (value, problem) in [
        (json!({"verdict": "pass"}), "missing field `reasons`"),
        (
            json!({"verdict": "pass", "reasons": [], "extra": true}),
            "unknown field `extra`",
        ),
        (json!(["pass", []]), "must be a JSON object"),
        (
            json!({"verdict": "fail", "reasons": vec!["Missing check"; 21]}),
            "at most 20 reasons",
        ),
    ] {
        let answer = structured(value);
        let o = Scripted::new(vec![answer.clone(), answer]);
        let err = review(&o, &input(&[]), None).await.unwrap_err();
        assert!(matches!(
            err,
            ReviewError::InvalidReview { reason } if reason.contains(problem)
        ));
    }
}

#[tokio::test]
async fn run_errors_are_reported_without_a_reask() {
    let reset_at = Some(Timestamp::now());
    let o = Scripted::new(vec![Answer {
        status: RunStatus::RateLimited { reset_at },
        ..message("")
    }]);
    let err = review(&o, &input(&[]), None).await.unwrap_err();
    assert!(matches!(
        err,
        ReviewError::Orchestrator(OrchestratorError::RateLimited { reset_at: actual })
            if actual == reset_at
    ));
    assert_eq!(o.asked.lock().unwrap().len(), 1);

    let o = Scripted::new(vec![Answer {
        status: RunStatus::Failed {
            reason: "CLI exited".into(),
        },
        ..message("")
    }]);
    let err = review(&o, &input(&[]), None).await.unwrap_err();
    assert!(matches!(
        err,
        ReviewError::Orchestrator(OrchestratorError::RunFailed(reason)) if reason == "CLI exited"
    ));
    assert_eq!(o.asked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_fenced_final_message_is_used_without_structured_output() {
    let o = Scripted::new(vec![message(
        "```json\n{\"verdict\":\"pass\",\"reasons\":[]}\n```",
    )]);
    let out = review(&o, &input(&[]), None).await.unwrap();
    assert_eq!(out.attempts, 1);
    assert_eq!(out.review.verdict, Verdict::Pass);
}

#[tokio::test]
async fn a_retry_without_a_session_keeps_the_review_input() {
    let o = Scripted::new(vec![
        Answer {
            session_id: None,
            ..message("garbage")
        },
        structured(json!({"verdict": "pass", "reasons": []})),
    ]);
    review(&o, &input(&[]), None).await.unwrap();
    let asked = o.asked.lock().unwrap();
    assert_eq!(asked[1].resume, None);
    assert!(asked[1].prompt.contains("+validate_purchase()"));
    assert!(asked[1].prompt.contains("no JSON review object"));
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn the_cli_orchestrator_reads_a_structured_review_from_the_fake_agent() {
    let tmp = Temp(std::env::temp_dir().join(format!("swarm review {}", std::process::id())));
    std::fs::create_dir(&tmp.0).unwrap();
    let exe = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
    let body = json!({"verdict": "fail", "reasons": ["Missing balance validation"]});
    let provider = FakeProvider::new(exe.to_string_lossy().into_owned())
        .with_args(["--structured", &body.to_string()]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let profile = app
        .ensure_profile(&AgentId::new("orch").unwrap(), provider.kind)
        .unwrap();
    let ctx = AgentContext::resolve(&provider, profile).unwrap();
    let o = CliOrchestrator::new(
        &provider,
        &ctx,
        tmp.0.clone(),
        Duration::from_secs(30),
        CancellationToken::new(),
    );
    let out = review(&o, &input(&[]), Some(session())).await.unwrap();
    assert_eq!(out.attempts, 1);
    assert_eq!(out.session_id, Some(session()));
    assert_eq!(out.review.verdict, Verdict::Fail);
    assert_eq!(out.review.reasons, ["Missing balance validation"]);
}
