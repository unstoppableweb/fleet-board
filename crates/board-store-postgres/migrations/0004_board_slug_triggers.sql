-- PostgreSQL migration 0004: board and alias slug guards from SQLite 43.
-- The workspace owns one lock row per folded slug. Updating the row makes a
-- concurrent writer with an older transaction snapshot fail with 40001.
-- At READ COMMITTED, the check after the lock sees the committed write and
-- reports FB001 (slug_reserved) if another board owns the slug.

CREATE TABLE board_slug_locks (
    slug text COLLATE "C" PRIMARY KEY
);

CREATE FUNCTION guard_board_slug() RETURNS trigger
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path FROM CURRENT
AS $$
DECLARE
    folded_slug text := lower(NEW.slug COLLATE "C");
    reserved boolean;
BEGIN
    INSERT INTO board_slug_locks (slug) VALUES (folded_slug)
    ON CONFLICT (slug) DO UPDATE SET slug = EXCLUDED.slug;

    IF TG_TABLE_NAME = 'boards' THEN
        SELECT EXISTS (
            SELECT 1 FROM board_aliases
            WHERE lower(slug COLLATE "C") = folded_slug AND board_id <> NEW.id
        ) INTO reserved;
    ELSE
        SELECT EXISTS (
            SELECT 1 FROM boards
            WHERE lower(slug COLLATE "C") = folded_slug AND id <> NEW.board_id
        ) INTO reserved;
    END IF;

    IF reserved THEN
        RAISE EXCEPTION USING ERRCODE = 'FB001', MESSAGE = 'slug_reserved';
    END IF;
    RETURN NEW;
END;
$$;

REVOKE EXECUTE ON FUNCTION guard_board_slug() FROM PUBLIC;

CREATE TRIGGER boards_slug_not_alias_insert
BEFORE INSERT ON boards
FOR EACH ROW EXECUTE FUNCTION guard_board_slug();

CREATE TRIGGER boards_slug_not_alias_update
BEFORE UPDATE OF slug ON boards
FOR EACH ROW EXECUTE FUNCTION guard_board_slug();

CREATE TRIGGER board_aliases_not_current_slug_insert
BEFORE INSERT ON board_aliases
FOR EACH ROW EXECUTE FUNCTION guard_board_slug();

CREATE TRIGGER board_aliases_not_current_slug_update
BEFORE UPDATE OF slug, board_id ON board_aliases
FOR EACH ROW EXECUTE FUNCTION guard_board_slug();

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM boards
        JOIN board_aliases ON lower(board_aliases.slug COLLATE "C") = lower(boards.slug COLLATE "C")
        WHERE board_aliases.board_id <> boards.id
    ) THEN
        RAISE EXCEPTION USING ERRCODE = 'FB001', MESSAGE = 'slug_reserved';
    END IF;
END;
$$;
