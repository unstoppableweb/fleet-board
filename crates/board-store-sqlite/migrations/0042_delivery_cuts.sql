-- A delivery attempt is cut when part of its payload went out and the
-- attempt then stopped (a delete committed while a process payload went to
-- stdin). The receiver can act on the part it got, so no automatic delivery
-- on that channel sends the message again while it stays unread: a channel
-- recovery and a repoint skip it. The read of the message deletes its rows;
-- a message delete and a channel delete cascade. The table holds ids and a
-- time only, never message text, so a comment or item redaction never
-- touches it. It is a separate table, so the prune of dead `deliveries`
-- rows keeps it.
CREATE TABLE IF NOT EXISTS delivery_cuts (
 channel_id TEXT NOT NULL REFERENCES delivery_channels(id) ON DELETE CASCADE,
 message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
 cut_at INTEGER NOT NULL,
 PRIMARY KEY (channel_id, message_id)
) WITHOUT ROWID;
-- The read path and the `messages` cascade find a message's rows by id.
CREATE INDEX IF NOT EXISTS delivery_cuts_message ON delivery_cuts(message_id);
-- A repoint cancels an in-flight batch but keeps its `started_at`: the
-- attempt's finish (or, when the worker never finishes it, the maintenance
-- pass after its timeout) re-arms those messages unless the attempt was cut.
-- This index finds those rows of one channel without a scan of every cancelled row.
CREATE INDEX IF NOT EXISTS deliveries_detached ON deliveries(channel_id, started_at) WHERE state='cancelled' AND started_at IS NOT NULL;
