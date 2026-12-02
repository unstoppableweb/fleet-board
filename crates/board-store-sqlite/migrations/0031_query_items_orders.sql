-- `query_items` (fleet-board#39, LVP-01): order indexes for `title`,
-- `status_changed` and `completed`, the keyed orders that `0030` did not
-- index. Each index has the order's key, then `id`, the tie-break, so a page
-- is one index range (forward for ascending, backward for descending) and
-- stops at `limit + 1` matches, with no sort. `completed` reads two ranges of
-- its index: the complete cards by `completed_at`, then the cards that are
-- not complete (`completed_at IS NULL`) by `id`. The board-scoped indexes
-- serve a query on one board, so its page does not read the other boards'
-- rows. The others serve every board.
-- `docs/perf/query-items-plan.md` records the plans.
CREATE INDEX items_kind_title ON items(kind, title COLLATE NOCASE, id);
CREATE INDEX items_board_kind_title ON items(board_id, kind, title COLLATE NOCASE, id);
CREATE INDEX items_kind_status_changed ON items(kind, status_changed_at, id);
CREATE INDEX items_board_kind_status_changed ON items(board_id, kind, status_changed_at, id);
CREATE INDEX items_kind_completed ON items(kind, completed_at, id);
CREATE INDEX items_board_kind_completed ON items(board_id, kind, completed_at, id);
