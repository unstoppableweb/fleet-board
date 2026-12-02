-- LVP-20 (fleet-board#59), migration 0039: an item's optional due date, a
-- calendar date `YYYY-MM-DD` with no time and no time zone. NULL means "no
-- due date"; existing items start that way. The column mirrors the card's
-- `due` for the later `query_items` filter and order (fleet-board#122). The
-- text sorts in calendar order. The CHECK accepts what `DueDate::parse`
-- accepts: ten characters, a real calendar date (SQLite's `date()` returns
-- the same text only for one: it moves 2026-02-30 to 2026-03-02 and gives
-- NULL for 2026-00-00), from 1970-01-01 (the year 9999 is the form's limit).
-- The test is `IS`, not `=`: a CHECK whose expression is NULL passes, and
-- `date()` gives NULL for a value that is not a date.
-- Each index has the order's key, then `id`, the tie-break, as `0031` and
-- `0036` do.
ALTER TABLE items ADD COLUMN due TEXT CHECK (
  due IS NULL OR (length(due) = 10 AND date(due) IS due AND due >= '1970-01-01')
);
CREATE INDEX items_kind_due ON items(kind, due, id);
CREATE INDEX items_board_kind_due ON items(board_id, kind, due, id);
-- Backfill from the card JSON: after a downgrade (the column dropped) and a
-- new upgrade, untouched items still carry their `due` there, and reads use
-- the card. The column must agree, or the filter and order miss them. A value
-- the CHECK would refuse stays out (the column is NULL), so a bad card value
-- never stops the upgrade.
UPDATE items SET due = json_extract(card, '$.due')
WHERE json_type(card, '$.due') = 'text'
  AND length(json_extract(card, '$.due')) = 10
  AND date(json_extract(card, '$.due')) IS json_extract(card, '$.due')
  AND json_extract(card, '$.due') >= '1970-01-01';
