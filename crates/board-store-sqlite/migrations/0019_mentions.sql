CREATE TABLE mentions (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    source_kind TEXT NOT NULL CHECK(source_kind IN ('title','description','comment')),
    source_id TEXT NOT NULL,
    start INTEGER NOT NULL CHECK(start >= 0),
    len INTEGER NOT NULL CHECK(len > 0),
    agent TEXT NOT NULL REFERENCES agents(id),
    created_at INTEGER NOT NULL,
    PRIMARY KEY(item,source_kind,source_id,start)
) WITHOUT ROWID;
CREATE INDEX mentions_agent_created ON mentions(agent,created_at DESC,item,start);
CREATE INDEX mentions_item ON mentions(item);

CREATE TABLE mention_events (
    seq INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE,
    item TEXT NOT NULL,
    actor TEXT,
    at INTEGER NOT NULL,
    notice_agents TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX mention_events_item_at ON mention_events(item,at,seq);
CREATE INDEX mention_events_actor_at ON mention_events(actor,at,seq);
