-- 0001: agents.
-- One row per agent the user added. Runtime state (logged in, busy, rate limited) is not stored:
-- it is re-checked through the provider CLI at start-up. Tokens are never stored (golden rule 5).

CREATE TABLE agents (
    id               TEXT    PRIMARY KEY NOT NULL,           -- AgentId; also the profile folder name
    display_name     TEXT    NOT NULL,
    provider         TEXT    NOT NULL
                     CHECK (provider IN ('claude', 'codex', 'antigravity', 'cursor')),
    is_orchestrator  INTEGER NOT NULL DEFAULT 0 CHECK (is_orchestrator IN (0, 1)),
    -- Parallel runs allowed on this login; they all share one usage limit.
    concurrency_cap  INTEGER NOT NULL DEFAULT 1 CHECK (concurrency_cap BETWEEN 1 AND 16),
    model            TEXT,                                   -- NULL = the account default
    created_at_ms    INTEGER NOT NULL,
    updated_at_ms    INTEGER NOT NULL
) STRICT;

-- At most one orchestrator.
CREATE UNIQUE INDEX agents_one_orchestrator ON agents (is_orchestrator) WHERE is_orchestrator = 1;
