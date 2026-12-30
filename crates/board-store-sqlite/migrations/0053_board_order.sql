CREATE TABLE agent_board_order (
    agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    ids TEXT NOT NULL
);
