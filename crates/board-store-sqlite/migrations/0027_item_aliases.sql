CREATE TABLE item_aliases (
    board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    number INTEGER NOT NULL CHECK (number > 0),
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY (board_id, number)
) WITHOUT ROWID;

CREATE INDEX item_aliases_item ON item_aliases(item_id);

CREATE TABLE item_key_aliases (
    board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    key TEXT COLLATE BINARY NOT NULL,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY (board_id, key)
) WITHOUT ROWID;

CREATE INDEX item_key_aliases_item ON item_key_aliases(item_id);
