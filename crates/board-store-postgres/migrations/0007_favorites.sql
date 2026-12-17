SELECT "__workspace__".acquire_workspace_write_lock();

CREATE TABLE "__workspace__".favorites (
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    PRIMARY KEY (agent, item)
);
CREATE INDEX favorites_item ON "__workspace__".favorites (item, agent);

UPDATE "__workspace__".meta
    SET value = '47'
    WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
