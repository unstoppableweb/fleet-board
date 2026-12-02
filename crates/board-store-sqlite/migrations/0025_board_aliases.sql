CREATE TABLE board_aliases (
    slug TEXT NOT NULL COLLATE NOCASE PRIMARY KEY,
    board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX board_aliases_board ON board_aliases(board_id);
