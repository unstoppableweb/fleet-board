ALTER TABLE items ADD COLUMN open_deps INTEGER NOT NULL DEFAULT 0;
ALTER TABLE items ADD COLUMN dep_count INTEGER NOT NULL DEFAULT 0;

CREATE TABLE task_deps (
    task TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    depends_on TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY(task, depends_on)
) WITHOUT ROWID;
CREATE INDEX task_deps_reverse ON task_deps(depends_on, task);

DROP INDEX items_claim_next;
CREATE INDEX items_claim_next
    ON items(board_id,status_id,priority DESC,rank,id)
    WHERE kind='task' AND owner IS NULL AND open_deps=0;
