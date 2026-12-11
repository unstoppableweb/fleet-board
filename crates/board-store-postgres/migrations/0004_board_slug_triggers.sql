-- PostgreSQL migration 0004: board and alias slug guards from SQLite 43.
-- The workspace owns one lock row per folded slug. Updating the row makes a
-- concurrent writer with an older transaction snapshot fail with 40001.
-- At READ COMMITTED, the check after the lock sees the committed write and
-- reports FB001 (slug_reserved) if another board owns the slug.

CREATE TABLE "__workspace__".board_slug_locks (
    slug pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY
);

REVOKE ALL ON TABLE "__workspace__".board_slug_locks FROM PUBLIC CASCADE;

DO $$
DECLARE
    grantee pg_catalog.name;
BEGIN
    FOR grantee IN
        SELECT DISTINCT roles.rolname
        FROM pg_catalog.pg_class AS locks
        CROSS JOIN LATERAL pg_catalog.aclexplode(locks.relacl) AS acl
        JOIN pg_catalog.pg_roles AS roles ON roles.oid OPERATOR(pg_catalog.=) acl.grantee
        WHERE locks.oid OPERATOR(pg_catalog.=) '"__workspace__".board_slug_locks'::pg_catalog.regclass
          AND acl.grantee OPERATOR(pg_catalog.<>) locks.relowner
    LOOP
        EXECUTE pg_catalog.format(
            'REVOKE ALL ON TABLE "__workspace__".board_slug_locks FROM %I CASCADE', grantee
        );
    END LOOP;
END;
$$;

CREATE FUNCTION "__workspace__".guard_board_slug() RETURNS pg_catalog.trigger
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path TO ''
AS $guard$
DECLARE
    folded_slug pg_catalog.text := pg_catalog.lower(NEW.slug COLLATE pg_catalog."C");
    reserved pg_catalog.bool;
BEGIN
    INSERT INTO "__workspace__".board_slug_locks (slug) VALUES (folded_slug)
    ON CONFLICT (slug) DO UPDATE SET slug = EXCLUDED.slug;

    IF TG_TABLE_NAME OPERATOR(pg_catalog.=) 'boards'::pg_catalog.name THEN
        SELECT EXISTS (
            SELECT 1 FROM "__workspace__".board_aliases
            WHERE pg_catalog.lower(slug COLLATE pg_catalog."C") OPERATOR(pg_catalog.=) folded_slug
              AND board_id OPERATOR(pg_catalog.<>) NEW.id
        ) INTO reserved;
    ELSE
        SELECT EXISTS (
            SELECT 1 FROM "__workspace__".boards
            WHERE pg_catalog.lower(slug COLLATE pg_catalog."C") OPERATOR(pg_catalog.=) folded_slug
              AND id OPERATOR(pg_catalog.<>) NEW.board_id
        ) INTO reserved;
    END IF;

    IF reserved THEN
        RAISE EXCEPTION USING ERRCODE = 'FB001', MESSAGE = 'slug_reserved';
    END IF;
    RETURN NEW;
END;
$guard$;

REVOKE EXECUTE ON FUNCTION "__workspace__".guard_board_slug() FROM PUBLIC CASCADE;

DO $$
DECLARE
    grantee pg_catalog.name;
BEGIN
    FOR grantee IN
        SELECT DISTINCT roles.rolname
        FROM pg_catalog.pg_proc AS guard
        CROSS JOIN LATERAL pg_catalog.aclexplode(guard.proacl) AS acl
        JOIN pg_catalog.pg_roles AS roles ON roles.oid OPERATOR(pg_catalog.=) acl.grantee
        WHERE guard.oid OPERATOR(pg_catalog.=) '"__workspace__".guard_board_slug()'::pg_catalog.regprocedure
          AND acl.grantee OPERATOR(pg_catalog.<>) guard.proowner
    LOOP
        EXECUTE pg_catalog.format(
            'REVOKE EXECUTE ON FUNCTION "__workspace__".guard_board_slug() FROM %I CASCADE', grantee
        );
    END LOOP;
END;
$$;

CREATE TRIGGER boards_slug_not_alias_insert
BEFORE INSERT ON "__workspace__".boards
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_board_slug();

CREATE TRIGGER boards_slug_not_alias_update
BEFORE UPDATE OF slug ON "__workspace__".boards
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_board_slug();

CREATE TRIGGER board_aliases_not_current_slug_insert
BEFORE INSERT ON "__workspace__".board_aliases
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_board_slug();

CREATE TRIGGER board_aliases_not_current_slug_update
BEFORE UPDATE OF slug, board_id ON "__workspace__".board_aliases
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_board_slug();

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM "__workspace__".boards AS board
        JOIN "__workspace__".board_aliases AS alias
          ON pg_catalog.lower(alias.slug COLLATE pg_catalog."C")
             OPERATOR(pg_catalog.=) pg_catalog.lower(board.slug COLLATE pg_catalog."C")
        WHERE alias.board_id OPERATOR(pg_catalog.<>) board.id
    ) THEN
        RAISE EXCEPTION USING ERRCODE = 'FB001', MESSAGE = 'slug_reserved';
    END IF;
END;
$$;

INSERT INTO "__workspace__".board_slug_locks (slug)
SELECT pg_catalog.lower(slug COLLATE pg_catalog."C") FROM "__workspace__".boards
UNION
SELECT pg_catalog.lower(slug COLLATE pg_catalog."C") FROM "__workspace__".board_aliases
ON CONFLICT DO NOTHING;
