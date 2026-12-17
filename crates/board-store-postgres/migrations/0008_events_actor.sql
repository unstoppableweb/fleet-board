SELECT "__workspace__".acquire_workspace_write_lock();

CREATE INDEX events_actor ON "__workspace__".events (actor NULLS FIRST, seq);

UPDATE "__workspace__".meta
    SET value = '48'
    WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
