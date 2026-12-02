-- A task's direct children use the same non-done rule as project task counts.
ALTER TABLE items ADD COLUMN open_child_count INTEGER CHECK(open_child_count >= 0);

UPDATE items AS parent
SET open_child_count = (
    SELECT count(*)
    FROM items AS child
    JOIN statuses AS status ON status.id = child.status_id
    WHERE child.parent_id = parent.id AND child.kind = 'task'
      AND status.category <> 'done'
)
WHERE parent.kind = 'task';

UPDATE items
SET card = json_set(card, '$.open_child_count', open_child_count),
    data = json_set(data, '$.open_child_count', open_child_count)
WHERE kind = 'task';
