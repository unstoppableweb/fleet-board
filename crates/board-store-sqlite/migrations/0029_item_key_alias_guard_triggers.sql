-- Keep item-key aliases from colliding with a different live key, even when
-- a write bypasses the store. A task may reserve its own current key.
CREATE TRIGGER item_key_aliases_live_key_insert
BEFORE INSERT ON item_key_aliases
WHEN EXISTS (
    SELECT 1
    FROM items AS live
    WHERE live.board_id = NEW.board_id
      AND live.key = NEW.key COLLATE BINARY
      AND live.id <> NEW.item_id
)
BEGIN
    SELECT RAISE(ABORT, 'key_exists');
END;

CREATE TRIGGER item_key_aliases_live_key_update
BEFORE UPDATE OF board_id, key, item_id ON item_key_aliases
WHEN EXISTS (
    SELECT 1
    FROM items AS live
    WHERE live.board_id = NEW.board_id
      AND live.key = NEW.key COLLATE BINARY
      AND live.id <> NEW.item_id
)
BEGIN
    SELECT RAISE(ABORT, 'key_exists');
END;
