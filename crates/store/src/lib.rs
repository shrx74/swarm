//! SQLite persistence and migrations.
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
//!
//! [`Store`] owns one SQLite connection (WAL, foreign keys on, busy timeout). Its methods block:
//! the engine calls them from a blocking task, never from the UI thread (golden rule 4).
//! Opening a store brings the schema up to date ([`migrate`]); before upgrading an existing
//! database it writes a copy next to it (`swarm.db.bak-v<old version>`).
#![forbid(unsafe_code)]

pub mod agents;
mod attempts;
mod best_of;
mod board;
pub mod events;
mod limits;
pub mod migrate;
pub mod output;
pub mod plans;
pub mod rates;
pub mod runs;
pub mod tasks;
mod usage;

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use swarm_core::{TaskId, Timestamp};

pub use agents::{AgentBudget, AgentRecord, NewAgent};
pub use attempts::{AttemptId, RunAttempt, RunOutcome, RunRole, TierUsage};
pub use best_of::BestCandidate;
pub use board::{BoardAgent, BoardSnapshot, BoardTask};
pub use events::{EventRecord, MAX_EVENT_MESSAGE_CHARS};
pub use limits::{Backoff, RateLimit};
pub use output::MAX_TASK_OUTPUT_CHARS;
pub use plans::{SUBTASK_SPEC_VERSION, SubtaskSpec, TriageKind};
pub use rates::{PassRate, task_type_of};
pub use runs::TaskRun;
pub use tasks::{MAX_TASK_PROMPT_CHARS, MAX_TASK_REASON_CHARS, TaskRecord};
pub use usage::{
    AgentUsageTotals, BUCKET_1H_MS, QuotaBucket, QuotaSnapshot, RunRecord, TaskUsageSummary,
    UsageBucket, UsageRecord, WINDOW_5H_MS, WINDOW_7D_MS, WINDOW_24H_MS, WindowUsage,
};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

/// File name of the database inside Swarm's data folder.
pub const DB_FILE: &str = "swarm.db";

/// Errors from the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The database was written by a newer Swarm.
    #[error(
        "the database is at schema version {found}, but this Swarm only knows up to {supported}; \
         update Swarm"
    )]
    TooNew {
        /// Version found in the file.
        found: u32,
        /// Newest version this build supports.
        supported: u32,
    },
    /// A migration failed; the database is unchanged.
    #[error("migration {version} ({name}) failed: {message}")]
    Migration {
        /// Version that failed.
        version: u32,
        /// Its name.
        name: &'static str,
        /// SQLite's message.
        message: String,
    },
    /// The backup before a migration could not be written; nothing was migrated.
    #[error("could not back up the database to {path:?} before upgrading: {message}")]
    Backup {
        /// Where the backup was going.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
    /// Stored data does not make sense (hand-edited or damaged file).
    #[error("the database holds invalid data: {0}")]
    Corrupt(String),
    /// An agent with this id already exists.
    #[error("an agent named {0:?} already exists")]
    AgentExists(String),
    /// No agent with this id.
    #[error("no agent named {0:?}")]
    AgentNotFound(String),
    /// No task with this id.
    #[error("no task {0}")]
    TaskNotFound(TaskId),
    /// A state change the task state machine does not allow. Nothing was written.
    #[error("task {id} cannot go from {from} to {to}")]
    InvalidTaskTransition {
        /// The task.
        id: TaskId,
        /// State before the attempted change.
        from: String,
        /// Requested state.
        to: String,
    },
    /// A value is out of range.
    #[error("invalid value: {0}")]
    InvalidValue(String),
}

/// The open database.
#[derive(Debug)]
pub struct Store {
    pub(crate) conn: Connection,
}

impl Store {
    /// Open (or create) the database at `path` and bring it up to date.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, migrate::MIGRATIONS)
    }

    fn open_with(path: &Path, migrations: &[migrate::Migration]) -> Result<Self, StoreError> {
        let mut conn = Connection::open(path)?;
        configure(&conn)?;
        let current = migrate::current_version(&conn)?;
        let latest = migrations.last().map_or(0, |m| m.version);
        if current > 0 && current < latest {
            backup(&conn, path, current)?;
        }
        migrate::migrate(&mut conn, migrations, Timestamp::now().0)?;
        Ok(Self { conn })
    }

    /// A fresh in-memory database (tests).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        configure(&conn)?;
        migrate::migrate(&mut conn, migrate::MIGRATIONS, Timestamp::now().0)?;
        Ok(Self { conn })
    }

    /// The schema version of the open database.
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        migrate::current_version(&self.conn)
    }
}

fn configure(conn: &Connection) -> Result<(), StoreError> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // journal_mode returns a row; in-memory databases answer "memory".
    let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
    Ok(())
}

/// Copy the database to `<path>.bak-v<version>` (a consistent snapshot, WAL included).
fn backup(conn: &Connection, path: &Path, version: u32) -> Result<(), StoreError> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".bak-v{version}"));
    let target = PathBuf::from(name);
    let fail = |message: String| StoreError::Backup {
        path: target.clone(),
        message,
    };
    if target.exists() {
        std::fs::remove_file(&target).map_err(|e| fail(e.to_string()))?;
    }
    let target_str = target
        .to_str()
        .ok_or_else(|| fail("the path is not valid Unicode".into()))?;
    conn.execute("VACUUM INTO ?1", [target_str])
        .map_err(|e| fail(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use migrate::Migration;

    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }

    #[test]
    fn upgrades_previous_schema_and_preserves_the_database_and_backup() {
        use swarm_core::{AgentId, ProviderKind};

        let dir = std::env::temp_dir().join(format!("swarm store upgrade {}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(DB_FILE);
        let (latest, previous) = migrate::MIGRATIONS.split_last().unwrap();
        let previous_version = latest.version - 1;
        let backup_path = dir.join(format!("{DB_FILE}.bak-v{previous_version}"));

        let old = Store::open_with(&path, previous).unwrap();
        assert_eq!(old.schema_version().unwrap(), previous_version);
        // Write the old rows with plain SQL: the current API may read columns that only the
        // latest migration adds.
        let id = AgentId::new("worker").unwrap();
        old.conn
            .execute(
                "INSERT INTO agents (id, display_name, provider, is_orchestrator, concurrency_cap,
                                     model, created_at_ms, updated_at_ms)
                 VALUES ('worker', 'worker', 'codex', 0, 1, NULL, 1, 1)",
                [],
            )
            .unwrap();
        let task = old.add_task("Existing task").unwrap();
        let event = old
            .add_event("dispatch", Some(task.id), Some(&id), "Existing event")
            .unwrap();
        assert!(!backup_path.exists());

        // Keep the previous connection open so the backup must also capture WAL data.
        let upgraded = Store::open(&path).unwrap();
        assert_eq!(
            upgraded.schema_version().unwrap(),
            migrate::latest_version()
        );
        let agent = upgraded.agent(&id).unwrap().unwrap();
        assert_eq!(agent.provider, ProviderKind::Codex);
        assert_eq!(upgraded.task(task.id).unwrap().as_ref(), Some(&task));
        assert_eq!(
            upgraded.events_for_task(task.id).unwrap().as_slice(),
            std::slice::from_ref(&event)
        );

        let backup = Store {
            conn: Connection::open_with_flags(
                &backup_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap(),
        };
        assert_eq!(backup.schema_version().unwrap(), previous_version);
        for table in ["agents", "tasks", "events"] {
            let rows: i64 = backup
                .conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1, "{table} in the backup");
        }
        drop((upgraded, backup, old));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrading_an_existing_database_backs_it_up_first() {
        let dir = std::env::temp_dir().join(format!("swarm store backup {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DB_FILE);
        let v1 = [Migration {
            version: 1,
            name: "a",
            sql: "CREATE TABLE a (x INTEGER) STRICT; INSERT INTO a VALUES (7);",
        }];
        let v2 = [
            v1[0],
            Migration {
                version: 2,
                name: "b",
                sql: "CREATE TABLE b (y INTEGER) STRICT;",
            },
        ];
        drop(Store::open_with(&path, &v1).unwrap());
        // A fresh database is not backed up; nothing to lose.
        assert!(!dir.join("swarm.db.bak-v1").exists());

        let store = Store::open_with(&path, &v2).unwrap();
        assert_eq!(store.schema_version().unwrap(), 2);
        let backup = Connection::open(dir.join("swarm.db.bak-v1")).unwrap();
        assert_eq!(migrate::current_version(&backup).unwrap(), 1);
        let x: i64 = backup
            .query_row("SELECT x FROM a", [], |r| r.get(0))
            .unwrap();
        assert_eq!(x, 7);
        drop((store, backup));

        // Reopening at the same version makes no new backup.
        std::fs::remove_file(dir.join("swarm.db.bak-v1")).unwrap();
        drop(Store::open_with(&path, &v2).unwrap());
        assert!(!dir.join("swarm.db.bak-v1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
