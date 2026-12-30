SELECT "__workspace__".acquire_workspace_write_lock();
ALTER TABLE "__workspace__".items ADD COLUMN owner_assigned_at pg_catalog.int8;
UPDATE "__workspace__".meta SET value = '53' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
