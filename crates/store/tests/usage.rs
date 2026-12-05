//! Per-run persistence and aggregation.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use swarm_core::{AgentId, ProviderKind, Timestamp};
use swarm_store::{
    AgentBudget, AgentUsageTotals, BUCKET_1H_MS, NewAgent, QuotaBucket, QuotaSnapshot, Store,
    StoreError, UsageRecord, WINDOW_5H_MS, WINDOW_24H_MS,
};

#[test]
fn records_partial_runs_and_totals_them_per_agent() {
    let store = Store::open_in_memory().unwrap();
    let task = store.add_task("one task").unwrap();
    let other_task = store.add_task("another task").unwrap();
    let a = AgentId::new("a").unwrap();
    let b = AgentId::new("b").unwrap();
    let idle = AgentId::new("idle").unwrap();
    for id in [&a, &b, &idle] {
        store
            .add_agent(NewAgent::new(id.clone(), ProviderKind::Codex))
            .unwrap();
    }

    let first = UsageRecord {
        input_tokens: Some(70),
        output_tokens: Some(5),
        cost_usd_micros: Some(1_500),
        ..UsageRecord::default()
    };
    let second = UsageRecord {
        input_tokens: Some(20),
        cache_read_tokens: Some(10),
        cost_usd_micros: Some(500),
        ..UsageRecord::default()
    };
    let zero = UsageRecord {
        output_tokens: Some(0),
        ..UsageRecord::default()
    };
    store.record_usage(task.id, &a, &first).unwrap();
    store.record_usage(task.id, &a, &second).unwrap();
    store.record_usage(other_task.id, &a, &zero).unwrap();
    store.record_usage(task.id, &b, &zero).unwrap();
    store.remove_agent(&b).unwrap();

    assert_eq!(
        store.usage_for_task(task.id).unwrap(),
        [first, second, zero]
    );
    let a_totals = AgentUsageTotals {
        runs: 3,
        input_tokens: 90,
        output_tokens: 5,
        cache_read_tokens: 10,
        cost_usd_micros: 2_000,
    };
    let idle_totals = AgentUsageTotals::default();
    assert_eq!(store.agent_usage_totals(&a).unwrap(), a_totals);
    assert_eq!(store.agent_usage_totals(&idle).unwrap(), idle_totals);
    assert_eq!(
        store.usage_totals_all().unwrap(),
        [
            (a, a_totals),
            (
                b,
                AgentUsageTotals {
                    runs: 1,
                    ..AgentUsageTotals::default()
                }
            ),
            (idle, idle_totals)
        ]
    );
}

#[test]
fn empty_usage_is_skipped_and_out_of_range_usage_is_rejected() {
    let store = Store::open_in_memory().unwrap();
    let task = store.add_task("check limits").unwrap();
    let agent = AgentId::new("worker").unwrap();
    store
        .record_usage(task.id, &agent, &UsageRecord::default())
        .unwrap();
    let out_of_range = UsageRecord {
        cost_usd_micros: Some(i64::MAX as u64 + 1),
        ..UsageRecord::default()
    };
    assert!(matches!(
        store.record_usage(task.id, &agent, &out_of_range),
        Err(StoreError::InvalidValue(_))
    ));
    assert!(store.usage_for_task(task.id).unwrap().is_empty());
    assert!(store.usage_totals_all().unwrap().is_empty());

    let max = UsageRecord {
        input_tokens: Some(i64::MAX as u64),
        ..UsageRecord::default()
    };
    store.record_usage(task.id, &agent, &max).unwrap();
    store.record_usage(task.id, &agent, &max).unwrap();
    assert_eq!(
        store.agent_usage_totals(&agent).unwrap().input_tokens,
        u64::MAX - 1
    );
    store.record_usage(task.id, &agent, &max).unwrap();
    assert!(matches!(
        store.agent_usage_totals(&agent),
        Err(StoreError::InvalidValue(_))
    ));
}

#[test]
fn window_sums_and_hourly_buckets() {
    let store = Store::open_in_memory().unwrap();
    let agent = AgentId::new("worker").unwrap();
    store
        .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
        .unwrap();
    let task = store.add_task("windows").unwrap();
    let now = Timestamp(WINDOW_24H_MS);
    store
        .record_usage_at(
            task.id,
            &agent,
            &UsageRecord {
                input_tokens: Some(10),
                output_tokens: Some(5),
                cost_usd_micros: Some(100),
                ..UsageRecord::default()
            },
            Timestamp(now.0 - 1_000),
        )
        .unwrap();
    store
        .record_usage_at(
            task.id,
            &agent,
            &UsageRecord {
                input_tokens: Some(99),
                ..UsageRecord::default()
            },
            Timestamp(now.0 - WINDOW_5H_MS - 1),
        )
        .unwrap();
    store
        .record_usage_at(
            task.id,
            &agent,
            &UsageRecord {
                input_tokens: Some(3),
                output_tokens: Some(1),
                ..UsageRecord::default()
            },
            Timestamp(3_600_000 + 5),
        )
        .unwrap();

    let five = store
        .agent_usage_window(&agent, Timestamp(now.0 - WINDOW_5H_MS), now)
        .unwrap();
    assert_eq!(five.input_tokens, 10);
    assert_eq!(five.output_tokens, 5);
    assert_eq!(five.total_tokens, 15);
    assert_eq!(five.cost_usd_micros, 100);

    let day = store
        .agent_usage_window(&agent, Timestamp(now.0 - WINDOW_24H_MS), now)
        .unwrap();
    assert_eq!(day.input_tokens, 112);
    assert_eq!(day.total_tokens, 118);

    let buckets = store
        .agent_usage_buckets(&agent, Timestamp(now.0 - WINDOW_24H_MS), now, BUCKET_1H_MS)
        .unwrap();
    assert_eq!(buckets.len(), 24);
    assert_eq!(buckets[1].total_tokens, 4);
    assert_eq!(buckets[23].total_tokens, 15);
}

#[test]
fn budget_and_quota_snapshot_round_trip() {
    let store = Store::open_in_memory().unwrap();
    let agent = AgentId::new("agy-1").unwrap();
    store
        .add_agent(NewAgent::new(agent.clone(), ProviderKind::Antigravity))
        .unwrap();
    assert_eq!(store.agent_budget(&agent).unwrap(), AgentBudget::default());
    store
        .set_agent_budget(&agent, Some(Some(1_000)), Some(Some(5_000)))
        .unwrap();
    assert_eq!(
        store.agent_budget(&agent).unwrap(),
        AgentBudget {
            tokens_5h: Some(1_000),
            tokens_7d: Some(5_000),
        }
    );
    store.clear_agent_budget(&agent).unwrap();
    assert_eq!(store.agent_budget(&agent).unwrap(), AgentBudget::default());

    let snapshot = QuotaSnapshot {
        fetched_at: Timestamp(42),
        headroom_permille: Some(416),
        buckets: vec![QuotaBucket {
            id: Some("flash-5h".into()),
            window: "5h".into(),
            remaining_percent: 41,
            reset_at: Some(Timestamp(99)),
        }],
    };
    store.set_quota_snapshot(&agent, &snapshot).unwrap();
    assert_eq!(store.quota_snapshot(&agent).unwrap(), Some(snapshot));
}

#[test]
fn recent_task_usage_uses_latest_recorded_effort() {
    use swarm_core::EffortTier;

    let store = Store::open_in_memory().unwrap();
    let agent = AgentId::new("worker").unwrap();
    store
        .add_agent(NewAgent::new(agent.clone(), ProviderKind::Codex))
        .unwrap();
    let standard = store.add_task("standard").unwrap().id;
    let retried = store.add_task("retried").unwrap().id;
    let usage = UsageRecord {
        input_tokens: Some(4),
        ..UsageRecord::default()
    };
    store.record_usage(standard, &agent, &usage).unwrap();
    store
        .record_run(retried, &agent, EffortTier::Light, &usage)
        .unwrap();
    store
        .record_run(retried, &agent, EffortTier::Heavy, &usage)
        .unwrap();

    let rows = store.recent_task_usage(2).unwrap();
    assert_eq!(rows[0].task, retried);
    assert_eq!(rows[0].tier.as_deref(), Some("heavy"));
    assert_eq!(rows[0].input_tokens, 8);
    assert_eq!(rows[1].task, standard);
    assert_eq!(rows[1].tier.as_deref(), Some("standard"));
}
