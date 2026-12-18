CREATE TABLE IF NOT EXISTS favorites (
    agent TEXT NOT NULL REFERENCES agents(id),
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY (agent, item)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS favorites_item ON favorites(item, agent);
