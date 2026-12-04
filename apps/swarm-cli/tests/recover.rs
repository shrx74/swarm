//! Task recovery through the CLI, using recorded attempts and real Git worktrees.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_core::{AgentId, ProviderKind, TaskId, TaskState};
use swarm_git::{Worktree, Worktrees, local_branch_tips};
use swarm_platform::process::{self, OutputLine, ProcessOutcome, ProcessSpec, Stream};
use swarm_store::{DB_FILE, NewAgent, Store, TaskRun};
use tokio_util::sync::CancellationToken;

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    worktree_root: PathBuf,
    id: TaskId,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("swarm recover {tag} {}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let id = Store::open(&root.join(DB_FILE))
            .unwrap()
            .add_task("edit the shop")
            .unwrap()
            .id;
        Self {
            repo: root.join("game repo"),
            worktree_root: root.join("worktrees"),
            root,
            id,
        }
    }

    fn store(&self) -> Store {
        Store::open(&self.root.join(DB_FILE)).unwrap()
    }

    fn state(&self) -> TaskState {
        self.store().task(self.id).unwrap().unwrap().state().clone()
    }

    async fn hold(&self) -> Worktree {
        std::fs::create_dir_all(&self.repo).unwrap();
        git(&self.repo, &["init", "-b", "main"]).await;
        git(
            &self.repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "initial commit",
            ],
        )
        .await;
        let wt = Worktrees::new(&self.worktree_root)
            .unwrap()
            .create(&self.repo, self.id)
            .await
            .unwrap();

        let mut store = self.store();
        let agent = AgentId::new("worker").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
            .unwrap();
        store.transition_task(self.id, TaskState::Running).unwrap();
        store
            .set_task_run(&TaskRun {
                task: self.id,
                agent,
                worktree: wt.path.clone(),
                branch: wt.branch.clone(),
                session_id: None,
            })
            .unwrap();
        store
            .transition_task(
                self.id,
                TaskState::Held {
                    reason: "needs a decision".into(),
                },
            )
            .unwrap();
        wt
    }

    fn command(&self, action: &str, id: impl ToString) -> ProcessSpec {
        ProcessSpec::new(env!("CARGO_BIN_EXE_swarm-cli"), Duration::from_secs(30))
            .arg("--data-dir")
            .arg(&self.root)
            .args(["task", action])
            .arg(id.to_string())
    }

    fn with_repo(&self, spec: ProcessSpec) -> ProcessSpec {
        spec.arg("--repo").arg(&self.repo)
    }

    fn attempt_command(&self, action: &str) -> ProcessSpec {
        self.with_repo(self.command(action, self.id))
            .arg("--worktree-root")
            .arg(&self.worktree_root)
    }

    async fn assert_attempt_removed(&self, wt: &Worktree) {
        assert!(!wt.path.exists());
        assert!(
            !local_branch_tips(&self.repo)
                .await
                .unwrap()
                .contains_key(&wt.branch)
        );
        assert!(self.store().task_run(self.id).unwrap().is_none());
    }
}

async fn run(spec: ProcessSpec) -> (ProcessOutcome, Vec<OutputLine>) {
    process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap()
}

async fn git(repo: &Path, args: &[&str]) {
    let (outcome, lines) = run(ProcessSpec::new("git", Duration::from_secs(30))
        .cwd(repo)
        .args(args))
    .await;
    assert!(outcome.success(), "git {args:?}: {lines:?}");
}

fn output(lines: &[OutputLine], stream: Stream) -> String {
    lines
        .iter()
        .filter(|line| line.stream == stream)
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn requeue_removes_the_held_attempt_and_queues_the_task() {
    let fixture = Fixture::new("requeue");
    let wt = fixture.hold().await;

    let (outcome, lines) = run(fixture.attempt_command("requeue")).await;
    assert!(outcome.success(), "{lines:?}");
    assert_eq!(
        output(&lines, Stream::Stdout),
        format!("{} is queued again.", fixture.id)
    );
    assert_eq!(fixture.state(), TaskState::Queued);
    fixture.assert_attempt_removed(&wt).await;
}

#[tokio::test]
async fn accept_moves_the_held_task_to_reviewing() {
    let fixture = Fixture::new("accept");
    let wt = fixture.hold().await;

    let (outcome, lines) = run(fixture.command("accept", fixture.id.0)).await;
    assert!(outcome.success(), "{lines:?}");
    assert_eq!(
        output(&lines, Stream::Stdout),
        format!(
            "{} goes on to verification and merge (checks still run).",
            fixture.id
        )
    );
    assert_eq!(fixture.state(), TaskState::Reviewing);
    assert!(wt.path.is_dir());
}

#[tokio::test]
async fn discard_requires_yes_and_fails_the_task_after_cleanup() {
    let fixture = Fixture::new("discard");
    let wt = fixture.hold().await;

    let (outcome, lines) = run(fixture.attempt_command("discard")).await;
    assert_eq!(outcome.exit_code, Some(1), "{lines:?}");
    assert!(output(&lines, Stream::Stderr).contains("pass --yes to confirm"));
    assert!(output(&lines, Stream::Stdout).is_empty());
    assert!(matches!(fixture.state(), TaskState::Held { .. }));
    assert!(wt.path.is_dir());

    let (outcome, lines) = run(fixture.attempt_command("discard").arg("--yes")).await;
    assert!(outcome.success(), "{lines:?}");
    assert_eq!(
        output(&lines, Stream::Stdout),
        format!("{} discarded: worktree and branch removed.", fixture.id)
    );
    assert_eq!(
        fixture.state(),
        TaskState::Failed {
            reason: "discarded by you".into()
        }
    );
    fixture.assert_attempt_removed(&wt).await;
}

#[tokio::test]
async fn requeue_reports_the_engine_error_for_a_queued_task() {
    let fixture = Fixture::new("queued");
    let (outcome, lines) = run(fixture.with_repo(fixture.command("requeue", fixture.id))).await;
    assert_eq!(outcome.exit_code, Some(1), "{lines:?}");
    assert_eq!(
        output(&lines, Stream::Stderr),
        format!(
            "error: task {} is queued; requeue works on held or failed tasks",
            fixture.id
        )
    );
    assert_eq!(fixture.state(), TaskState::Queued);
}

#[tokio::test]
async fn requeue_resubmits_a_failed_top_level_task_and_names_the_new_id() {
    let fixture = Fixture::new("resubmit");
    let failed = TaskState::Failed {
        reason: "worker failed".into(),
    };
    fixture
        .store()
        .transition_task(fixture.id, failed.clone())
        .unwrap();

    let (outcome, lines) = run(fixture.with_repo(fixture.command("requeue", fixture.id))).await;
    assert!(outcome.success(), "{lines:?}");
    let tasks = fixture.store().tasks().unwrap();
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    let original = tasks.iter().find(|task| task.id == fixture.id).unwrap();
    let new = tasks.iter().find(|task| task.id != fixture.id).unwrap();
    assert_eq!(original.id, fixture.id);
    assert_eq!(original.state(), &failed);
    assert_eq!(new.state(), &TaskState::Queued);
    assert_eq!(new.prompt, original.prompt);
    assert_eq!(
        output(&lines, Stream::Stdout),
        format!(
            "{} failed, so it was submitted again as {}.",
            original.id, new.id
        )
    );
}
