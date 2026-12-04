-- 0003: where a running task's work lives, and the event log.
-- The worktree path is recorded only after dispatch. Events are append-only: one row per
-- thing Swarm or the agent did (dispatch, lock, tool, result). Messages are capped by the
-- app. No tokens.

CREATE TABLE task_runs (
    task_id    INTEGER PRIMARY KEY NOT NULL REFERENCES tasks (id),
    agent_id   TEXT    NOT NULL,
    worktree   TEXT    NOT NULL,
    branch     TEXT    NOT NULL,
    session_id TEXT
) STRICT;

CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    at_ms      INTEGER NOT NULL,
    kind       TEXT    NOT NULL,
    task_id    INTEGER REFERENCES tasks (id),
    agent_id   TEXT,
    message    TEXT    NOT NULL
) STRICT;

CREATE INDEX events_by_task ON events (task_id, id);
