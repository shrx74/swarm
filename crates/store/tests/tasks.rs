//! M2.1: the tasks table and task states, on a real file.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;

use swarm_core::TaskState;
use swarm_store::{DB_FILE, Store, StoreError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm tasks {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn db(&self) -> PathBuf {
        self.0.join(DB_FILE)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn failed(reason: &str) -> TaskState {
    TaskState::Failed {
        reason: reason.into(),
    }
}
fn held(reason: &str) -> TaskState {
    TaskState::Held {
        reason: reason.into(),
    }
}

#[test]
fn tasks_survive_a_reopen_in_submission_order() {
    let dir = TempDir::new("reopen");
    let first = {
        let mut store = Store::open(&dir.db()).unwrap();
        let first = store.add_task("  fix the button\nand the label  ").unwrap();
        assert_eq!(first.prompt, "fix the button\nand the label");
        assert_eq!(first.state(), &TaskState::Queued);
        assert!(!first.state().is_finished());
        let second = store.add_task("fix the models").unwrap();
        assert!(second.id > first.id);
        store.transition_task(first.id, TaskState::Running).unwrap();
        first.id
    };
    let store = Store::open(&dir.db()).unwrap();
    let all = store.tasks().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, first);
    assert_eq!(all[0].state(), &TaskState::Running);
    assert_eq!(all[0].prompt, "fix the button\nand the label");
    assert_eq!(all[1].state(), &TaskState::Queued);
    assert!(all[0].updated_at >= all[0].created_at);
    assert_eq!(store.task(first).unwrap().unwrap().to_task().id, first);
}

#[test]
fn the_golden_path_and_a_hold() {
    let mut store = Store::open_in_memory().unwrap();
    let id = store.add_task("fix the button").unwrap().id;

    store.transition_task(id, TaskState::Running).unwrap();
    store
        .transition_task(id, held("edited src/other/mod.luau"))
        .unwrap();
    // Sent back to the worker, then accepted and merged.
    store.transition_task(id, TaskState::Running).unwrap();
    store.transition_task(id, TaskState::Reviewing).unwrap();
    let merged = store.transition_task(id, TaskState::Merged).unwrap();
    assert_eq!(merged.state(), &TaskState::Merged);
    assert!(merged.state().is_finished());
    assert!(merged.state().reason().is_none());
}

#[test]
fn a_refused_transition_does_not_write() {
    let mut store = Store::open_in_memory().unwrap();
    let id = store.add_task("fix the button").unwrap().id;
    let before = store.task(id).unwrap().unwrap();

    let err = store.transition_task(id, TaskState::Merged).unwrap_err();
    match &err {
        StoreError::InvalidTaskTransition { from, to, .. } => {
            assert_eq!(from, "queued");
            assert_eq!(to, "merged");
        }
        other => panic!("expected a refused transition, got {other}"),
    }
    assert_eq!(store.task(id).unwrap().unwrap(), before);

    let err = store.transition_task(id, failed("   ")).unwrap_err();
    assert!(matches!(err, StoreError::InvalidValue(_)), "{err}");
    assert_eq!(store.task(id).unwrap().unwrap(), before);
}

#[test]
fn failure_keeps_its_reason_and_can_be_clarified() {
    let mut store = Store::open_in_memory().unwrap();
    let id = store.add_task("fix the button").unwrap().id;
    store.transition_task(id, failed("timed out")).unwrap();
    let clarified = store
        .transition_task(id, failed("timed out\nlast line: still running"))
        .unwrap();
    assert_eq!(
        clarified.state().reason(),
        Some("timed out\nlast line: still running")
    );
    let err = store.transition_task(id, TaskState::Queued).unwrap_err();
    assert!(matches!(err, StoreError::InvalidTaskTransition { .. }));
    assert_eq!(
        store.task(id).unwrap().unwrap().state().reason(),
        Some("timed out\nlast line: still running")
    );
}

#[test]
fn prompts_and_reasons_are_validated() {
    let mut store = Store::open_in_memory().unwrap();
    assert!(matches!(
        store.add_task("   "),
        Err(StoreError::InvalidValue(_))
    ));
    assert!(matches!(
        store.add_task("bad\0prompt"),
        Err(StoreError::InvalidValue(_))
    ));
    let huge = "x".repeat(swarm_store::MAX_TASK_PROMPT_CHARS + 1);
    assert!(matches!(
        store.add_task(&huge),
        Err(StoreError::InvalidValue(_))
    ));

    let id = store.add_task("ok").unwrap().id;
    let huge_reason = "y".repeat(swarm_store::MAX_TASK_REASON_CHARS + 1);
    assert!(matches!(
        store.transition_task(id, failed(&huge_reason)),
        Err(StoreError::InvalidValue(_))
    ));
    assert_eq!(store.task(id).unwrap().unwrap().state(), &TaskState::Queued);
    assert!(matches!(
        store.transition_task(swarm_core::TaskId(404), TaskState::Running),
        Err(StoreError::TaskNotFound(_))
    ));
}

#[test]
fn requeue_and_retry_are_allowed() {
    let mut store = Store::open_in_memory().unwrap();
    let id = store.add_task("fix the button").unwrap().id;
    store.transition_task(id, TaskState::Running).unwrap();
    // Rate-limit failover puts the task back on the inbox.
    store.transition_task(id, TaskState::Queued).unwrap();
    store.transition_task(id, TaskState::Running).unwrap();
    store.transition_task(id, TaskState::Reviewing).unwrap();
    // Checks failed; the same worker tries again.
    store.transition_task(id, TaskState::Running).unwrap();
    assert_eq!(
        store.task(id).unwrap().unwrap().state(),
        &TaskState::Running
    );
}

#[test]
fn damaged_rows_are_reported_not_trusted() {
    let dir = TempDir::new("corrupt");
    let id = {
        let store = Store::open(&dir.db()).unwrap();
        store.add_task("fix the button").unwrap().id
    };
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    // A newline-only reason passes the SQL CHECK (`trim` removes spaces, not newlines) and must
    // still be refused when read.
    conn.execute(
        "UPDATE tasks SET state = 'failed', reason = char(10) WHERE id = ?1",
        [i64::try_from(id.0).unwrap()],
    )
    .unwrap();
    drop(conn);
    let store = Store::open(&dir.db()).unwrap();
    assert!(matches!(store.tasks(), Err(StoreError::Corrupt(_))));
    assert!(matches!(store.task(id), Err(StoreError::Corrupt(_))));
}

#[test]
fn the_schema_rejects_bad_values_too() {
    let dir = TempDir::new("checks");
    drop(Store::open(&dir.db()).unwrap());
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    let insert = |state: &str, reason: Option<&str>| {
        conn.execute(
            "INSERT INTO tasks (prompt, state, reason, created_at_ms, updated_at_ms)
             VALUES ('fix', ?1, ?2, 0, 0)",
            rusqlite::params![state, reason],
        )
    };
    assert!(insert("queued", None).is_ok());
    assert!(insert("failed", None).is_err());
    assert!(insert("held", Some("   ")).is_err());
    assert!(insert("merged", Some("nope")).is_err());
    assert!(insert("cancelled", None).is_err());
    assert!(insert("running", None).is_ok());
}
