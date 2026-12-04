-- Delivery lanes and digests. Each outbox row is in one lane,
-- chosen when it is enqueued: `immediate` or `digest`. Each lane of a
-- channel has its own live head and its own batches, so an immediate row is
-- never behind a digest row. Existing rows are immediate: delivery stays as
-- it was until an agent turns digests on.
--
-- The live head index gains the lane. It replaces `0005`'s
-- `deliveries_live_head`: a write updates one index, not two.
ALTER TABLE deliveries ADD COLUMN lane TEXT NOT NULL DEFAULT 'immediate' CHECK(lane IN ('immediate','digest'));
DROP INDEX IF EXISTS deliveries_live_head;
CREATE INDEX IF NOT EXISTS deliveries_live_head_lane ON deliveries(channel_id,lane,seq) WHERE state IN ('pending','retrying','in_flight');
