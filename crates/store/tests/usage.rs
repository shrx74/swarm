//! Per-run persistence and aggregation.

#![allow(clippy::unwrap_used)]

use swarm_core::{AgentId, ProviderKind};
use swarm_store::{AgentUsageTotals, NewAgent, Store, StoreError, UsageRecord};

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
