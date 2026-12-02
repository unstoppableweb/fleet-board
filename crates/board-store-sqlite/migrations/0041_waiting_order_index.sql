-- The waiting order of one agent (the "Waiting on you" list) reads that
-- agent's waits in the order's key, `(waiting_since, id)`, and seeks to the
-- page's token. Before this index, each page read all of the agent's waits
-- through `items_waiting_on` and sorted them, so a page for an agent with
-- many waits cost more than the other keyed orders. Several agents or an OR
-- group still read `items_waiting_on` and sort.
--
-- Partial, as `items_waiting_on` is: an item without a wait has no entry.
CREATE INDEX IF NOT EXISTS items_waiting_since ON items(waiting_on, waiting_since, id) WHERE waiting_on IS NOT NULL;
