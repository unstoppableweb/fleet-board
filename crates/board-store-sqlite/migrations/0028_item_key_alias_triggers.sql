-- Keep moved task keys reserved on their former boards, even for a write path
-- that bypasses the store. This mirrors the board slug triggers in 0026.
CREATE TRIGGER items_key_alias_reserved_insert
BEFORE INSERT ON items
WHEN NEW.key IS NOT NULL
 AND EXISTS (
    SELECT 1
    FROM item_key_aliases AS alias
    WHERE alias.board_id = NEW.board_id
      AND alias.key = NEW.key COLLATE BINARY
      AND alias.item_id <> NEW.id
 )
BEGIN
    SELECT RAISE(ABORT, 'key_exists');
END;

CREATE TRIGGER items_key_alias_reserved_update
BEFORE UPDATE OF board_id, key ON items
WHEN NEW.key IS NOT NULL
 AND EXISTS (
    SELECT 1
    FROM item_key_aliases AS alias
    WHERE alias.board_id = NEW.board_id
      AND alias.key = NEW.key COLLATE BINARY
      AND alias.item_id <> NEW.id
 )
BEGIN
    SELECT RAISE(ABORT, 'key_exists');
END;
