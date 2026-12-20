-- Adds a GIN trigram index on lower(title) for fast substring title search.
-- pg_trgm must be installed before this migration; see docs/postgres.md.
-- Runs under search_path = workspace, pg_catalog, pg_temp.
SELECT "__workspace__".acquire_workspace_write_lock();

DO $$
DECLARE
    trgm_ns pg_catalog.text;
BEGIN
    SELECT n.nspname::pg_catalog.text
      INTO trgm_ns
      FROM pg_catalog.pg_extension e
      JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) e.extnamespace
     WHERE e.extname OPERATOR(pg_catalog.=) 'pg_trgm'::pg_catalog.name;
    IF trgm_ns IS NULL THEN
        RAISE EXCEPTION
            'pg_trgm is not installed; run CREATE EXTENSION pg_trgm first';
    END IF;
    EXECUTE pg_catalog.format(
        'CREATE INDEX items_title_trgm ON "__workspace__".items'
        ' USING gin'
        ' (pg_catalog.lower(title COLLATE pg_catalog."default") %I.gin_trgm_ops)',
        trgm_ns
    );
END $$;
