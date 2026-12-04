-- 0008: usage windows, per-agent token budgets, and the latest Antigravity quota snapshot.
-- Index supports per-agent sums and hourly buckets over recorded_at_ms.
-- Budgets are optional user-set ceilings for Codex / Cursor "used vs budget" estimates.
-- The quota snapshot is the last successful `agy usage --json` parse (percentages + reset
-- times), so the CLI can show remaining without calling agy again. No tokens.

CREATE INDEX IF NOT EXISTS run_usage_by_agent_time ON run_usage (agent_id, recorded_at_ms);

ALTER TABLE agents ADD COLUMN budget_5h_tokens INTEGER
    CHECK (budget_5h_tokens IS NULL OR budget_5h_tokens > 0);
ALTER TABLE agents ADD COLUMN budget_7d_tokens INTEGER
    CHECK (budget_7d_tokens IS NULL OR budget_7d_tokens > 0);

ALTER TABLE agents ADD COLUMN quota_snapshot_json TEXT;
ALTER TABLE agents ADD COLUMN quota_snapshot_at_ms INTEGER;
