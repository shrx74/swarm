use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::{AgentId, TaskId};
use swarm_engine::orchestrator::{OrchestratorCheckout, OrchestratorCheckouts};
use swarm_git::Worktrees;
use swarm_platform::process::{self, ProcessSpec};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::Store;
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

pub struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    checkouts: Option<OrchestratorCheckouts>,
    task: TaskId,
    id: AgentId,
    pub provider: FakeProvider,
    pub context: AgentContext,
}

impl Fixture {
    pub async fn new(tag: &str, args: &[&str]) -> Self {
        let root =
            std::env::temp_dir().join(format!("swarm orchestrator {tag} {}", std::process::id()));
        let repo = root.join("game");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-b", "main"][..],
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
                "initial",
            ],
        ] {
            let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(&repo);
            for arg in args {
                spec = spec.arg(*arg);
            }
            let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
                .await
                .unwrap();
            assert!(outcome.success(), "{args:?} {lines:?}");
        }
        let db = root.join("swarm.db");
        let task = Store::open(&db).unwrap().add_task("fixture").unwrap().id;
        let id = AgentId::new("orch").unwrap();
        let executable = swarm_testkit::fake_agent_exe().expect("fake-agent is not built");
        let provider =
            FakeProvider::new(executable.to_string_lossy().into_owned()).with_args(args.to_vec());
        let app = AppDirs::new(root.join("Project Swarm"), &root.join("pretend temp")).unwrap();
        let profile = app.ensure_profile(&id, provider.kind).unwrap();
        let context = AgentContext::resolve(&provider, profile).unwrap();
        let worktrees = Arc::new(Worktrees::new(root.join("wt")).unwrap());
        Self {
            root,
            repo,
            checkouts: Some(OrchestratorCheckouts::new(worktrees, db)),
            task,
            id,
            provider,
            context,
        }
    }

    pub fn checkout(&self) -> OrchestratorCheckout<'_> {
        OrchestratorCheckout {
            pool: self.checkouts.as_ref().unwrap(),
            repo: &self.repo,
            target: "main",
            timeout: Duration::from_secs(30),
            task: self.task,
            agent: &self.id,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.checkouts.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
