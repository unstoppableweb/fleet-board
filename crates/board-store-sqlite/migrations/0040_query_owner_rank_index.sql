-- A unified page with a filter on one owner (or on no owner) seeks on the
-- owner in each status and priority segment, and reads only that owner's
-- rows in rank order (fleet-board#130). A grouped page by owner reads one
-- such page for each group. Before this index, each segment read every
-- owner's rows and rejected the others.
--
-- The new index starts with the columns of `0037`'s
-- `items_status_priority_owner`, so the counts of a grouping or a facet still
-- read only an index. It replaces that index: a write updates one index for
-- both, not two.
DROP INDEX IF EXISTS items_status_priority_owner;
CREATE INDEX IF NOT EXISTS items_status_priority_owner_rank ON items(status_id, priority, owner, rank, id);
