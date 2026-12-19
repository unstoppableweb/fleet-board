-- Matches SQLite schema version 49: table event_scope_boards and index
-- event_scope_boards_board_seq. One row for each board in the scope of
-- an event. The migrator fills the rows of stored events after this
-- step.
SELECT "__workspace__".acquire_workspace_write_lock();

CREATE TABLE "__workspace__".event_scope_boards (
    seq pg_catalog.int8 NOT NULL
        REFERENCES "__workspace__".events (seq) ON DELETE CASCADE,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (seq, board_id)
);

CREATE INDEX event_scope_boards_board_seq
    ON "__workspace__".event_scope_boards (board_id, seq DESC);

UPDATE "__workspace__".meta
    SET value = '49'
    WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
