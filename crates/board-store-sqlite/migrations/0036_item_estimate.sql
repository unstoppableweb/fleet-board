-- LVP-26 (fleet-board#67), migration 0036: an item's optional estimate in points. NULL means
-- "not estimated"; existing items start that way. The column mirrors the
-- card's `estimate` for the `query_items` filter and order. A board's scale
-- lives in the board's JSON data, where a missing one reads as `off`, so the
-- boards table does not change. The CHECK is the stored range (0 to 64,
-- `Estimate::MAX`); a write also needs the board's scale to accept the value.
-- Each index has the order's key, then `id`, the tie-break, as `0031`'s do.
ALTER TABLE items ADD COLUMN estimate INTEGER CHECK (estimate IS NULL OR estimate BETWEEN 0 AND 64);
CREATE INDEX items_kind_estimate ON items(kind, estimate, id);
CREATE INDEX items_board_kind_estimate ON items(board_id, kind, estimate, id);
-- Backfill from the card JSON: after a downgrade (the column dropped) and a
-- new upgrade, untouched items still carry their `estimate` there, and reads
-- use the card. The column must agree, or the filter and order miss them.
UPDATE items SET estimate = json_extract(card, '$.estimate')
WHERE json_type(card, '$.estimate') = 'integer'
  AND json_extract(card, '$.estimate') BETWEEN 0 AND 64;
