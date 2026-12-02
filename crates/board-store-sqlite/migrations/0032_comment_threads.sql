-- Thread replies and resolution data. Existing comments stay at the root.
ALTER TABLE comments ADD COLUMN reply_to TEXT REFERENCES comments(id) ON DELETE CASCADE;
ALTER TABLE comments ADD COLUMN resolved_at INTEGER;
ALTER TABLE comments ADD COLUMN resolved_by TEXT REFERENCES agents(id);
ALTER TABLE comments ADD COLUMN resolved_by_comment TEXT REFERENCES comments(id);

CREATE INDEX comments_thread_replies ON comments(reply_to, created_at, id)
    WHERE reply_to IS NOT NULL;

-- Deleting a comment checks this foreign key; without an index each cascaded
-- delete would scan the whole comments table inside the writer transaction.
CREATE INDEX comments_resolved_by_comment ON comments(resolved_by_comment)
    WHERE resolved_by_comment IS NOT NULL;
