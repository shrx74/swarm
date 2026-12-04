-- 0005: token counts and estimated cost reported by a provider for one run.
-- NULL means the provider did not report that figure. Like events and task_runs, the
-- agent id is kept as history even after an agent is removed.

CREATE TABLE run_usage (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    task_id            INTEGER NOT NULL REFERENCES tasks (id),
    agent_id           TEXT    NOT NULL,
    recorded_at_ms     INTEGER NOT NULL,
    input_tokens       INTEGER CHECK (input_tokens >= 0),
    output_tokens      INTEGER CHECK (output_tokens >= 0),
    cache_read_tokens  INTEGER CHECK (cache_read_tokens >= 0),
    cost_usd_micros    INTEGER CHECK (cost_usd_micros >= 0),
    CHECK (coalesce(input_tokens, output_tokens, cache_read_tokens, cost_usd_micros) IS NOT NULL)
) STRICT;

CREATE INDEX run_usage_by_task ON run_usage (task_id, id);
CREATE INDEX run_usage_by_agent ON run_usage (agent_id);
