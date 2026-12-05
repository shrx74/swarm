CREATE TABLE best_of_candidates (
    task_id       INTEGER PRIMARY KEY REFERENCES tasks (id),
    group_id      INTEGER NOT NULL REFERENCES tasks (id),
    checks        TEXT,
    checked_head  TEXT,
    selected      INTEGER NOT NULL DEFAULT 0 CHECK (selected IN (0, 1)),
    CHECK (task_id <> group_id),
    CHECK (selected = 0 OR checks IS NOT NULL)
) STRICT;

CREATE INDEX best_of_by_group ON best_of_candidates (group_id, task_id);
CREATE UNIQUE INDEX best_of_one_winner ON best_of_candidates (group_id) WHERE selected = 1;
