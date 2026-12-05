//! Versioned schema migrations.
//!
//! The schema version is SQLite's `user_version`. Each migration runs once, in order, inside its
//! own transaction together with the version bump and a row in `schema_migrations`, so a failed
//! migration leaves the database exactly as it was. A database newer than this build is refused
//! rather than guessed at. Migrations are append-only: never edit one that has shipped.

use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;

/// One schema step.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// Version the schema has after this step (1, 2, 3, ... with no gaps).
    pub version: u32,
    /// Short name for the log.
    pub name: &'static str,
    /// SQL to run.
    pub sql: &'static str,
}

/// Every migration this build knows, oldest first.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "agents",
        sql: include_str!("../migrations/0001_agents.sql"),
    },
    Migration {
        version: 2,
        name: "tasks",
        sql: include_str!("../migrations/0002_tasks.sql"),
    },
    Migration {
        version: 3,
        name: "events",
        sql: include_str!("../migrations/0003_events.sql"),
    },
    Migration {
        version: 4,
        name: "task_output",
        sql: include_str!("../migrations/0004_task_output.sql"),
    },
    Migration {
        version: 5,
        name: "usage",
        sql: include_str!("../migrations/0005_usage.sql"),
    },
    Migration {
        version: 6,
        name: "agent_rate_limit",
        sql: include_str!("../migrations/0006_agent_rate_limit.sql"),
    },
    Migration {
        version: 7,
        name: "task_plans",
        sql: include_str!("../migrations/0007_task_plans.sql"),
    },
    Migration {
        version: 8,
        name: "effort_tiers",
        sql: include_str!("../migrations/0008_effort_tiers.sql"),
    },
    Migration {
        version: 9,
        name: "usage_windows",
        sql: include_str!("../migrations/0009_usage_windows.sql"),
    },
    Migration {
        version: 10,
        name: "run_attempts",
        sql: include_str!("../migrations/0010_run_attempts.sql"),
    },
    Migration {
        version: 11,
        name: "best_of",
        sql: include_str!("../migrations/0011_best_of.sql"),
    },
];

/// Schema version this build writes.
pub fn latest_version() -> u32 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

/// The database's schema version (0 for a new, empty database).
pub fn current_version(conn: &Connection) -> Result<u32, StoreError> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    u32::try_from(v).map_err(|_| StoreError::Corrupt(format!("user_version is {v}")))
}

/// Bring the database up to the newest version in `migrations`. Returns the versions applied.
pub(crate) fn migrate(
    conn: &mut Connection,
    migrations: &[Migration],
    now_ms: u64,
) -> Result<Vec<u32>, StoreError> {
    check_sequence(migrations)?;
    let latest = migrations.last().map_or(0, |m| m.version);
    let current = current_version(conn)?;
    if current > latest {
        return Err(StoreError::TooNew {
            found: current,
            supported: latest,
        });
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version       INTEGER PRIMARY KEY NOT NULL,
             name          TEXT    NOT NULL,
             applied_at_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    let mut applied = Vec::new();
    for m in migrations.iter().filter(|m| m.version > current) {
        let tx = conn.transaction()?;
        tx.execute_batch(m.sql).map_err(|e| StoreError::Migration {
            version: m.version,
            name: m.name,
            message: e.to_string(),
        })?;
        let already: Option<i64> = tx
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = ?1",
                params![m.version],
                |r| r.get(0),
            )
            .optional()?;
        if already.is_some() {
            return Err(StoreError::Corrupt(format!(
                "migration {} is recorded but user_version is {current}",
                m.version
            )));
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            params![m.version, m.name, ms_to_sql(now_ms)],
        )?;
        // PRAGMA takes no parameters; the value is a u32 from our own table.
        tx.execute_batch(&format!("PRAGMA user_version = {}", m.version))?;
        tx.commit()?;
        applied.push(m.version);
    }
    Ok(applied)
}

fn check_sequence(migrations: &[Migration]) -> Result<(), StoreError> {
    for (i, m) in migrations.iter().enumerate() {
        let expected = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if m.version != expected {
            return Err(StoreError::Corrupt(format!(
                "migration list is out of order: found {} where {expected} was expected",
                m.version
            )));
        }
    }
    Ok(())
}

pub(crate) fn ms_to_sql(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    const GOOD: &[Migration] = &[
        Migration {
            version: 1,
            name: "a",
            sql: "CREATE TABLE a (x INTEGER) STRICT;",
        },
        Migration {
            version: 2,
            name: "b",
            sql: "CREATE TABLE b (y INTEGER) STRICT;",
        },
    ];

    fn tables(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn applies_in_order_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(migrate(&mut conn, &GOOD[..1], 1).unwrap(), [1]);
        assert_eq!(migrate(&mut conn, GOOD, 2).unwrap(), [2]);
        assert!(migrate(&mut conn, GOOD, 3).unwrap().is_empty());
        assert_eq!(current_version(&conn).unwrap(), 2);
        assert_eq!(tables(&conn), ["a", "b", "schema_migrations"]);
    }

    #[test]
    fn a_failing_migration_changes_nothing() {
        let broken = [
            GOOD[0],
            Migration {
                version: 2,
                name: "broken",
                sql: "CREATE TABLE c (z INTEGER) STRICT; THIS IS NOT SQL;",
            },
        ];
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &GOOD[..1], 1).unwrap();
        let err = migrate(&mut conn, &broken, 2).unwrap_err();
        assert!(
            matches!(err, StoreError::Migration { version: 2, .. }),
            "{err}"
        );
        assert_eq!(current_version(&conn).unwrap(), 1);
        assert_eq!(tables(&conn), ["a", "schema_migrations"]);
    }

    #[test]
    fn a_newer_database_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, GOOD, 1).unwrap();
        let err = migrate(&mut conn, &GOOD[..1], 2).unwrap_err();
        assert!(matches!(
            err,
            StoreError::TooNew {
                found: 2,
                supported: 1
            }
        ));
    }

    #[test]
    fn gaps_in_the_list_are_rejected() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert!(migrate(&mut conn, &GOOD[1..], 1).is_err());
    }

    #[test]
    fn shipped_list_is_well_formed() {
        check_sequence(MIGRATIONS).unwrap();
        assert_eq!(latest_version(), 11);
        assert_eq!(MIGRATIONS.last().map(|m| m.name), Some("best_of"));
    }

    #[test]
    fn effort_migration_preserves_v7_tasks_and_usage() {
        use swarm_core::{AgentId, EffortTier};

        use crate::{Store, TriageKind, UsageRecord};

        let mut conn = Connection::open_in_memory().unwrap();
        crate::configure(&conn).unwrap();
        migrate(&mut conn, &MIGRATIONS[..7], 1).unwrap();
        let mut store = Store { conn };
        let task = store.add_task("existing task").unwrap();
        let agent = AgentId::new("worker").unwrap();
        store
            .conn
            .execute("UPDATE tasks SET triage = 'simple' WHERE id = 1", [])
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO run_usage (id, task_id, agent_id, recorded_at_ms, input_tokens)
             VALUES (15, 1, 'worker', 10, 42)",
                [],
            )
            .unwrap();

        assert_eq!(
            migrate(&mut store.conn, MIGRATIONS, 2).unwrap(),
            [8, 9, 10, 11]
        );
        assert_eq!(store.task(task.id).unwrap(), Some(task.clone()));
        assert_eq!(
            store.task_triage(task.id).unwrap(),
            Some(TriageKind::Simple)
        );
        assert_eq!(store.selected_task_tier(task.id).unwrap(), None);
        assert_eq!(store.task_tier(task.id).unwrap(), EffortTier::Standard);
        assert_eq!(store.recent_task_usage(1).unwrap()[0].tier, None);
        store
            .record_run(task.id, &agent, EffortTier::Heavy, &UsageRecord::default())
            .unwrap();
        let runs = store.runs_for_task(task.id).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].agent, agent);
        assert_eq!(runs[0].tier, None);
        assert_eq!(runs[0].usage.input_tokens, Some(42));
        assert_eq!(runs[1].tier, Some(EffortTier::Heavy));
        assert_eq!(runs[1].usage, UsageRecord::default());
        assert_eq!(
            store.usage_for_task(task.id).unwrap(),
            [runs[0].usage.clone()]
        );
        assert_eq!(store.agent_usage_totals(&agent).unwrap().runs, 1);
        let ids: (i64, i64) = store
            .conn
            .query_row("SELECT min(id), max(id) FROM run_usage", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(ids, (15, 16));
    }

    #[test]
    fn usage_migration_preserves_v4_rows() {
        use swarm_core::{AgentId, ProviderKind};

        use crate::{Store, UsageRecord};

        let mut conn = Connection::open_in_memory().unwrap();
        crate::configure(&conn).unwrap();
        migrate(&mut conn, &MIGRATIONS[..4], 1).unwrap();
        // Seed with the v4 column set; `add_agent` expects the latest schema.
        conn.execute(
            "INSERT INTO agents (id, display_name, provider, is_orchestrator, concurrency_cap,
                                 model, created_at_ms, updated_at_ms)
             VALUES ('worker', 'worker', 'codex', 0, 1, NULL, 1, 1)",
            [],
        )
        .unwrap();
        let mut store = Store { conn };
        let agent = AgentId::new("worker").unwrap();
        let task = store.add_task("existing task").unwrap();
        let event = store
            .add_event("dispatch", Some(task.id), Some(&agent), "existing event")
            .unwrap();
        assert_eq!(store.schema_version().unwrap(), 4);

        assert_eq!(
            migrate(&mut store.conn, MIGRATIONS, 2).unwrap(),
            [5, 6, 7, 8, 9, 10, 11]
        );
        assert_eq!(store.schema_version().unwrap(), 11);
        assert_eq!(store.task(task.id).unwrap(), Some(task.clone()));
        let worker = store.agent(&agent).unwrap().unwrap();
        assert_eq!(worker.provider, ProviderKind::Codex);
        assert_eq!(store.events_for_task(task.id).unwrap(), [event]);
        assert!(store.usage_for_task(task.id).unwrap().is_empty());
        let usage = UsageRecord {
            input_tokens: Some(42),
            ..UsageRecord::default()
        };
        store.record_usage(task.id, &agent, &usage).unwrap();
        assert_eq!(store.usage_for_task(task.id).unwrap(), [usage]);
    }

    #[test]
    fn attempt_migration_keeps_v9_data() {
        use crate::{NewAgent, Store, UsageRecord};
        use swarm_core::{AgentId, EffortTier, ProviderKind, Timestamp};

        let mut conn = Connection::open_in_memory().unwrap();
        crate::configure(&conn).unwrap();
        migrate(&mut conn, &MIGRATIONS[..9], 1).unwrap();
        let mut store = Store { conn };
        let agent = AgentId::new("worker").unwrap();
        store
            .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
            .unwrap();
        let task = store.add_task("existing task").unwrap();
        let usage = UsageRecord {
            input_tokens: Some(23),
            ..UsageRecord::default()
        };
        store.conn.execute(
            "INSERT INTO run_usage (task_id, agent_id, recorded_at_ms, input_tokens, effort_tier)
             VALUES (1, 'worker', 10, 23, 'heavy')",
            [],
        ).unwrap();
        let event = store
            .add_event("finished", Some(task.id), Some(&agent), "ok")
            .unwrap();
        // v9 represented a live pause on the agents row.
        store.conn.execute(
            "UPDATE agents SET updated_at_ms = 11, rate_limited_until_ms = 20, rate_limit_streak = 1",
            [],
        ).unwrap();
        assert_eq!(migrate(&mut store.conn, MIGRATIONS, 2).unwrap(), [10, 11]);
        assert_eq!(store.task(task.id).unwrap(), Some(task.clone()));
        assert_eq!(store.usage_for_task(task.id).unwrap(), [usage]);
        assert_eq!(
            store.runs_for_task(task.id).unwrap()[0].tier,
            Some(EffortTier::Heavy)
        );
        assert_eq!(store.events_for_task(task.id).unwrap(), [event]);
        assert!(store.attempts_for_task(task.id).unwrap().is_empty());
        assert_eq!(
            store
                .rate_limit(&agent, Timestamp(15))
                .unwrap()
                .unwrap()
                .until,
            Timestamp(20)
        );
        store.expire_rate_limits(Timestamp(21)).unwrap();
        assert_eq!(
            store
                .rate_limit_pauses(&agent, Timestamp(0), Timestamp(30))
                .unwrap(),
            [(Timestamp(11), Timestamp(20))]
        );
    }

    #[test]
    fn usage_windows_migration_keeps_v7_data() {
        use swarm_core::{AgentId, ProviderKind};

        use crate::{Store, UsageRecord};

        let mut conn = Connection::open_in_memory().unwrap();
        crate::configure(&conn).unwrap();
        migrate(&mut conn, &MIGRATIONS[..7], 1).unwrap();
        conn.execute(
            "INSERT INTO agents (id, display_name, provider, is_orchestrator, concurrency_cap,
                                 model, created_at_ms, updated_at_ms, rate_limited_until_ms,
                                 rate_limit_streak)
             VALUES ('worker', 'worker', 'claude', 0, 1, NULL, 1, 1, NULL, 0)",
            [],
        )
        .unwrap();
        let mut store = Store { conn };
        let agent = AgentId::new("worker").unwrap();
        let task = store.add_task("keep me").unwrap();
        let usage = UsageRecord {
            input_tokens: Some(9),
            output_tokens: Some(1),
            cost_usd_micros: Some(100),
            ..UsageRecord::default()
        };
        store
            .conn
            .execute(
                "INSERT INTO run_usage (task_id, agent_id, recorded_at_ms, input_tokens,
                                        output_tokens, cost_usd_micros)
                 VALUES (?1, 'worker', 5, 9, 1, 100)",
                [i64::try_from(task.id.0).unwrap()],
            )
            .unwrap();
        assert_eq!(store.schema_version().unwrap(), 7);

        assert_eq!(
            migrate(&mut store.conn, MIGRATIONS, 2).unwrap(),
            [8, 9, 10, 11]
        );
        assert_eq!(store.schema_version().unwrap(), 11);
        let worker = store.agent(&agent).unwrap().unwrap();
        assert_eq!(worker.provider, ProviderKind::Claude);
        assert_eq!(store.usage_for_task(task.id).unwrap(), [usage]);
        assert_eq!(
            store.agent_budget(&agent).unwrap(),
            crate::AgentBudget::default()
        );
    }
}
