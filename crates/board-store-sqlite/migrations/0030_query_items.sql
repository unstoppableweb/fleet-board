-- `query_items` (fleet-board#39, LVP-01): indexes for the common keyed orders
-- and one common predicate. Each order index ends with `id`, the tie-break,
-- so a keyset page is one index range: forward for ascending, backward for
-- descending. The board-scoped pair serves a query on one board. The others
-- serve every board. `docs/perf/query-items-plan.md` records the plans.
CREATE INDEX items_kind_updated ON items(kind, updated_at, id);
CREATE INDEX items_board_kind_updated ON items(board_id, kind, updated_at, id);
CREATE INDEX items_kind_created ON items(kind, created_at, id);
CREATE INDEX items_board_kind_created ON items(board_id, kind, created_at, id);
CREATE INDEX items_kind_priority ON items(kind, priority, id);
-- `creator:` (the other people predicates already have an index).
CREATE INDEX items_created_by ON items(created_by);
