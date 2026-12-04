-- 0007: triage and plans.
-- `triage` is the orchestrator's (or the user's `!quick` / `!plan`) decision for a submitted task.
-- A multi task's plan becomes child tasks: `parent_id` points at the task that was planned and
-- `spec_json` holds the subtask (versioned JSON: owns, resources, dependencies, acceptance).
ALTER TABLE tasks ADD COLUMN triage TEXT CHECK (triage IS NULL OR triage IN ('simple', 'multi'));
ALTER TABLE tasks ADD COLUMN parent_id INTEGER REFERENCES tasks (id);
ALTER TABLE tasks ADD COLUMN spec_json TEXT;

CREATE INDEX tasks_parent_id ON tasks (parent_id, id);
