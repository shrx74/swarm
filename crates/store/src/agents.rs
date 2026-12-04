//! The `agents` table.

use rusqlite::{OptionalExtension, Row, params};
use swarm_core::{Agent, AgentId, ProviderKind, Timestamp};

use crate::migrate::ms_to_sql;
use crate::{Store, StoreError};

/// Highest per-account concurrency cap (matches the table's CHECK).
pub const MAX_CONCURRENCY: u8 = 16;
/// Longest display name.
pub const MAX_DISPLAY_NAME: usize = 64;

/// Optional per-agent token budgets for Codex / Cursor "used vs budget" estimates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentBudget {
    /// Token ceiling for a rolling 5-hour window (`None` = not set).
    pub tokens_5h: Option<u64>,
    /// Token ceiling for a rolling 7-day window (`None` = not set).
    pub tokens_7d: Option<u64>,
}

/// An agent as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRecord {
    /// Unique id; also the profile folder name.
    pub id: AgentId,
    /// Name shown in the UI.
    pub display_name: String,
    /// Which CLI it runs.
    pub provider: ProviderKind,
    /// Whether it is the orchestrator (at most one).
    pub is_orchestrator: bool,
    /// Parallel runs allowed on this login (1–16).
    pub concurrency_cap: u8,
    /// Model override; `None` uses the account default.
    pub model: Option<String>,
    /// Optional token budgets (Codex / Cursor estimates).
    pub budget: AgentBudget,
    /// When it was added.
    pub created_at: Timestamp,
    /// Last change.
    pub updated_at: Timestamp,
}

impl AgentRecord {
    /// The domain agent, starting `LoggedOut` until a login check says otherwise.
    pub fn to_agent(&self) -> Agent {
        let mut agent = Agent::new(self.id.clone(), self.display_name.clone(), self.provider);
        agent.is_orchestrator = self.is_orchestrator;
        agent
    }
}

/// What the user enters to add an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgent {
    /// Unique id.
    pub id: AgentId,
    /// Name shown in the UI (defaults to the id when blank).
    pub display_name: String,
    /// Which CLI it runs.
    pub provider: ProviderKind,
    /// Parallel runs allowed (default 1).
    pub concurrency_cap: u8,
    /// Model override.
    pub model: Option<String>,
}

impl NewAgent {
    /// An agent with the defaults: display name = id, cap 1, account-default model.
    pub fn new(id: AgentId, provider: ProviderKind) -> Self {
        Self {
            display_name: id.as_str().to_owned(),
            id,
            provider,
            concurrency_cap: 1,
            model: None,
        }
    }
}

const COLUMNS: &str = "id, display_name, provider, is_orchestrator, concurrency_cap, model, \
                       budget_5h_tokens, budget_7d_tokens, created_at_ms, updated_at_ms";

impl Store {
    /// Add an agent. Fails if the id is taken.
    pub fn add_agent(&self, new: NewAgent) -> Result<AgentRecord, StoreError> {
        let display_name = clean_display_name(&new.display_name, &new.id)?;
        check_cap(new.concurrency_cap)?;
        let model = clean_model(new.model.as_deref())?;
        let now = Timestamp::now();
        let inserted = self.conn.execute(
            "INSERT INTO agents (id, display_name, provider, is_orchestrator, concurrency_cap,
                                 model, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?6)
             ON CONFLICT (id) DO NOTHING",
            params![
                new.id.as_str(),
                display_name,
                new.provider.as_str(),
                new.concurrency_cap,
                model,
                ms_to_sql(now.0),
            ],
        )?;
        if inserted == 0 {
            return Err(StoreError::AgentExists(new.id.as_str().to_owned()));
        }
        self.agent(&new.id)?
            .ok_or_else(|| StoreError::AgentNotFound(new.id.as_str().to_owned()))
    }

    /// One agent, if it exists.
    pub fn agent(&self, id: &AgentId) -> Result<Option<AgentRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agents WHERE id = ?1"),
                [id.as_str()],
                read_raw,
            )
            .optional()?;
        row.map(RawAgent::into_record).transpose()
    }

    /// All agents, oldest first.
    pub fn agents(&self) -> Result<Vec<AgentRecord>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agents ORDER BY created_at_ms, id"
        ))?;
        let raws = stmt
            .query_map([], read_raw)?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter().map(RawAgent::into_record).collect()
    }

    /// How many agents use `provider`.
    pub fn count_agents(&self, provider: ProviderKind) -> Result<usize, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM agents WHERE provider = ?1",
            [provider.as_str()],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Remove an agent. Returns whether it existed. (Its profile folder is the caller's job.)
    pub fn remove_agent(&self, id: &AgentId) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .execute("DELETE FROM agents WHERE id = ?1", [id.as_str()])?
            > 0)
    }

    /// Make `id` the orchestrator (and no one else), or clear the role with `None`.
    pub fn set_orchestrator(&mut self, id: Option<&AgentId>) -> Result<(), StoreError> {
        let now = ms_to_sql(Timestamp::now().0);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE agents SET is_orchestrator = 0, updated_at_ms = ?1 WHERE is_orchestrator = 1",
            [now],
        )?;
        if let Some(id) = id {
            let n = tx.execute(
                "UPDATE agents SET is_orchestrator = 1, updated_at_ms = ?1 WHERE id = ?2",
                params![now, id.as_str()],
            )?;
            if n == 0 {
                // Dropping the transaction rolls the clear back.
                return Err(StoreError::AgentNotFound(id.as_str().to_owned()));
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The orchestrator, if one is set.
    pub fn orchestrator(&self) -> Result<Option<AgentRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agents WHERE is_orchestrator = 1"),
                [],
                read_raw,
            )
            .optional()?;
        row.map(RawAgent::into_record).transpose()
    }

    /// Change how many runs may share this agent's login at once (1–16).
    pub fn set_concurrency_cap(&self, id: &AgentId, cap: u8) -> Result<(), StoreError> {
        check_cap(cap)?;
        self.update(
            id,
            "concurrency_cap = ?1",
            rusqlite::types::Value::from(cap),
        )
    }

    /// Change the model override (`None` = account default).
    pub fn set_model(&self, id: &AgentId, model: Option<&str>) -> Result<(), StoreError> {
        let value = match clean_model(model)? {
            Some(m) => rusqlite::types::Value::Text(m),
            None => rusqlite::types::Value::Null,
        };
        self.update(id, "model = ?1", value)
    }

    /// Change the display name.
    pub fn rename_agent(&self, id: &AgentId, display_name: &str) -> Result<(), StoreError> {
        let name = clean_display_name(display_name, id)?;
        self.update(id, "display_name = ?1", rusqlite::types::Value::Text(name))
    }

    /// The agent's optional token budgets.
    pub fn agent_budget(&self, id: &AgentId) -> Result<AgentBudget, StoreError> {
        Ok(self
            .agent(id)?
            .ok_or_else(|| StoreError::AgentNotFound(id.as_str().to_owned()))?
            .budget)
    }

    /// Set or clear the agent's optional token budgets. Pass `None` fields to leave them
    /// unchanged; use [`Self::clear_agent_budget`] to clear both.
    pub fn set_agent_budget(
        &self,
        id: &AgentId,
        tokens_5h: Option<Option<u64>>,
        tokens_7d: Option<Option<u64>>,
    ) -> Result<AgentBudget, StoreError> {
        let mut budget = self.agent_budget(id)?;
        if let Some(v) = tokens_5h {
            budget.tokens_5h = check_budget(v, "5h")?;
        }
        if let Some(v) = tokens_7d {
            budget.tokens_7d = check_budget(v, "7d")?;
        }
        let n = self.conn.execute(
            "UPDATE agents SET budget_5h_tokens = ?1, budget_7d_tokens = ?2, updated_at_ms = ?3
             WHERE id = ?4",
            params![
                budget
                    .tokens_5h
                    .map(|v| to_sql_u64("5h budget", v))
                    .transpose()?,
                budget
                    .tokens_7d
                    .map(|v| to_sql_u64("7d budget", v))
                    .transpose()?,
                ms_to_sql(Timestamp::now().0),
                id.as_str(),
            ],
        )?;
        if n == 0 {
            return Err(StoreError::AgentNotFound(id.as_str().to_owned()));
        }
        Ok(budget)
    }

    /// Clear both token budgets on the agent.
    pub fn clear_agent_budget(&self, id: &AgentId) -> Result<(), StoreError> {
        self.set_agent_budget(id, Some(None), Some(None))?;
        Ok(())
    }

    fn update(
        &self,
        id: &AgentId,
        set: &str,
        value: rusqlite::types::Value,
    ) -> Result<(), StoreError> {
        let n = self.conn.execute(
            &format!("UPDATE agents SET {set}, updated_at_ms = ?2 WHERE id = ?3"),
            params![value, ms_to_sql(Timestamp::now().0), id.as_str()],
        )?;
        if n == 0 {
            return Err(StoreError::AgentNotFound(id.as_str().to_owned()));
        }
        Ok(())
    }
}

/// A row before validation.
struct RawAgent {
    id: String,
    display_name: String,
    provider: String,
    is_orchestrator: i64,
    concurrency_cap: i64,
    model: Option<String>,
    budget_5h_tokens: Option<i64>,
    budget_7d_tokens: Option<i64>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn read_raw(r: &Row<'_>) -> rusqlite::Result<RawAgent> {
    Ok(RawAgent {
        id: r.get(0)?,
        display_name: r.get(1)?,
        provider: r.get(2)?,
        is_orchestrator: r.get(3)?,
        concurrency_cap: r.get(4)?,
        model: r.get(5)?,
        budget_5h_tokens: r.get(6)?,
        budget_7d_tokens: r.get(7)?,
        created_at_ms: r.get(8)?,
        updated_at_ms: r.get(9)?,
    })
}

impl RawAgent {
    fn into_record(self) -> Result<AgentRecord, StoreError> {
        let corrupt = |what: &str| StoreError::Corrupt(format!("agent {:?}: {what}", self.id));
        let id = AgentId::new(self.id.clone()).map_err(|_| corrupt("invalid id"))?;
        let provider = self
            .provider
            .parse::<ProviderKind>()
            .map_err(|_| corrupt("unknown provider"))?;
        let concurrency_cap = u8::try_from(self.concurrency_cap)
            .ok()
            .filter(|c| (1..=MAX_CONCURRENCY).contains(c))
            .ok_or_else(|| corrupt("concurrency cap out of range"))?;
        let ms = |v: i64| Timestamp(u64::try_from(v).unwrap_or(0));
        let budget_tokens = |v: Option<i64>, label: &str| -> Result<Option<u64>, StoreError> {
            v.map(|n| {
                u64::try_from(n)
                    .ok()
                    .filter(|t| *t > 0)
                    .ok_or_else(|| corrupt(&format!("{label} budget out of range")))
            })
            .transpose()
        };
        Ok(AgentRecord {
            id,
            display_name: self.display_name,
            provider,
            is_orchestrator: self.is_orchestrator == 1,
            concurrency_cap,
            model: self.model,
            budget: AgentBudget {
                tokens_5h: budget_tokens(self.budget_5h_tokens, "5h")?,
                tokens_7d: budget_tokens(self.budget_7d_tokens, "7d")?,
            },
            created_at: ms(self.created_at_ms),
            updated_at: ms(self.updated_at_ms),
        })
    }
}

fn check_budget(value: Option<u64>, label: &str) -> Result<Option<u64>, StoreError> {
    match value {
        None => Ok(None),
        Some(0) => Err(StoreError::InvalidValue(format!(
            "{label} budget must be greater than zero"
        ))),
        Some(v) => {
            to_sql_u64(&format!("{label} budget"), v)?;
            Ok(Some(v))
        }
    }
}

fn to_sql_u64(field: &str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidValue(format!("{field} exceeds i64::MAX")))
}

fn check_cap(cap: u8) -> Result<(), StoreError> {
    if (1..=MAX_CONCURRENCY).contains(&cap) {
        Ok(())
    } else {
        Err(StoreError::InvalidValue(format!(
            "concurrency cap must be 1–{MAX_CONCURRENCY}, got {cap}"
        )))
    }
}

fn clean_display_name(name: &str, id: &AgentId) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(id.as_str().to_owned());
    }
    if name.chars().count() > MAX_DISPLAY_NAME || name.chars().any(char::is_control) {
        return Err(StoreError::InvalidValue(format!(
            "display name must be at most {MAX_DISPLAY_NAME} characters with no control characters"
        )));
    }
    Ok(name.to_owned())
}

fn clean_model(model: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    // Passed to the CLI as one argument: keep it a plain identifier.
    let ok = model.len() <= 128
        && !model.starts_with('-')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/[]=,".contains(c));
    if ok {
        Ok(Some(model.to_owned()))
    } else {
        Err(StoreError::InvalidValue(format!(
            "model {model:?} is not a plain model name"
        )))
    }
}
