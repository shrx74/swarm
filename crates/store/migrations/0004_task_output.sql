-- 0004: failure output kept on a task, and cancel requests.
-- `last_output` is a capped tail of what the agent printed when a run timed out, was cancelled
-- or failed, so the board can show why without scrolling the event log. `cancel_requested_at_ms`
-- lets another process (e.g. `swarm-cli task cancel`) ask the process that owns a running task
-- to kill its agent; the owner polls it. NULL means no request. No tokens.

ALTER TABLE tasks ADD COLUMN last_output TEXT;
ALTER TABLE tasks ADD COLUMN cancel_requested_at_ms INTEGER;
