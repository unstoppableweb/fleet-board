-- Multi-wait support: one active wait per (item, recipient, asker).
CREATE TABLE IF NOT EXISTS item_waits (
    wait_id TEXT PRIMARY KEY NOT NULL,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    board_id TEXT NOT NULL,
    item_number INTEGER NOT NULL,
    agent_id TEXT NOT NULL,
    asker_id TEXT,
    state TEXT NOT NULL CHECK (state IN ('active','cleared','answered','withdrawn','forced','replaced')),
    question TEXT NOT NULL,
    since INTEGER NOT NULL,
    ended_at INTEGER,
    ended_seq INTEGER,
    ended_by TEXT,
    ended_comment TEXT,
    target_expired INTEGER NOT NULL DEFAULT 0 CHECK (target_expired IN (0, 1)),
    data TEXT NOT NULL
) WITHOUT ROWID;

CREATE UNIQUE INDEX IF NOT EXISTS item_waits_active_key
    ON item_waits(item_id, agent_id, COALESCE(asker_id, ''))
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS item_waits_active_item
    ON item_waits(item_id, since, wait_id)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS item_waits_active_agent_since
    ON item_waits(agent_id, since, item_id, wait_id)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS item_waits_active_agent_rank
    ON item_waits(agent_id, board_id, item_number, wait_id, item_id)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS item_waits_item_ended
    ON item_waits(item_id, ended_seq, wait_id)
    WHERE state != 'active';

CREATE INDEX IF NOT EXISTS item_waits_board_ended
    ON item_waits(item_id, board_id, ended_seq, wait_id)
    WHERE state != 'active';

CREATE INDEX IF NOT EXISTS item_waits_item ON item_waits(item_id);
