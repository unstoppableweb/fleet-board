-- Materialize the unique recipients so reply cost depends on participants,
-- not on the number of comments and mention occurrences in the thread.
CREATE TABLE comment_thread_participants (
    root_id TEXT NOT NULL REFERENCES comments(id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    PRIMARY KEY (root_id, agent_id)
) WITHOUT ROWID;
-- Bound the agent foreign-key delete check too.
CREATE INDEX comment_thread_participants_agent ON comment_thread_participants(agent_id);

INSERT OR IGNORE INTO comment_thread_participants(root_id, agent_id)
SELECT coalesce(reply_to, id), author FROM comments;
INSERT OR IGNORE INTO comment_thread_participants(root_id, agent_id)
SELECT coalesce(c.reply_to, c.id), m.agent
FROM comments AS c
JOIN mentions AS m ON m.item=c.item_id AND m.source_id=c.id
WHERE m.source_kind='comment';
