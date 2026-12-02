ALTER TABLE statuses ADD COLUMN role TEXT;
CREATE UNIQUE INDEX statuses_duplicate_role
    ON statuses(board_id,kind) WHERE role='duplicate';

CREATE TABLE item_relations (
    kind TEXT NOT NULL CHECK(kind IN ('duplicates','related')),
    a TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    b TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    data TEXT NOT NULL DEFAULT '{}',
    created_by TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY(kind,a,b),
    CHECK(a<>b),
    CHECK(kind<>'related' OR a<b)
) WITHOUT ROWID;
CREATE INDEX item_relations_reverse ON item_relations(b,kind,a);
CREATE UNIQUE INDEX item_relations_one_canonical
    ON item_relations(a) WHERE kind='duplicates';
