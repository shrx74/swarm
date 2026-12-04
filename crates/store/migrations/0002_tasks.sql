-- 0002: tasks.
-- One row per task the user submitted. `state` is what the board shows. `reason` is set only
-- for failed and held (why it stopped). The app also caps prompt and reason length; this
-- CHECK only keeps the shape, so a hand edit cannot store a reason on a running task or a
-- failure with no reason.

CREATE TABLE tasks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, -- TaskId
    prompt        TEXT    NOT NULL CHECK (length(trim(prompt)) > 0),
    state         TEXT    NOT NULL
                  CHECK (state IN ('queued', 'running', 'reviewing', 'merged', 'failed', 'held')),
    reason        TEXT,                                      -- NULL except for failed and held
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    CHECK (
        (state IN ('queued', 'running', 'reviewing', 'merged') AND reason IS NULL)
        OR (state IN ('failed', 'held') AND reason IS NOT NULL AND length(trim(reason)) > 0)
    )
) STRICT;

-- Board and inbox: oldest first within one state.
CREATE INDEX tasks_state_id ON tasks (state, id);
