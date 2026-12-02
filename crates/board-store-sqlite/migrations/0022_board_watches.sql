CREATE TABLE board_watches (
    board_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    level TEXT NOT NULL CHECK(level IN ('new','all','none')),
    PRIMARY KEY(board_id,agent_id),
    FOREIGN KEY(board_id,agent_id)
        REFERENCES board_members(board_id,agent_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX board_watches_board_level_agent
    ON board_watches(board_id,level,agent_id);
CREATE INDEX board_watches_agent_board
    ON board_watches(agent_id,board_id);
