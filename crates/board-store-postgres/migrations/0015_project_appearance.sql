SELECT "__workspace__".acquire_workspace_write_lock();
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM "__workspace__".items
        WHERE pg_catalog.jsonb_typeof(card::pg_catalog.jsonb) IS DISTINCT FROM 'object'
           OR pg_catalog.jsonb_typeof(data::pg_catalog.jsonb) IS DISTINCT FROM 'object'
           OR card::pg_catalog.jsonb OPERATOR(pg_catalog.?|) ARRAY['icon', 'color']
           OR data::pg_catalog.jsonb OPERATOR(pg_catalog.?|) ARRAY['icon', 'color']
    ) THEN
        RAISE EXCEPTION 'expected item JSON without icon or color';
    END IF;
END $$;
UPDATE "__workspace__".meta SET value = '52' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
