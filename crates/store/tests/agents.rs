//! M1.12: the agents table through the public store API, on a real file.

// Test-only file: helpers may panic on unexpected results.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::PathBuf;

use swarm_core::{AgentId, AgentState, ProviderKind};
use swarm_store::{DB_FILE, NewAgent, Store, StoreError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swarm store {tag} {}", std::process::id()));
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

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

#[test]
fn agents_survive_a_reopen() {
    let dir = TempDir::new("reopen");
    {
        let store = Store::open(&dir.db()).unwrap();
        assert_eq!(
            store.schema_version().unwrap(),
            swarm_store::migrate::latest_version()
        );
        let mut new = NewAgent::new(id("claude-1"), ProviderKind::Claude);
        new.display_name = "  Claude (work)  ".into();
        new.concurrency_cap = 2;
        new.model = Some("sonnet".into());
        let rec = store.add_agent(new).unwrap();
        assert_eq!(rec.display_name, "Claude (work)");
        store
            .add_agent(NewAgent::new(id("codex-1"), ProviderKind::Codex))
            .unwrap();
    }
    let store = Store::open(&dir.db()).unwrap();
    let all = store.agents().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, id("claude-1"));
    assert_eq!(all[0].concurrency_cap, 2);
    assert_eq!(all[0].model.as_deref(), Some("sonnet"));
    assert_eq!(all[1].provider, ProviderKind::Codex);
    // Defaults: name = id, cap 1, account model.
    assert_eq!(all[1].display_name, "codex-1");
    assert_eq!(all[1].concurrency_cap, 1);
    assert_eq!(all[1].model, None);
    // Runtime state is not stored: every agent starts logged out.
    assert_eq!(*all[0].to_agent().state(), AgentState::LoggedOut);
}

#[test]
fn ids_are_unique() {
    let store = Store::open_in_memory().unwrap();
    store
        .add_agent(NewAgent::new(id("claude-1"), ProviderKind::Claude))
        .unwrap();
    let err = store
        .add_agent(NewAgent::new(id("claude-1"), ProviderKind::Codex))
        .unwrap_err();
    assert!(matches!(err, StoreError::AgentExists(_)), "{err}");
    assert_eq!(store.count_agents(ProviderKind::Claude).unwrap(), 1);
    assert_eq!(store.count_agents(ProviderKind::Codex).unwrap(), 0);
}

#[test]
fn only_one_orchestrator() {
    let mut store = Store::open_in_memory().unwrap();
    for (name, kind) in [
        ("claude-1", ProviderKind::Claude),
        ("codex-1", ProviderKind::Codex),
    ] {
        store.add_agent(NewAgent::new(id(name), kind)).unwrap();
    }
    assert!(store.orchestrator().unwrap().is_none());
    store.set_orchestrator(Some(&id("claude-1"))).unwrap();
    store.set_orchestrator(Some(&id("codex-1"))).unwrap();
    let all = store.agents().unwrap();
    assert_eq!(all.iter().filter(|a| a.is_orchestrator).count(), 1);
    assert_eq!(store.orchestrator().unwrap().unwrap().id, id("codex-1"));
    assert!(
        store
            .agent(&id("codex-1"))
            .unwrap()
            .unwrap()
            .to_agent()
            .is_orchestrator
    );

    // Naming a missing agent changes nothing (the clear is rolled back).
    let err = store.set_orchestrator(Some(&id("ghost"))).unwrap_err();
    assert!(matches!(err, StoreError::AgentNotFound(_)));
    assert_eq!(store.orchestrator().unwrap().unwrap().id, id("codex-1"));

    store.set_orchestrator(None).unwrap();
    assert!(store.orchestrator().unwrap().is_none());
}

#[test]
fn edits_are_validated() {
    let store = Store::open_in_memory().unwrap();
    let a = id("cursor-1");
    store
        .add_agent(NewAgent::new(a.clone(), ProviderKind::Cursor))
        .unwrap();

    store.set_concurrency_cap(&a, 3).unwrap();
    for bad in [0, 17] {
        assert!(matches!(
            store.set_concurrency_cap(&a, bad),
            Err(StoreError::InvalidValue(_))
        ));
    }
    store
        .set_model(&a, Some("claude-opus-4-8[context=1m,effort=high]"))
        .unwrap();
    for bad in ["--evil", "two words", "x\"y"] {
        assert!(
            matches!(
                store.set_model(&a, Some(bad)),
                Err(StoreError::InvalidValue(_))
            ),
            "{bad}"
        );
    }
    store.rename_agent(&a, "Cursor").unwrap();
    assert!(store.rename_agent(&a, "bad\nname").is_err());
    assert!(store.rename_agent(&a, &"x".repeat(65)).is_err());

    let rec = store.agent(&a).unwrap().unwrap();
    assert_eq!(rec.concurrency_cap, 3);
    assert_eq!(rec.display_name, "Cursor");
    assert!(rec.updated_at >= rec.created_at);

    store.set_model(&a, None).unwrap();
    assert_eq!(store.agent(&a).unwrap().unwrap().model, None);
    assert!(matches!(
        store.set_concurrency_cap(&id("ghost"), 1),
        Err(StoreError::AgentNotFound(_))
    ));
    let mut new = NewAgent::new(id("codex-9"), ProviderKind::Codex);
    new.concurrency_cap = 0;
    assert!(store.add_agent(new).is_err());
}

#[test]
fn remove_agent() {
    let store = Store::open_in_memory().unwrap();
    store
        .add_agent(NewAgent::new(id("agy-1"), ProviderKind::Antigravity))
        .unwrap();
    assert!(store.remove_agent(&id("agy-1")).unwrap());
    assert!(!store.remove_agent(&id("agy-1")).unwrap());
    assert!(store.agent(&id("agy-1")).unwrap().is_none());
}

#[test]
fn damaged_rows_are_reported_not_trusted() {
    let dir = TempDir::new("corrupt");
    {
        let store = Store::open(&dir.db()).unwrap();
        store
            .add_agent(NewAgent::new(id("claude-1"), ProviderKind::Claude))
            .unwrap();
    }
    // Someone edits the file by hand.
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    conn.execute("UPDATE agents SET id = '--bad id--'", [])
        .unwrap();
    drop(conn);
    let store = Store::open(&dir.db()).unwrap();
    assert!(matches!(store.agents(), Err(StoreError::Corrupt(_))));
}

#[test]
fn the_schema_rejects_bad_values_too() {
    // Defence in depth: CHECK constraints hold even if code is bypassed.
    let dir = TempDir::new("checks");
    drop(Store::open(&dir.db()).unwrap());
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    let insert = |provider: &str, cap: i64, orch: i64, id: &str| {
        conn.execute(
            "INSERT INTO agents (id, display_name, provider, is_orchestrator, concurrency_cap,
                                 created_at_ms, updated_at_ms) VALUES (?1, ?1, ?2, ?3, ?4, 0, 0)",
            rusqlite::params![id, provider, orch, cap],
        )
    };
    assert!(insert("gemini", 1, 0, "a").is_err());
    assert!(insert("claude", 0, 0, "b").is_err());
    assert!(insert("claude", 1, 1, "c").is_ok());
    assert!(insert("codex", 1, 1, "d").is_err(), "second orchestrator");
}

#[test]
fn a_database_from_a_newer_swarm_is_refused() {
    let dir = TempDir::new("newer");
    drop(Store::open(&dir.db()).unwrap());
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    conn.execute_batch("PRAGMA user_version = 99").unwrap();
    drop(conn);
    assert!(matches!(
        Store::open(&dir.db()),
        Err(StoreError::TooNew {
            found: 99,
            supported,
        }) if supported == swarm_store::migrate::latest_version()
    ));
}
