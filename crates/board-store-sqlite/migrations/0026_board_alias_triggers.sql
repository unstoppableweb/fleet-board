-- A board's current slug is never another board's alias (fleet-board#76).
-- `save_board` checks this first for a friendly error; these triggers abort
-- any write that would break it on another path. The store maps the
-- 'slug_reserved' message to conflict/slug_reserved, naming the board that
-- holds the slug. A board's own aliases never block it, so reclaiming a
-- former slug keeps working.
CREATE TRIGGER boards_slug_not_alias_insert
BEFORE INSERT ON boards
WHEN EXISTS (SELECT 1 FROM board_aliases
             WHERE slug = NEW.slug COLLATE NOCASE AND board_id <> NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'slug_reserved');
END;
CREATE TRIGGER boards_slug_not_alias_update
BEFORE UPDATE OF slug ON boards
WHEN EXISTS (SELECT 1 FROM board_aliases
             WHERE slug = NEW.slug COLLATE NOCASE AND board_id <> NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'slug_reserved');
END;
CREATE TRIGGER board_aliases_not_current_slug_insert
BEFORE INSERT ON board_aliases
WHEN EXISTS (SELECT 1 FROM boards
             WHERE slug = NEW.slug COLLATE NOCASE AND id <> NEW.board_id)
BEGIN
    SELECT RAISE(ABORT, 'slug_reserved');
END;
CREATE TRIGGER board_aliases_not_current_slug_update
BEFORE UPDATE OF slug, board_id ON board_aliases
WHEN EXISTS (SELECT 1 FROM boards
             WHERE slug = NEW.slug COLLATE NOCASE AND id <> NEW.board_id)
BEGIN
    SELECT RAISE(ABORT, 'slug_reserved');
END;
