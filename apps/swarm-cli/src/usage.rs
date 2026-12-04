//! `swarm-cli usage`: per-agent windowed tokens and remaining / budget summary.

use std::io::Write;

use swarm_core::Timestamp;
use swarm_engine::{AgentUsageView, usage_views};

use crate::Cli;
use crate::agent;

/// Print a usage summary for every agent.
pub fn show(cli: &Cli, as_json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let views = usage_views(&cli.store, Timestamp::now())?;
    if as_json {
        writeln!(out, "{}", serde_json::to_string_pretty(&views)?)?;
        return Ok(());
    }
    if views.is_empty() {
        writeln!(
            out,
            "No agents yet. Add one with: swarm-cli agent add <provider> <id>"
        )?;
        return Ok(());
    }
    for (i, view) in views.iter().enumerate() {
        if i > 0 {
            writeln!(out)?;
        }
        write_block(view, out)?;
    }
    Ok(())
}

fn write_block(view: &AgentUsageView, out: &mut dyn Write) -> anyhow::Result<()> {
    writeln!(
        out,
        "{}  ({})  {}",
        view.id.as_str(),
        view.provider.as_str(),
        view.display_name
    )?;
    writeln!(
        out,
        "  tokens  5h {}  24h {}  7d {}",
        view.last_5h.total_tokens, view.last_24h.total_tokens, view.last_7d.total_tokens
    )?;
    writeln!(
        out,
        "  cost    5h ${}  24h ${}  7d ${}  (estimate)",
        agent::dollars(view.last_5h.cost_usd_micros),
        agent::dollars(view.last_24h.cost_usd_micros),
        agent::dollars(view.last_7d.cost_usd_micros)
    )?;
    writeln!(out, "  {}", view.remaining_line())?;
    Ok(())
}

/// Print total attempts, scored worker pass rates and reported tokens by tier.
pub fn show_by_tier(cli: &Cli, as_json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let rows = cli.store.usage_by_tier()?;
    let pass_rate = |row: &swarm_store::TierUsage| {
        (row.worker_total != 0).then(|| row.worker_passed as f64 / row.worker_total as f64)
    };
    if as_json {
        let json: Vec<_> = rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "tier": row.tier,
                    "attempts": row.attempts,
                    "worker_passed": row.worker_passed,
                    "worker_total": row.worker_total,
                    "pass_rate": pass_rate(row),
                    "tokens": row.tokens,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&json)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "{:<10} {:>10} {:>17} {:>12}",
        "Tier", "Attempts", "Worker pass rate", "Tokens"
    )?;
    for row in rows {
        let rate = pass_rate(&row)
            .map_or_else(|| "n/a".to_owned(), |rate| format!("{:.1}%", rate * 100.0));
        writeln!(
            out,
            "{:<10} {:>10} {:>17} {:>12}",
            row.tier.as_str(),
            row.attempts,
            rate,
            row.tokens
        )?;
    }
    Ok(())
}
