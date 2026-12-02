-- Grouped `query_items` and `facet_counts` (fleet-board#39, LVP-01) count by
-- owner over a list of statuses, often with a priority condition. This index
-- covers that count, so it reads no table row.
CREATE INDEX items_status_priority_owner ON items(status_id, priority, owner);
-- `priority` on one board (Opus N4 of the #129 re-check): without this index,
-- the page walks the all-boards `items_kind_priority` and skips the other
-- boards' rows. `0031` has the same board-scoped pair for its orders.
CREATE INDEX items_board_kind_priority ON items(board_id, kind, priority, id);
