//! M2.7: merge queue — rebase on the latest target, checks, fast-forward, clean up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_core::{AgentId, TaskId, TaskState};
use swarm_engine::{
    ConflictWarning, ConflictWatch, IdleAgent, MergeError, MergeQueue, ProjectProfile,
    dispatch_one, scan,
};
use swarm_git::{Worktree, Worktrees};
use swarm_platform::process::{self, ProcessSpec, Stream};
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_store::{Store, TaskRun};
use swarm_testkit::FakeProvider;
use tokio_util::sync::CancellationToken;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm merge {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn git_out(repo: &Path, args: &[&str]) -> (bool, String) {
    let mut spec = ProcessSpec::new("git", Duration::from_secs(30)).cwd(repo);
    for arg in args {
        spec = spec.arg(*arg);
    }
    let (outcome, lines) = process::run_collect(spec, CancellationToken::new())
        .await
        .unwrap();
    let out = lines
        .iter()
        .filter(|l| l.stream == Stream::Stdout)
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (outcome.success(), out)
}

async fn git(repo: &Path, args: &[&str]) -> String {
    let (ok, out) = git_out(repo, args).await;
    assert!(ok, "git {args:?} failed: {out}");
    out
}

async fn game_repo(tmp: &Temp) -> PathBuf {
    let repo = tmp.0.join("game repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    git(&repo, &["config", "user.email", "test@example.com"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    git(&repo, &["config", "commit.gpgsign", "false"]).await;
    std::fs::write(repo.join("README"), "hello\n").unwrap();
    git(&repo, &["add", "README"]).await;
    git(&repo, &["commit", "-m", "init"]).await;
    dunce::canonicalize(repo).unwrap()
}

async fn commit_on_main(repo: &Path, file: &str, text: &str) {
    std::fs::write(repo.join(file), text).unwrap();
    git(repo, &["add", file]).await;
    git(repo, &["commit", "-m", &format!("main: {file}")]).await;
}

fn profile(tmp: &Temp, checks: &str) -> ProjectProfile {
    let path = tmp.0.join("profile.toml");
    std::fs::write(&path, format!("version = 1\nname = 'test'\n{checks}")).unwrap();
    ProjectProfile::load(&path).unwrap()
}

struct Setup {
    store: Store,
    trees: Worktrees,
    task: TaskId,
    worktree: Worktree,
}

/// Dispatch one task whose fake agent writes `file=text`; it ends `Reviewing`.
async fn reviewed_task(tmp: &Temp, repo: &Path, write: &str) -> Setup {
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("change something").unwrap();
    let exe = swarm_testkit::fake_agent_exe().unwrap();
    let provider =
        FakeProvider::new(exe.to_string_lossy().into_owned()).with_args(["--write", write]);
    let app = AppDirs::new(tmp.0.join("Project Swarm"), &tmp.0.join("pretend temp")).unwrap();
    let id = AgentId::new("fake-1").unwrap();
    let agent_profile = app.ensure_profile(&id, provider.kind).unwrap();
    let context = AgentContext::resolve(&provider, agent_profile).unwrap();
    let trees = Worktrees::new(tmp.0.join("wt"))
        .unwrap()
        .with_remove_retries(3, Duration::from_millis(50));
    let done = dispatch_one(
        &mut store,
        &IdleAgent {
            id: &id,
            provider: &provider,
            context: &context,
        },
        &trees,
        repo,
        &[],
        Duration::from_secs(30),
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(done.state, TaskState::Reviewing);
    Setup {
        store,
        trees,
        task: task.id,
        worktree: done.worktree.unwrap(),
    }
}

fn kinds(store: &Store, task: TaskId) -> Vec<String> {
    store
        .events_for_task(task)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

fn running_task(store: &mut Store, repo: &Path, branch: &str) -> TaskId {
    let task = store.add_task(branch).unwrap().id;
    store.transition_task(task, TaskState::Running).unwrap();
    store
        .set_task_run(&TaskRun {
            task,
            agent: AgentId::new("fake-1").unwrap(),
            worktree: repo.to_owned(),
            branch: branch.into(),
            session_id: None,
        })
        .unwrap();
    task
}

#[tokio::test]
async fn scans_the_target_and_each_active_pair_and_skips_deleted_branches() {
    let tmp = Temp::new("preview");
    let repo = game_repo(&tmp).await;
    let mut setup = reviewed_task(&tmp, &repo, "README=reviewed change").await;
    git(&repo, &["branch", "deleted", &setup.worktree.branch]).await;
    running_task(&mut setup.store, &repo, "deleted");
    git(&repo, &["tag", "deleted", &setup.worktree.branch]).await;
    git(&repo, &["branch", "-D", "deleted"]).await;

    commit_on_main(&repo, "README", "main change\n").await;
    git(&repo, &["branch", "running"]).await;
    let running = running_task(&mut setup.store, &repo, "running");
    let unassigned = setup.store.add_task("no worktree yet").unwrap().id;
    setup
        .store
        .transition_task(unassigned, TaskState::Running)
        .unwrap();
    let finished = running_task(&mut setup.store, &repo, "running");
    setup
        .store
        .transition_task(
            finished,
            TaskState::Failed {
                reason: "stopped".into(),
            },
        )
        .unwrap();

    let against_target = ConflictWarning {
        a: setup.task,
        b: None,
        paths: vec!["README".into()],
    };
    let pair = ConflictWarning {
        b: Some(running),
        ..against_target.clone()
    };
    assert_eq!(
        scan(&setup.store, &repo, "main").await.unwrap(),
        vec![against_target, pair]
    );
}

#[test]
fn conflict_watch_records_each_warning_once_and_clears_it_once() {
    let store = Store::open_in_memory().unwrap();
    let a = store.add_task("first").unwrap().id;
    let b = store.add_task("second").unwrap().id;
    let target = ConflictWarning {
        a,
        b: None,
        paths: vec!["README".into()],
    };
    let pair = ConflictWarning {
        b: Some(b),
        paths: vec!["other.luau".into()],
        ..target.clone()
    };
    let mut watch = ConflictWatch::new();
    watch
        .record(&store, &[target.clone(), pair.clone(), target.clone()])
        .unwrap();
    watch
        .record(&store, &[pair.clone(), target.clone()])
        .unwrap();
    watch.record(&store, std::slice::from_ref(&pair)).unwrap();
    watch.record(&store, &[pair, target]).unwrap();
    watch.record(&store, &[]).unwrap();
    watch.record(&store, &[]).unwrap();

    let events = store.events_for_task(a).unwrap();
    let kinds: Vec<_> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "conflict_warning",
            "conflict_warning",
            "conflict_cleared",
            "conflict_warning",
            "conflict_cleared",
            "conflict_cleared",
        ]
    );
    assert_eq!(
        events[0].message,
        format!("{a} conflicts with target branch in: README")
    );
    assert_eq!(
        events[1].message,
        format!("{a} and {b} conflict in: other.luau")
    );
    assert_eq!(events[2].message, format!("Cleared: {}", events[0].message));
}

#[tokio::test]
async fn a_reviewed_task_merges_and_cleans_up() {
    let tmp = Temp::new("ok");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "note.txt=hello").await;
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, "checks = []\n"),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(result.state, TaskState::Merged);
    let head = git(&repo, &["rev-parse", "HEAD"]).await;
    assert_eq!(result.head.as_deref(), Some(head.trim()));
    assert_eq!(
        std::fs::read_to_string(repo.join("note.txt")).unwrap(),
        "hello"
    );
    assert_eq!(
        s.store.task(s.task).unwrap().unwrap().state(),
        &TaskState::Merged
    );
    assert!(!s.worktree.path.exists(), "worktree should be removed");
    let branches = git(&repo, &["branch", "--list", &s.worktree.branch]).await;
    assert!(branches.trim().is_empty(), "branch should be deleted");
    let k = kinds(&s.store, s.task);
    for want in ["merge", "rebase", "checks", "worktree", "branch"] {
        assert!(k.iter().any(|x| x == want), "missing {want}: {k:?}");
    }
}

#[tokio::test]
async fn main_moved_rebases_and_checks_see_the_new_base() {
    let tmp = Temp::new("moved");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "note.txt=task").await;
    commit_on_main(&repo, "later.txt", "from main\n").await;
    // The check passes only if the rebased worktree contains main's newer file.
    let checks =
        "[[checks]]\nprogram = 'git'\nargs = ['ls-files', '--error-unmatch', 'later.txt']\n";
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, checks),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(
        result.state,
        TaskState::Merged,
        "{:?}",
        kinds(&s.store, s.task)
    );
    assert!(repo.join("note.txt").is_file());
    assert!(repo.join("later.txt").is_file());
    // Linear history: no merge commits.
    let merges = git(&repo, &["rev-list", "--merges", "--count", "HEAD"]).await;
    assert_eq!(merges.trim(), "0");
}

#[tokio::test]
async fn a_conflict_holds_the_task_and_leaves_main_alone() {
    let tmp = Temp::new("conflict");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "README=from the task\n").await;
    commit_on_main(&repo, "README", "from main\n").await;
    let before = git(&repo, &["rev-parse", "HEAD"]).await;
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, "checks = []\n"),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    match &result.state {
        TaskState::Held { reason } => assert!(reason.contains("README"), "{reason}"),
        other => panic!("expected held, got {other:?}"),
    }
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]).await, before);
    assert!(s.worktree.path.is_dir(), "worktree kept for a retry");
    // The rebase was aborted: the worktree is clean, on its branch.
    let status = git(&s.worktree.path, &["status", "--porcelain"]).await;
    assert!(status.trim().is_empty(), "{status}");
}

#[tokio::test]
async fn failing_checks_fail_the_task_and_keep_the_output() {
    let tmp = Temp::new("checks");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "note.txt=hello").await;
    let before = git(&repo, &["rev-parse", "HEAD"]).await;
    let checks =
        "[[checks]]\nprogram = 'git'\nargs = ['ls-files', '--error-unmatch', 'missing.txt']\n";
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, checks),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    match &result.state {
        TaskState::Failed { reason } => {
            assert!(reason.contains("check failed: git ls-files"), "{reason}");
        }
        other => panic!("expected failed, got {other:?}"),
    }
    let output = s.store.task_output(s.task).unwrap().unwrap_or_default();
    assert!(output.contains("missing.txt"), "{output}");
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]).await, before);
    assert!(s.worktree.path.is_dir());
}

#[tokio::test]
async fn a_dirty_main_checkout_holds_the_task() {
    let tmp = Temp::new("dirty");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "note.txt=hello").await;
    std::fs::write(repo.join("README"), "edited by hand\n").unwrap();
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, "checks = []\n"),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    match &result.state {
        TaskState::Held { reason } => assert!(reason.contains("uncommitted"), "{reason}"),
        other => panic!("expected held, got {other:?}"),
    }
    assert!(!repo.join("note.txt").exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("README")).unwrap(),
        "edited by hand\n"
    );
}

#[tokio::test]
async fn only_reviewing_tasks_can_merge() {
    let tmp = Temp::new("state");
    let repo = game_repo(&tmp).await;
    let mut store = Store::open(&tmp.0.join("swarm.db")).unwrap();
    let task = store.add_task("not started").unwrap();
    let trees = Worktrees::new(tmp.0.join("wt")).unwrap();
    let queue = MergeQueue::new(&repo, "main").unwrap();

    let err = queue
        .merge(
            &mut store,
            task.id,
            &profile(&tmp, "checks = []\n"),
            &trees,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, MergeError::NotReviewing { .. }), "{err}");
    assert_eq!(
        store.task(task.id).unwrap().unwrap().state(),
        &TaskState::Queued
    );
}

#[tokio::test]
async fn main_moving_during_checks_rebases_again_then_gives_up() {
    let tmp = Temp::new("race");
    let repo = game_repo(&tmp).await;
    let mut s = reviewed_task(&tmp, &repo, "note.txt=hello").await;
    // Each check run commits to main, so the fast-forward never applies.
    let checks = format!(
        "[[checks]]\nprogram = 'git'\nargs = ['-C', '{}', 'commit', '--allow-empty', '-m', 'race']\n",
        repo.display()
    );
    let queue = MergeQueue::new(&repo, "main").unwrap().with_max_rebases(2);

    let result = queue
        .merge(
            &mut s.store,
            s.task,
            &profile(&tmp, &checks),
            &s.trees,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    match &result.state {
        TaskState::Held { reason } => assert!(reason.contains("kept moving"), "{reason}"),
        other => panic!("expected held, got {other:?}"),
    }
    let rebases = kinds(&s.store, s.task)
        .iter()
        .filter(|k| *k == "rebase")
        .count();
    assert_eq!(rebases, 2);
    assert!(!repo.join("note.txt").exists());
}
