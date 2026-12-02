CREATE TABLE item_fields (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY(item, key)
) WITHOUT ROWID;
CREATE INDEX item_fields_lookup ON item_fields(key, value, item);

ALTER TABLE item_links ADD COLUMN kind TEXT;
ALTER TABLE item_links ADD COLUMN target TEXT;
UPDATE item_links
SET kind=json_extract(data, '$.kind'), target=json_extract(data, '$.target');
CREATE INDEX item_links_target ON item_links(kind, target, item_id);

CREATE INDEX items_owner_board_number ON items(owner, board_id, number);
CREATE INDEX statuses_category ON statuses(category, id);
