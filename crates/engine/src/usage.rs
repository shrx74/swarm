//! Per-agent usage view shared by the CLI and the dashboard.
//!
//! Builds windowed token totals, hourly buckets, and a typed "remaining" model from data
//! Swarm already stores (run usage, rate limits, budgets, Antigravity quota snapshots).

use serde::{Deserialize, Serialize};
use swarm_core::{AgentId, ProviderKind, TaskId, Timestamp};
use swarm_store::{
    AgentRecord, BUCKET_1H_MS, QuotaBucket, QuotaSnapshot, RateLimit, Store, StoreError,
    UsageBucket, WINDOW_5H_MS, WINDOW_7D_MS, WINDOW_24H_MS, WindowUsage,
};

/// Antigravity remaining % at or below this is treated as near-limit (routing warning).
pub const AGY_NEAR_LIMIT_REMAINING_PERCENT: u8 = 10;
/// Budget used % at or above this is treated as near-limit (routing warning).
pub const BUDGET_NEAR_LIMIT_USED_PERCENT: u16 = 90;
/// How many recent tasks the usage dashboard cost table shows.
pub const USAGE_RECENT_TASKS: usize = 40;

/// Everything the usage dashboard / `swarm-cli usage` needs for one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsageView {
    /// Agent id.
    pub id: AgentId,
    /// Display name.
    pub display_name: String,
    /// Provider CLI.
    pub provider: ProviderKind,
    /// Tokens and cost for the last 5 hours.
    pub last_5h: WindowUsage,
    /// Tokens and cost for the last 24 hours.
    pub last_24h: WindowUsage,
    /// Tokens and cost for the last 7 days.
    pub last_7d: WindowUsage,
    /// Hourly buckets covering the last 24 hours (for charts).
    pub buckets_24h: Vec<UsageBucket>,
    /// Provider-specific remaining / budget model.
    pub remaining: RemainingStatus,
}

impl AgentUsageView {
    /// One-line remaining summary for the terminal (includes the estimate label when needed).
    pub fn remaining_line(&self) -> String {
        self.remaining.summary_line(self.provider)
    }
}

/// Typed remaining / headroom model. Not free-text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemainingStatus {
    /// Exact remaining percentages from Antigravity's `agy usage --json`.
    Agy {
        /// Latest snapshot, when one has been stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<QuotaSnapshot>,
    },
    /// Claude rate-limit status from Swarm's stored limit.
    Claude {
        /// Whether a limit is active, and when it lifts.
        status: ClaudeRemaining,
    },
    /// Codex / Cursor user-set token budgets (clearly labelled an estimate).
    Budget {
        /// Rolling 5-hour budget vs tokens used in that window.
        window_5h: BudgetRemaining,
        /// Rolling 7-day budget vs tokens used in that window.
        window_7d: BudgetRemaining,
    },
}

/// Claude's remaining line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClaudeRemaining {
    /// No active rate limit recorded.
    Ok,
    /// Rate-limited until `until` (countdown from `resets_in_ms`).
    Limited {
        /// Absolute reset time.
        until: Timestamp,
        /// Milliseconds until reset at the time the view was built.
        resets_in_ms: u64,
    },
}

/// One budget window for Codex / Cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BudgetRemaining {
    /// The user has not set a budget for this window.
    NoBudgetSet,
    /// Budget is set; percentages are an estimate from recorded run tokens.
    Estimate {
        /// User-configured ceiling.
        budget_tokens: u64,
        /// Tokens used in the window (input + output).
        used_tokens: u64,
        /// Percent of the budget used (may exceed 100).
        percent_used: u16,
    },
}

impl RemainingStatus {
    /// Terminal summary matching the M10.5 wording.
    pub fn summary_line(&self, provider: ProviderKind) -> String {
        match self {
            Self::Agy { snapshot: None } => "agy: no quota snapshot yet".to_owned(),
            Self::Agy {
                snapshot: Some(snapshot),
            } => {
                let Some(tightest) = tightest_bucket(&snapshot.buckets) else {
                    return "agy: no quota snapshot yet".to_owned();
                };
                let window = display_window(&tightest.window);
                match tightest.reset_at {
                    Some(at) => format!(
                        "agy: {}% {window} left, resets {}",
                        tightest.remaining_percent,
                        format_timestamp(at)
                    ),
                    None => format!("agy: {}% {window} left", tightest.remaining_percent),
                }
            }
            Self::Claude {
                status: ClaudeRemaining::Ok,
            } => "claude: ok".to_owned(),
            Self::Claude {
                status:
                    ClaudeRemaining::Limited {
                        resets_in_ms,
                        until: _,
                    },
            } => format!(
                "claude: rate-limited, resets in {}",
                format_duration_ms(*resets_in_ms)
            ),
            Self::Budget {
                window_5h,
                window_7d,
            } => budget_summary(provider, window_5h, window_7d),
        }
    }
}

/// One row in the usage dashboard cost-per-task table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCostRow {
    /// Task id.
    pub task: TaskId,
    /// Short title (prompt, may already be truncated by the store reader).
    pub title: String,
    /// Input + output tokens across recorded runs.
    pub tokens: u64,
    /// Estimated cost in millionths of a US dollar.
    pub cost_usd_micros: u64,
    /// Effort tier when recorded; `None` for historical usage without a tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

/// Payload for [`crate::Event::Usage`]: agent cards plus the recent cost table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDashboard {
    /// One entry per agent (oldest first), with near-limit flags.
    pub agents: Vec<AgentUsageEntry>,
    /// Newest tasks with recorded usage first.
    pub recent_tasks: Vec<TaskCostRow>,
}

/// An agent usage card plus the near-limit routing warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsageEntry {
    /// Windowed tokens, buckets, remaining model.
    pub usage: AgentUsageView,
    /// True when Swarm should prefer other agents (rate-limited / low quota / high budget use).
    pub near_limit: bool,
    /// Short reason when [`Self::near_limit`] is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_limit_reason: Option<String>,
}

/// Build the usage view for every agent (oldest first).
pub fn usage_views(store: &Store, now: Timestamp) -> Result<Vec<AgentUsageView>, StoreError> {
    store
        .agents()?
        .into_iter()
        .map(|agent| agent_usage_view(store, &agent, now))
        .collect()
}

/// Build the full usage dashboard (agent cards + recent task costs).
pub fn usage_dashboard(store: &Store, now: Timestamp) -> Result<UsageDashboard, StoreError> {
    let agents = store
        .agents()?
        .into_iter()
        .map(|agent| {
            let usage = agent_usage_view(store, &agent, now)?;
            let rate_limited = store.rate_limit(&agent.id, now)?.is_some();
            let warning = near_limit_warning(&usage, rate_limited);
            Ok(AgentUsageEntry {
                near_limit: warning.is_some(),
                near_limit_reason: warning.map(str::to_owned),
                usage,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let recent_tasks = store
        .recent_task_usage(USAGE_RECENT_TASKS)?
        .into_iter()
        .map(|row| TaskCostRow {
            task: row.task,
            title: row.prompt,
            tokens: row.input_tokens.saturating_add(row.output_tokens),
            cost_usd_micros: row.cost_usd_micros,
            tier: row.tier,
        })
        .collect();
    Ok(UsageDashboard {
        agents,
        recent_tasks,
    })
}

/// Whether this agent should show the "near limit → routing elsewhere" warning.
///
/// Thresholds live here (not in the UI): rate-limited, Antigravity remaining below
/// [`AGY_NEAR_LIMIT_REMAINING_PERCENT`], or budget used at/above
/// [`BUDGET_NEAR_LIMIT_USED_PERCENT`].
pub fn near_limit_warning(view: &AgentUsageView, rate_limited: bool) -> Option<&'static str> {
    if rate_limited {
        return Some("near limit → routing elsewhere (rate-limited)");
    }
    match &view.remaining {
        RemainingStatus::Agy {
            snapshot: Some(snapshot),
        } => tightest_bucket(&snapshot.buckets)
            .filter(|b| b.remaining_percent <= AGY_NEAR_LIMIT_REMAINING_PERCENT)
            .map(|_| "near limit → routing elsewhere (agy quota low)"),
        RemainingStatus::Budget {
            window_5h,
            window_7d,
        } => {
            if budget_near_limit(window_5h) || budget_near_limit(window_7d) {
                Some("near limit → routing elsewhere (budget nearly used)")
            } else {
                None
            }
        }
        RemainingStatus::Claude {
            status: ClaudeRemaining::Limited { .. },
        } => Some("near limit → routing elsewhere (rate-limited)"),
        RemainingStatus::Agy { snapshot: None } | RemainingStatus::Claude { .. } => None,
    }
}

fn budget_near_limit(window: &BudgetRemaining) -> bool {
    matches!(
        window,
        BudgetRemaining::Estimate { percent_used, .. }
            if *percent_used >= BUDGET_NEAR_LIMIT_USED_PERCENT
    )
}

/// Build the usage view for one agent record.
pub fn agent_usage_view(
    store: &Store,
    agent: &AgentRecord,
    now: Timestamp,
) -> Result<AgentUsageView, StoreError> {
    let since_5h = Timestamp(now.0.saturating_sub(WINDOW_5H_MS));
    let since_24h = Timestamp(now.0.saturating_sub(WINDOW_24H_MS));
    let since_7d = Timestamp(now.0.saturating_sub(WINDOW_7D_MS));
    let last_5h = store.agent_usage_window(&agent.id, since_5h, now)?;
    let last_24h = store.agent_usage_window(&agent.id, since_24h, now)?;
    let last_7d = store.agent_usage_window(&agent.id, since_7d, now)?;
    let buckets_24h = store.agent_usage_buckets(&agent.id, since_24h, now, BUCKET_1H_MS)?;
    let remaining = remaining_for(store, agent, &last_5h, &last_7d, now)?;
    Ok(AgentUsageView {
        id: agent.id.clone(),
        display_name: agent.display_name.clone(),
        provider: agent.provider,
        last_5h,
        last_24h,
        last_7d,
        buckets_24h,
        remaining,
    })
}

/// Convert a provider quota snapshot into the store shape and persist it.
pub fn persist_provider_quota(
    store: &Store,
    agent: &AgentId,
    fetched_at: Timestamp,
    snapshot: &swarm_providers::QuotaSnapshot,
) -> Result<(), StoreError> {
    let stored = QuotaSnapshot {
        fetched_at,
        headroom_permille: Some(snapshot.headroom_permille),
        buckets: snapshot
            .buckets
            .iter()
            .map(|b| QuotaBucket {
                id: b.id.clone(),
                window: b.window.clone(),
                remaining_percent: b.remaining_percent,
                reset_at: b.reset_at,
            })
            .collect(),
    };
    store.set_quota_snapshot(agent, &stored)
}

fn remaining_for(
    store: &Store,
    agent: &AgentRecord,
    last_5h: &WindowUsage,
    last_7d: &WindowUsage,
    now: Timestamp,
) -> Result<RemainingStatus, StoreError> {
    Ok(match agent.provider {
        ProviderKind::Antigravity => RemainingStatus::Agy {
            snapshot: store.quota_snapshot(&agent.id)?,
        },
        ProviderKind::Claude => RemainingStatus::Claude {
            status: match store.rate_limit(&agent.id, now)? {
                Some(RateLimit { until, .. }) => ClaudeRemaining::Limited {
                    until,
                    resets_in_ms: until.0.saturating_sub(now.0),
                },
                None => ClaudeRemaining::Ok,
            },
        },
        ProviderKind::Codex | ProviderKind::Cursor => RemainingStatus::Budget {
            window_5h: budget_remaining(agent.budget.tokens_5h, last_5h.total_tokens),
            window_7d: budget_remaining(agent.budget.tokens_7d, last_7d.total_tokens),
        },
    })
}

fn budget_remaining(budget: Option<u64>, used: u64) -> BudgetRemaining {
    match budget {
        None => BudgetRemaining::NoBudgetSet,
        Some(budget_tokens) => BudgetRemaining::Estimate {
            budget_tokens,
            used_tokens: used,
            percent_used: percent_used(used, budget_tokens),
        },
    }
}

fn percent_used(used: u64, budget: u64) -> u16 {
    if budget == 0 {
        return 0;
    }
    let pct = used
        .saturating_mul(100)
        .checked_div(budget)
        .unwrap_or(0)
        .min(u64::from(u16::MAX));
    u16::try_from(pct).unwrap_or(u16::MAX)
}

fn tightest_bucket(buckets: &[QuotaBucket]) -> Option<&QuotaBucket> {
    buckets.iter().min_by_key(|b| b.remaining_percent)
}

fn display_window(window: &str) -> &str {
    match window {
        "5h" => "5h",
        "weekly" | "7d" => "weekly",
        other => other,
    }
}

fn budget_summary(
    provider: ProviderKind,
    window_5h: &BudgetRemaining,
    window_7d: &BudgetRemaining,
) -> String {
    let name = match provider {
        ProviderKind::Codex => "codex",
        ProviderKind::Cursor => "cursor",
        ProviderKind::Claude => "claude",
        ProviderKind::Antigravity => "agy",
    };
    // Prefer the 7-day line when set; else 5h; else "no budget set".
    match (window_7d, window_5h) {
        (BudgetRemaining::Estimate { percent_used, .. }, _) => {
            format!("{name}: {percent_used}% of 7d budget used (estimate)")
        }
        (_, BudgetRemaining::Estimate { percent_used, .. }) => {
            format!("{name}: {percent_used}% of 5h budget used (estimate)")
        }
        _ => format!("{name}: no budget set"),
    }
}

fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{mins}m")
        }
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

fn format_timestamp(at: Timestamp) -> String {
    let secs = at.0 / 1000;
    let (year, month, day, hour, minute) = civil_from_unix(secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

fn civil_from_unix(secs: u64) -> (i32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3600) as u32;
    let minute = ((rem % 3600) / 60) as u32;
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + i64::from(month <= 2)) as i32;
    (year, month, day, hour, minute)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use swarm_core::{AgentId, ProviderKind};
    use swarm_store::{NewAgent, UsageRecord, WINDOW_5H_MS, WINDOW_7D_MS};

    use super::*;

    fn store_with(provider: ProviderKind, id: &str) -> (Store, AgentRecord) {
        let store = Store::open_in_memory().unwrap();
        let id = AgentId::new(id).unwrap();
        let agent = store.add_agent(NewAgent::new(id, provider)).unwrap();
        (store, agent)
    }

    #[test]
    fn window_sums_ignore_records_outside_the_window() {
        let (store, agent) = store_with(ProviderKind::Codex, "c1");
        let task = store.add_task("t").unwrap();
        let now = Timestamp(WINDOW_7D_MS);
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cost_usd_micros: Some(1_000),
                    ..UsageRecord::default()
                },
                Timestamp(now.0 - 1_000),
            )
            .unwrap();
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(50),
                    ..UsageRecord::default()
                },
                Timestamp(now.0 - WINDOW_5H_MS - 1),
            )
            .unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert_eq!(view.last_5h.input_tokens, 100);
        assert_eq!(view.last_5h.output_tokens, 20);
        assert_eq!(view.last_5h.total_tokens, 120);
        assert_eq!(view.last_5h.cost_usd_micros, 1_000);
        assert_eq!(view.last_7d.input_tokens, 150);
    }

    #[test]
    fn hourly_buckets_cover_24h_and_place_records() {
        let (store, agent) = store_with(ProviderKind::Cursor, "cur");
        let task = store.add_task("t").unwrap();
        let now = Timestamp(WINDOW_24H_MS);
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                    ..UsageRecord::default()
                },
                Timestamp(3_600_000 + 10),
            )
            .unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert_eq!(view.buckets_24h.len(), 24);
        assert_eq!(view.buckets_24h[1].total_tokens, 10);
        assert_eq!(view.buckets_24h[0].total_tokens, 0);
        assert_eq!(view.buckets_24h[2].total_tokens, 0);
    }

    #[test]
    fn budget_set_clear_and_percent_used() {
        let (store, agent) = store_with(ProviderKind::Codex, "codex-1");
        let task = store.add_task("t").unwrap();
        let now = Timestamp(1_000_000);
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(40),
                    output_tokens: Some(10),
                    ..UsageRecord::default()
                },
                now,
            )
            .unwrap();
        store
            .set_agent_budget(&agent.id, Some(Some(100)), Some(Some(200)))
            .unwrap();
        let agent = store.agent(&agent.id).unwrap().unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert_eq!(
            view.remaining,
            RemainingStatus::Budget {
                window_5h: BudgetRemaining::Estimate {
                    budget_tokens: 100,
                    used_tokens: 50,
                    percent_used: 50,
                },
                window_7d: BudgetRemaining::Estimate {
                    budget_tokens: 200,
                    used_tokens: 50,
                    percent_used: 25,
                },
            }
        );
        assert_eq!(
            view.remaining_line(),
            "codex: 25% of 7d budget used (estimate)"
        );
        store.clear_agent_budget(&agent.id).unwrap();
        let agent = store.agent(&agent.id).unwrap().unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert_eq!(view.remaining_line(), "codex: no budget set");
    }

    #[test]
    fn agy_snapshot_persisted_and_shown() {
        let (store, agent) = store_with(ProviderKind::Antigravity, "agy-1");
        let now = Timestamp(1_700_000_000_000);
        let snapshot = swarm_providers::QuotaSnapshot {
            headroom_permille: 940,
            buckets: vec![swarm_providers::QuotaBucket {
                id: Some("pro-weekly".into()),
                window: "weekly".into(),
                remaining_percent: 94,
                reset_at: Some(Timestamp(now.0 + 3_600_000)),
            }],
        };
        persist_provider_quota(&store, &agent.id, now, &snapshot).unwrap();
        let loaded = store.quota_snapshot(&agent.id).unwrap().unwrap();
        assert_eq!(loaded.buckets[0].remaining_percent, 94);
        let view = agent_usage_view(&store, &agent, now).unwrap();
        let line = view.remaining_line();
        assert!(line.contains("agy: 94% weekly left"), "{line}");
        assert!(line.contains("resets"), "{line}");
    }

    #[test]
    fn claude_limited_until_is_shown() {
        let (store, agent) = store_with(ProviderKind::Claude, "claude-1");
        let now = Timestamp(1_000_000);
        store
            .record_rate_limit(
                &agent.id,
                Some(Timestamp(now.0 + 12 * 60_000)),
                now,
                swarm_store::Backoff::default(),
            )
            .unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert_eq!(
            view.remaining,
            RemainingStatus::Claude {
                status: ClaudeRemaining::Limited {
                    until: Timestamp(now.0 + 12 * 60_000),
                    resets_in_ms: 12 * 60_000,
                }
            }
        );
        assert_eq!(view.remaining_line(), "claude: rate-limited, resets in 12m");
        let later = Timestamp(now.0 + 12 * 60_000);
        let view = agent_usage_view(&store, &agent, later).unwrap();
        assert_eq!(view.remaining_line(), "claude: ok");
    }

    #[test]
    fn views_serialize_for_json() {
        let (store, agent) = store_with(ProviderKind::Claude, "c");
        let view = agent_usage_view(&store, &agent, Timestamp(0)).unwrap();
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["id"], "c");
        assert_eq!(json["remaining"]["kind"], "claude");
        assert_eq!(json["remaining"]["status"]["status"], "ok");
    }

    #[test]
    fn near_limit_when_rate_limited() {
        let (store, agent) = store_with(ProviderKind::Codex, "c");
        let now = Timestamp(1_000_000);
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert!(near_limit_warning(&view, false).is_none());
        assert!(
            near_limit_warning(&view, true)
                .unwrap()
                .contains("rate-limited")
        );
    }

    #[test]
    fn near_limit_when_agy_remaining_low() {
        let (store, agent) = store_with(ProviderKind::Antigravity, "agy");
        let now = Timestamp(1_000);
        let snapshot = swarm_providers::QuotaSnapshot {
            headroom_permille: 50,
            buckets: vec![swarm_providers::QuotaBucket {
                id: None,
                window: "weekly".into(),
                remaining_percent: AGY_NEAR_LIMIT_REMAINING_PERCENT,
                reset_at: None,
            }],
        };
        persist_provider_quota(&store, &agent.id, now, &snapshot).unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert!(
            near_limit_warning(&view, false)
                .unwrap()
                .contains("agy quota low")
        );
        // Just above the threshold: no warning.
        let snapshot = swarm_providers::QuotaSnapshot {
            headroom_permille: 110,
            buckets: vec![swarm_providers::QuotaBucket {
                id: None,
                window: "weekly".into(),
                remaining_percent: AGY_NEAR_LIMIT_REMAINING_PERCENT + 1,
                reset_at: None,
            }],
        };
        persist_provider_quota(&store, &agent.id, now, &snapshot).unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert!(near_limit_warning(&view, false).is_none());
    }

    #[test]
    fn near_limit_when_budget_nearly_used() {
        let (store, agent) = store_with(ProviderKind::Cursor, "cur");
        let task = store.add_task("t").unwrap();
        let now = Timestamp(1_000_000);
        store
            .set_agent_budget(&agent.id, Some(Some(100)), Some(None))
            .unwrap();
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(90),
                    output_tokens: Some(0),
                    ..UsageRecord::default()
                },
                now,
            )
            .unwrap();
        let agent = store.agent(&agent.id).unwrap().unwrap();
        let view = agent_usage_view(&store, &agent, now).unwrap();
        assert!(
            near_limit_warning(&view, false)
                .unwrap()
                .contains("budget nearly used")
        );
    }

    #[test]
    fn usage_dashboard_includes_recent_tasks_and_warnings() {
        let (store, agent) = store_with(ProviderKind::Claude, "claude-1");
        let task = store.add_task("fix the button").unwrap();
        let now = Timestamp(5_000);
        store
            .record_usage_at(
                task.id,
                &agent.id,
                &UsageRecord {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cost_usd_micros: Some(250),
                    ..UsageRecord::default()
                },
                now,
            )
            .unwrap();
        store
            .record_rate_limit(
                &agent.id,
                Some(Timestamp(now.0 + 60_000)),
                now,
                swarm_store::Backoff::default(),
            )
            .unwrap();
        let dash = usage_dashboard(&store, now).unwrap();
        assert_eq!(dash.agents.len(), 1);
        assert!(dash.agents[0].near_limit);
        assert_eq!(dash.recent_tasks.len(), 1);
        assert_eq!(dash.recent_tasks[0].task, task.id);
        assert_eq!(dash.recent_tasks[0].tokens, 15);
        assert_eq!(dash.recent_tasks[0].cost_usd_micros, 250);
        assert_eq!(dash.recent_tasks[0].tier.as_deref(), Some("standard"));
    }
}
