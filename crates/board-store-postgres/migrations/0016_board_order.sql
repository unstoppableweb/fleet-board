SELECT "__workspace__".acquire_workspace_write_lock();
CREATE TABLE "__workspace__".agent_board_order (
    agent_id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY REFERENCES "__workspace__".agents(id) ON DELETE CASCADE,
    revision pg_catalog.int8 NOT NULL,
    ids pg_catalog.text COLLATE pg_catalog."C" NOT NULL
);
UPDATE "__workspace__".meta SET value = '53' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
