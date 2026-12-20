-- Adds title_fold for locale-independent Unicode title search.
-- title_fold stores lower(title) as computed by the Rust runtime,
-- matching TitleQuery::matches on every server locale setting.
-- Drops the prior expression GIN index so migrate.rs can backfill
-- title_fold first and build the replacement GIN index afterwards.
-- Runs under search_path = workspace, pg_catalog, pg_temp.
SELECT "__workspace__".acquire_workspace_write_lock();

ALTER TABLE "__workspace__".items
  ADD COLUMN title_fold pg_catalog.text COLLATE pg_catalog."C" NOT NULL
  DEFAULT ''::pg_catalog.text;

ALTER TABLE "__workspace__".items
  ALTER COLUMN title_fold DROP DEFAULT;

DROP INDEX "__workspace__".items_title_trgm;
