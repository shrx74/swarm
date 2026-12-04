//! Usage-limit state per agent: when it may be tried again, and how many limits in a row.

use std::time::Duration;

use rusqlite::{OptionalExtension, params};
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
        Self {
            base: Duration::from_secs(60),
            max: Duration::from_secs(60 * 60),
        }
    }
}

impl Backoff {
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
    /// Record that `agent` hit a usage limit at `now`. Uses `reset_at` when the provider gave
    /// one (and it is in the future), otherwise `backoff` grown by the streak.
    pub fn record_rate_limit(
        &self,
        agent: &AgentId,
        reset_at: Option<Timestamp>,
        now: Timestamp,
        backoff: Backoff,
    ) -> Result<RateLimit, StoreError> {
        let streak: i64 = self
            .conn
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
        self.conn.execute(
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
        Ok(RateLimit { until, streak })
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

    /// A run on `agent` worked: forget its limit and streak.
    pub fn clear_rate_limit(&self, agent: &AgentId) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE agents SET rate_limited_until_ms = NULL, rate_limit_streak = 0
             WHERE id = ?1 AND (rate_limited_until_ms IS NOT NULL OR rate_limit_streak <> 0)",
            [agent.as_str()],
        )?;
        Ok(())
    }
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
        // A reset time in the past falls back to the backoff.
        let got = store
            .record_rate_limit(&id, Some(Timestamp(1)), now, Backoff::default())
            .unwrap();
        assert_eq!(got.streak, 2);
        assert_eq!(got.until, Timestamp(1_000_000 + 120_000));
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
        store.clear_rate_limit(&id).unwrap();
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
        store.clear_rate_limit(&ghost).unwrap();
    }
}
