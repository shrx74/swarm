-- 0008: task effort and the actual tier on every provider attempt.
ALTER TABLE tasks ADD COLUMN effort_tier TEXT
    CHECK (effort_tier IN ('light', 'standard', 'heavy'));

-- Keep usage rows and their ids. New runs can be recorded even without usage figures.
ALTER TABLE run_usage RENAME TO run_usage_v7;

CREATE TABLE run_usage (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    task_id            INTEGER NOT NULL REFERENCES tasks (id),
    agent_id           TEXT    NOT NULL,
    recorded_at_ms     INTEGER NOT NULL,
    input_tokens       INTEGER CHECK (input_tokens >= 0),
    output_tokens      INTEGER CHECK (output_tokens >= 0),
    cache_read_tokens  INTEGER CHECK (cache_read_tokens >= 0),
    cost_usd_micros    INTEGER CHECK (cost_usd_micros >= 0),
    effort_tier        TEXT CHECK (effort_tier IN ('light', 'standard', 'heavy'))
) STRICT;

INSERT INTO run_usage (id, task_id, agent_id, recorded_at_ms, input_tokens,
                       output_tokens, cache_read_tokens, cost_usd_micros)
    SELECT id, task_id, agent_id, recorded_at_ms, input_tokens,
           output_tokens, cache_read_tokens, cost_usd_micros FROM run_usage_v7;
DROP TABLE run_usage_v7;

CREATE INDEX run_usage_by_task ON run_usage (task_id, id);
CREATE INDEX run_usage_by_agent ON run_usage (agent_id);
