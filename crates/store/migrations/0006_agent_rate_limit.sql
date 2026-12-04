-- 0006: usage-limit state per agent.
-- `rate_limited_until_ms` is when the agent may be tried again (NULL = not limited). The
-- provider's reset time is used when it gives one; otherwise Swarm backs off exponentially,
-- and `rate_limit_streak` counts limits in a row so the wait grows. A successful run resets
-- both. Agent state is otherwise derived at run time; this is the part that must survive a
-- restart. No tokens.

ALTER TABLE agents ADD COLUMN rate_limited_until_ms INTEGER;
ALTER TABLE agents ADD COLUMN rate_limit_streak INTEGER NOT NULL DEFAULT 0
    CHECK (rate_limit_streak >= 0);
