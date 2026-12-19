CREATE TABLE IF NOT EXISTS event_scope_boards (
    seq      INTEGER NOT NULL REFERENCES events(seq) ON DELETE CASCADE,
    board_id TEXT    NOT NULL,
    PRIMARY KEY (seq, board_id)
);

CREATE INDEX IF NOT EXISTS event_scope_boards_board_seq
    ON event_scope_boards(board_id, seq DESC);
