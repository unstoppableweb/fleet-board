-- Adds title_fold for locale-independent Unicode title search.
-- title_fold stores lower(title) as computed by the Rust runtime,
-- matching TitleQuery::matches on every server locale setting.
-- The GIN trigram index moves from an expression on title to this column.
-- Runs under search_path = workspace, pg_catalog, pg_temp.
SELECT "__workspace__".acquire_workspace_write_lock();

ALTER TABLE "__workspace__".items
  ADD COLUMN title_fold pg_catalog.text COLLATE pg_catalog."C" NOT NULL
  DEFAULT ''::pg_catalog.text;

ALTER TABLE "__workspace__".items
  ALTER COLUMN title_fold DROP DEFAULT;

DROP INDEX "__workspace__".items_title_trgm;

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
        ' (title_fold %I.gin_trgm_ops)',
        trgm_ns
    );
END $$;
