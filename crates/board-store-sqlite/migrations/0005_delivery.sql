-- Channels are deactivated rather than deleted while their outbox history exists.
CREATE TABLE delivery_channels (
 id TEXT PRIMARY KEY, agent TEXT NOT NULL REFERENCES agents(id), active INTEGER NOT NULL DEFAULT 1,
 state TEXT NOT NULL DEFAULT 'ok', consecutive_dead INTEGER NOT NULL DEFAULT 0,
 data TEXT NOT NULL);
CREATE INDEX delivery_channels_agent ON delivery_channels(agent,active,id);
CREATE INDEX delivery_channels_ready ON delivery_channels(active,state,id);
CREATE TABLE deliveries (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, channel_id TEXT NOT NULL REFERENCES delivery_channels(id),
 message_id TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'pending', created_at INTEGER NOT NULL,
 next_at INTEGER NOT NULL, batch_key TEXT, batch_data TEXT, attempt INTEGER NOT NULL DEFAULT 0,
 started_at INTEGER, finished_at INTEGER, UNIQUE(channel_id,message_id));
CREATE INDEX deliveries_channel_order ON deliveries(channel_id,state,seq);
CREATE INDEX deliveries_due ON deliveries(state,next_at,seq);
CREATE INDEX deliveries_live_head ON deliveries(channel_id,seq) WHERE state IN ('pending','retrying','in_flight');
CREATE INDEX deliveries_batch ON deliveries(batch_key,state);
CREATE INDEX deliveries_message ON deliveries(message_id,state);
CREATE INDEX deliveries_lease ON deliveries(started_at) WHERE state='in_flight';
CREATE INDEX deliveries_retention ON deliveries(state,finished_at);
-- The receipt sequence is independent of retention of private inbox events.
ALTER TABLE messages ADD COLUMN inbox_seq INTEGER NOT NULL DEFAULT 0;
-- Existing hooks have no cursors yet. Give legacy messages a recipient-local
-- receipt order, including unread rows whose private events already expired.
-- Every subsequent message uses its new private event seq, beyond these ranks.
WITH receipts AS (SELECT id,ROW_NUMBER() OVER(PARTITION BY recipient ORDER BY seq) AS position FROM messages)
UPDATE messages SET inbox_seq=(SELECT position FROM receipts WHERE receipts.id=messages.id);
CREATE INDEX messages_hook ON messages(recipient,inbox_seq) WHERE read_at IS NULL;
CREATE TABLE hook_cursors (agent TEXT NOT NULL REFERENCES agents(id), session TEXT NOT NULL,
 seq INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(agent,session));
