-- PostgreSQL migration 0006: SQLite 45 event client_session column.

SELECT "__workspace__".acquire_workspace_write_lock();

ALTER TABLE "__workspace__".events
    ADD COLUMN client_session pg_catalog.text COLLATE pg_catalog."C";

UPDATE "__workspace__".meta
    SET value = '45'
    WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
