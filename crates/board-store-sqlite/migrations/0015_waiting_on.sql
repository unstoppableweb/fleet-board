ALTER TABLE items ADD COLUMN waiting_on TEXT;
ALTER TABLE items ADD COLUMN waiting_by TEXT;
ALTER TABLE items ADD COLUMN waiting_question TEXT;
ALTER TABLE items ADD COLUMN waiting_since INTEGER;

CREATE INDEX items_waiting_on
    ON items(waiting_on, board_id, number)
    WHERE waiting_on IS NOT NULL;
