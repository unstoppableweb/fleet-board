SELECT "__workspace__".acquire_workspace_write_lock();

CREATE INDEX events_actor ON "__workspace__".events (actor NULLS FIRST, seq);
