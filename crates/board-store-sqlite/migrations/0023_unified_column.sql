-- The unified column (`unified_column`): each (status, priority) segment of a
-- category is one range of this index, read in rank order, so a page reads
-- only its own rows plus one probe per empty segment.
CREATE INDEX items_status_priority ON items(status_id,priority,rank,id);
