-- 0038: comment edits, deletes and reactions (LVP-08). Existing comments keep
-- revision 0, no edit or delete time, and no reactions.
ALTER TABLE comments ADD COLUMN revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0);
ALTER TABLE comments ADD COLUMN edited_at INTEGER;
ALTER TABLE comments ADD COLUMN edited_by TEXT REFERENCES agents(id);
ALTER TABLE comments ADD COLUMN deleted_at INTEGER;
ALTER TABLE comments ADD COLUMN deleted_by TEXT REFERENCES agents(id);

-- Revision n holds the text that edit n replaced; an edit keeps the newest 20.
CREATE TABLE comment_revisions (
    comment_id TEXT NOT NULL REFERENCES comments(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    body TEXT NOT NULL,
    mentions TEXT NOT NULL DEFAULT '[]',
    editor TEXT NOT NULL REFERENCES agents(id),
    at INTEGER NOT NULL,
    PRIMARY KEY(comment_id, revision)
) WITHOUT ROWID;

-- One reaction per (agent, target, name). A NULL comment_id is the item's
-- description; the unique index folds it to '' because SQLite UNIQUE treats
-- NULLs as distinct.
CREATE TABLE comment_reactions (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    comment_id TEXT REFERENCES comments(id) ON DELETE CASCADE,
    agent TEXT NOT NULL REFERENCES agents(id),
    name TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE UNIQUE INDEX comment_reactions_one
    ON comment_reactions(item, COALESCE(comment_id, ''), agent, name);
CREATE INDEX comment_reactions_comment ON comment_reactions(comment_id, name, at)
    WHERE comment_id IS NOT NULL;
CREATE INDEX comment_reactions_description ON comment_reactions(item, name, at)
    WHERE comment_id IS NULL;

-- One `reaction` notice per (reactor, comment, name), also after an unreact.
CREATE TABLE comment_reaction_notices (
    comment_id TEXT NOT NULL REFERENCES comments(id) ON DELETE CASCADE,
    agent TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY(comment_id, agent, name)
) WITHOUT ROWID;

-- A delete rewrites the notices that quote the comment without a table scan.
CREATE INDEX messages_comment ON messages(comment) WHERE comment IS NOT NULL;

-- A comment delete keeps the row as a tombstone, so a resolved thread keeps
-- `resolved_by_comment` pointing at it. A hard row delete (only the item and
-- board cascades do one) must not fail on that reference: this trigger has
-- the effect of ON DELETE SET NULL, which SQLite cannot add to an existing
-- column without a table rebuild (a rebuild inside the migration's
-- foreign-key transaction would cascade-delete the comments' children).
CREATE TRIGGER comments_resolved_by_comment_set_null BEFORE DELETE ON comments
BEGIN
    UPDATE comments
    SET resolved_by_comment = NULL,
        data = json_remove(data, '$.resolved_by_comment')
    WHERE resolved_by_comment = OLD.id;
END;

-- A comment delete finds the stored copies of its notices by their source,
-- not through a live `messages` row (retention prunes a read message sooner
-- than its copies): the inbox log by the notice's item, keyed inbox reads by
-- method, and frozen delivery batches by the rows that hold one.
CREATE INDEX inbox_events_message_item
    ON inbox_events(json_extract(data, '$.data.message.ref.item'))
    WHERE kind = 'message_received';
CREATE INDEX idempotency_method ON idempotency(method);
CREATE INDEX deliveries_batch_data ON deliveries(seq) WHERE batch_data IS NOT NULL;

-- A typed marker for every event whose stored payload a comment delete or a
-- revision purge rewrote (the one allowed change to a stored event).
ALTER TABLE events ADD COLUMN redacted INTEGER NOT NULL DEFAULT 0 CHECK(redacted IN (0, 1));

-- Text that an older binary freed with secure_delete off stays in free
-- pages. The store vacuums the active database once after this migration
-- commits (outside its transaction) and removes this marker only when the
-- vacuum and the WAL truncate are done, so a crash repeats the step.
INSERT OR REPLACE INTO meta(key, value) VALUES('vacuum_pending', '0038');

-- A comment delete records each blob file that no attachment uses any more
-- (LVP-08). The daemon erases the file and then removes the record; a record
-- that an interrupted daemon left behind is completed at the next start.
CREATE TABLE blob_erasures (
    key TEXT PRIMARY KEY,
    at INTEGER NOT NULL
) WITHOUT ROWID;
-- The comment deletes that recorded each erasure (ids only, no text): a
-- delete answers a failure only while an erasure of its own stays pending,
-- so one file that keeps failing never blocks another comment's delete.
CREATE TABLE blob_erasure_sources (
    key TEXT NOT NULL REFERENCES blob_erasures(key) ON DELETE CASCADE,
    comment_id TEXT NOT NULL,
    PRIMARY KEY (key, comment_id)
) WITHOUT ROWID;
CREATE INDEX blob_erasure_sources_comment ON blob_erasure_sources(comment_id);
