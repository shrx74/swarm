//! Usage-limit state per agent: when it may be tried again, and how many limits in a row.

use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use swarm_core::{AgentId, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// How long to wait after a limit when the provider gives no reset time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// Wait after the first limit in a row.
    pub base: Duration,
    /// Longest wait, however many limits in a row.
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Backoff {
    /// Standard fallback delays for providers that give no reset time.
    pub const DEFAULT: Self = Self {
        base: Duration::from_secs(60),
        max: Duration::from_secs(30 * 60),
    };

    /// Wait for the `streak`-th limit in a row (1 = first): `base * 2^(streak-1)`, capped.
    pub fn wait(&self, streak: u32) -> Duration {
        let doublings = streak.saturating_sub(1).min(30);
        self.base
            .checked_mul(1_u32 << doublings)
            .map_or(self.max, |d| d.min(self.max))
    }
}

/// An agent's recorded limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    /// Free again at this time.
    pub until: Timestamp,
    /// Limits in a row, this one included.
    pub streak: u32,
}

impl Store {
    /// Record that `agent` hit a usage limit at `now`. Uses the provider's `reset_at` when it is
    /// in the future, otherwise `backoff` grown by the streak (a reset time already past, e.g.
    /// from clock skew, must not let the agent retry at once in a loop).
    pub fn record_rate_limit(
        &self,
        agent: &AgentId,
        reset_at: Option<Timestamp>,
        now: Timestamp,
        backoff: Backoff,
    ) -> Result<RateLimit, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        expire(&tx, now)?;
        let streak: i64 = tx
            .query_row(
                "SELECT rate_limit_streak FROM agents WHERE id = ?1",
                [agent.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::InvalidValue(format!("no agent {agent}")))?;
        let streak = u32::try_from(streak).unwrap_or(u32::MAX).saturating_add(1);
        let until = match reset_at {
            Some(at) if at > now => at,
            _ => now.saturating_add(backoff.wait(streak)),
        };
        tx.execute(
            "UPDATE agents SET rate_limited_until_ms = ?1, rate_limit_streak = ?2,
                               updated_at_ms = ?3
             WHERE id = ?4",
            params![
                ms_to_sql(until.0),
                i64::from(streak),
                ms_to_sql(now.0),
                agent.as_str()
            ],
        )?;
        // A limit reported by an overlapping run replaces the previous deadline.
        tx.execute(
            "UPDATE rate_limit_pauses SET until_ms = ?2
             WHERE agent_id = ?1 AND started_at_ms < ?2 AND until_ms > ?2",
            params![agent.as_str(), ms_to_sql(now.0)],
        )?;
        tx.execute(
            "INSERT INTO rate_limit_pauses (agent_id, started_at_ms, until_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (agent_id, started_at_ms) DO UPDATE SET until_ms = excluded.until_ms",
            params![agent.as_str(), ms_to_sql(now.0), ms_to_sql(until.0)],
        )?;
        tx.commit()?;
        Ok(RateLimit { until, streak })
    }

    /// Recorded pause intervals, including limits that have expired.
    pub fn rate_limit_pauses(
        &self,
        agent: &AgentId,
        since: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<(Timestamp, Timestamp)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT started_at_ms, until_ms FROM rate_limit_pauses
             WHERE agent_id = ?1 AND started_at_ms < ?3 AND until_ms > ?2
             ORDER BY started_at_ms",
        )?;
        let rows = stmt.query_map(
            params![agent.as_str(), ms_to_sql(since.0), ms_to_sql(until.0)],
            |row| {
                let start: i64 = row.get(0)?;
                let end: i64 = row.get(1)?;
                Ok((
                    Timestamp(u64::try_from(start).unwrap_or(0)),
                    Timestamp(u64::try_from(end).unwrap_or(0)),
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The agent's limit, if one is recorded and not yet over at `now`.
    pub fn rate_limit(
        &self,
        agent: &AgentId,
        now: Timestamp,
    ) -> Result<Option<RateLimit>, StoreError> {
        let row: Option<(Option<i64>, i64)> = self
            .conn
            .query_row(
                "SELECT rate_limited_until_ms, rate_limit_streak FROM agents WHERE id = ?1",
                [agent.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(until), streak)) = row else {
            return Ok(None);
        };
        let until = Timestamp(u64::try_from(until).unwrap_or(0));
        if until <= now {
            return Ok(None);
        }
        Ok(Some(RateLimit {
            until,
            streak: u32::try_from(streak).unwrap_or(u32::MAX),
        }))
    }

    /// A run worked: restart the fallback streak. A deadline stays in place so an
    /// overlapping run cannot bypass it and expiry can still be logged.
    pub fn reset_rate_limit_streak(&self, agent: &AgentId) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE agents SET rate_limit_streak = 0 WHERE id = ?1 AND rate_limit_streak <> 0",
            [agent.as_str()],
        )?;
        Ok(())
    }

    /// Log each elapsed deadline once and clear it, keeping its streak for the next run.
    pub fn expire_rate_limits(&self, now: Timestamp) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        expire(&tx, now)?;
        tx.commit()?;
        Ok(())
    }
}

fn expire(tx: &Transaction<'_>, now: Timestamp) -> Result<(), StoreError> {
    let now = ms_to_sql(now.0);
    tx.execute(
        "INSERT INTO events (at_ms, kind, agent_id, message)
         SELECT ?1, 'rate_limit_over', id,
                'rate limit over for ' || id || ' (lifted at ' || rate_limited_until_ms || 'ms)'
         FROM agents WHERE rate_limited_until_ms <= ?1",
        [now],
    )?;
    tx.execute(
        "UPDATE agents SET rate_limited_until_ms = NULL WHERE rate_limited_until_ms <= ?1",
        [now],
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use swarm_core::ProviderKind;

    use super::*;
    use crate::NewAgent;

    fn store_with(id: &str) -> (Store, AgentId) {
        let store = Store::open_in_memory().unwrap();
        let id = AgentId::new(id).unwrap();
        store
            .add_agent(NewAgent::new(id.clone(), ProviderKind::Claude))
            .unwrap();
        (store, id)
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let b = Backoff {
            base: Duration::from_secs(60),
            max: Duration::from_secs(600),
        };
        assert_eq!(b.wait(0), Duration::from_secs(60));
        assert_eq!(b.wait(1), Duration::from_secs(60));
        assert_eq!(b.wait(2), Duration::from_secs(120));
        assert_eq!(b.wait(4), Duration::from_secs(480));
        assert_eq!(b.wait(5), Duration::from_secs(600));
        assert_eq!(b.wait(u32::MAX), Duration::from_secs(600));
        assert_eq!(Backoff::DEFAULT.wait(6), Duration::from_secs(30 * 60));
    }

    #[test]
    fn provider_reset_time_wins_when_in_the_future() {
        let (store, id) = store_with("a");
        let now = Timestamp(1_000_000);
        let got = store
            .record_rate_limit(&id, Some(Timestamp(5_000_000)), now, Backoff::default())
            .unwrap();
        assert_eq!(
            got,
            RateLimit {
                until: Timestamp(5_000_000),
                streak: 1
            }
        );
        assert_eq!(store.rate_limit(&id, now).unwrap(), Some(got));
        // A reset time in the past falls back to the backoff, so the agent cannot spin.
        let got = store
            .record_rate_limit(&id, Some(Timestamp(1)), now, Backoff::default())
            .unwrap();
        assert_eq!(got.streak, 2);
        assert_eq!(got.until, Timestamp(1_000_000 + 120_000));
        assert!(store.rate_limit(&id, now).unwrap().is_some());
    }

    #[test]
    fn limit_expires_and_clear_resets_the_streak() {
        let (store, id) = store_with("a");
        let now = Timestamp(1_000);
        let first = store
            .record_rate_limit(&id, None, now, Backoff::default())
            .unwrap();
        assert_eq!(first.until, Timestamp(61_000));
        assert!(store.rate_limit(&id, Timestamp(60_999)).unwrap().is_some());
        assert!(store.rate_limit(&id, Timestamp(61_000)).unwrap().is_none());
        store.reset_rate_limit_streak(&id).unwrap();
        let again = store
            .record_rate_limit(&id, None, now, Backoff::default())
            .unwrap();
        assert_eq!(again.streak, 1, "streak restarts after a success");
    }

    #[test]
    fn unknown_agent_is_an_error_not_a_panic() {
        let store = Store::open_in_memory().unwrap();
        let ghost = AgentId::new("ghost").unwrap();
        assert!(
            store
                .record_rate_limit(&ghost, None, Timestamp(0), Backoff::default())
                .is_err()
        );
        assert_eq!(store.rate_limit(&ghost, Timestamp(0)).unwrap(), None);
        store.reset_rate_limit_streak(&ghost).unwrap();
    }
}
