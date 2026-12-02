ALTER TABLE boards
    ADD COLUMN attachment_bytes INTEGER NOT NULL DEFAULT 0 CHECK (attachment_bytes >= 0);

ALTER TABLE items
    ADD COLUMN attachment_count INTEGER NOT NULL DEFAULT 0 CHECK (attachment_count >= 0);

CREATE TABLE attachments (
    id TEXT PRIMARY KEY,
    board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    comment_id TEXT REFERENCES comments(id) ON DELETE CASCADE,
    blob_key TEXT NOT NULL,
    name TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    content_type TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    uploader TEXT NOT NULL REFERENCES agents(id),
    uploader_name TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX attachments_item ON attachments(item_id, id);
CREATE INDEX attachments_comment ON attachments(comment_id, id);
CREATE INDEX attachments_blob_key ON attachments(blob_key);
