CREATE TABLE IF NOT EXISTS wiki_pages (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE RESTRICT,
    path TEXT NOT NULL COLLATE BINARY,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    markdown TEXT NOT NULL,
    UNIQUE (board_id, path)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS wiki_revisions (
    page_id TEXT NOT NULL REFERENCES wiki_pages(id) ON DELETE RESTRICT,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    markdown TEXT NOT NULL,
    PRIMARY KEY (page_id, revision)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS wiki_vault_usage (
    board_id TEXT PRIMARY KEY NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    markdown_bytes INTEGER NOT NULL CHECK (markdown_bytes >= 0)
) WITHOUT ROWID;
