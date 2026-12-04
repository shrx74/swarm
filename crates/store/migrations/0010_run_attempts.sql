CREATE TABLE run_attempts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    task_id       INTEGER NOT NULL REFERENCES tasks (id),
    agent_id      TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('worker', 'triage', 'plan', 'review')),
    tier          TEXT NOT NULL CHECK (tier IN ('light', 'standard', 'heavy')),
    attempt       INTEGER NOT NULL CHECK (attempt > 0),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    ended_at_ms   INTEGER CHECK (ended_at_ms >= started_at_ms),
    outcome       TEXT NOT NULL CHECK (outcome IN (
        'running', 'passed', 'failed_checks', 'rejected', 'run_failed', 'held',
        'rate_limited', 'cancelled', 'timed_out'
    )),
    task_type     TEXT NOT NULL,
    CHECK ((outcome = 'running') = (ended_at_ms IS NULL)),
    UNIQUE (task_id, role, attempt)
) STRICT;

CREATE INDEX run_attempts_by_agent_time ON run_attempts (agent_id, started_at_ms);
CREATE INDEX run_attempts_by_task ON run_attempts (task_id);

ALTER TABLE run_usage ADD COLUMN attempt_id INTEGER REFERENCES run_attempts (id);
CREATE UNIQUE INDEX run_usage_by_attempt ON run_usage (attempt_id) WHERE attempt_id IS NOT NULL;

CREATE TABLE rate_limit_pauses (
    agent_id      TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    until_ms      INTEGER NOT NULL CHECK (until_ms >= started_at_ms),
    PRIMARY KEY (agent_id, started_at_ms)
) STRICT;

-- Carry over still-recorded deadlines. The agent update time is the available start time in v9.
INSERT INTO rate_limit_pauses (agent_id, started_at_ms, until_ms)
    SELECT id, min(updated_at_ms, rate_limited_until_ms), rate_limited_until_ms
    FROM agents WHERE rate_limited_until_ms IS NOT NULL;
