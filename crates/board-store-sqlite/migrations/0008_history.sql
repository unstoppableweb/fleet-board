-- Add historical project indexes to the event log without changing its timeline.
ALTER TABLE events ADD COLUMN project_id TEXT;
ALTER TABLE events ADD COLUMN from_project_id TEXT;
CREATE INDEX events_project ON events(project_id, seq);
CREATE INDEX events_from_project ON events(from_project_id, seq);

-- Descriptions are retained independently from the current item projection.
CREATE TABLE item_description_revisions (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    text TEXT NOT NULL,
    author TEXT REFERENCES agents(id),
    at INTEGER NOT NULL,
    PRIMARY KEY(item, revision)
) WITHOUT ROWID;
CREATE INDEX item_description_revisions_order
    ON item_description_revisions(item, revision DESC);
-- The text kept at upgrade time is revision 1. Who last wrote it, and when,
-- is not recorded before this migration, so it has no author and the item's
-- last update time (an upper bound).
INSERT INTO item_description_revisions(item, revision, text, author, at)
SELECT id, 1, description, NULL, updated_at FROM items;
