-- Reserve icon and color in boards.data. Keep old board JSON unchanged.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM "__workspace__".boards
        WHERE pg_catalog.jsonb_typeof(data::pg_catalog.jsonb) IS DISTINCT FROM 'object'
           OR data::pg_catalog.jsonb OPERATOR(pg_catalog.?|) ARRAY['icon', 'color']
    ) THEN
        RAISE EXCEPTION 'expected board JSON without icon or color';
    END IF;
END $$;
UPDATE "__workspace__".meta SET value = '50' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
