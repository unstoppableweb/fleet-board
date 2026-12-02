-- Inbox is additive: preserve the timeline and all existing board data.
ALTER TABLE agents ADD COLUMN unread_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN inbox_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN inbox_tag INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN overflow_item_count INTEGER NOT NULL DEFAULT 0;
-- Inbox pages are keyed by (created_at, id) within one recipient, never by the
-- global seq, so a page token reveals nothing about other agents' messages.
CREATE TABLE messages (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
 recipient TEXT NOT NULL REFERENCES agents(id), sender TEXT, thread TEXT,
 subject TEXT, body TEXT NOT NULL, comment TEXT, event_seq INTEGER, instruction_version INTEGER,
 kind TEXT NOT NULL, topic TEXT, board TEXT, item TEXT,
 created_at INTEGER NOT NULL, read_at INTEGER, data TEXT NOT NULL);
CREATE INDEX messages_recipient_time ON messages(recipient,created_at DESC,id DESC);
CREATE INDEX messages_unread ON messages(recipient,created_at DESC,id DESC) WHERE read_at IS NULL;
CREATE INDEX messages_read_retention ON messages(read_at) WHERE read_at IS NOT NULL;
CREATE INDEX messages_topic ON messages(recipient,topic,created_at DESC,id DESC);
CREATE INDEX messages_board ON messages(recipient,board,created_at DESC,id DESC);
CREATE INDEX messages_revision ON messages(board,instruction_version) WHERE instruction_version IS NOT NULL;
CREATE INDEX messages_sender ON messages(recipient,sender,created_at DESC,id DESC);
CREATE UNIQUE INDEX messages_digest ON messages(recipient) WHERE topic='overflow' AND read_at IS NULL;
CREATE TABLE inbox_events (
 recipient TEXT NOT NULL REFERENCES agents(id), seq INTEGER NOT NULL,
 tag INTEGER NOT NULL, at INTEGER NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL,
 PRIMARY KEY(recipient,seq));
CREATE INDEX inbox_events_retention ON inbox_events(at);
CREATE TABLE instruction_revisions (
 board TEXT NOT NULL, version INTEGER NOT NULL, text TEXT NOT NULL,
 created_at INTEGER NOT NULL, created_by TEXT NOT NULL REFERENCES agents(id),
 PRIMARY KEY(board,version));
INSERT INTO instruction_revisions(board,version,text,created_at,created_by)
 SELECT boards.id,boards.instructions_version,boards.instructions,
 COALESCE(revision.at,boards.updated_at),COALESCE(revision.actor,boards.created_by)
 FROM boards LEFT JOIN events AS revision ON revision.seq=(
   SELECT seq FROM events WHERE events.board_id=boards.id AND actor IS NOT NULL
     AND json_extract(events.data,'$.instructions_version')=boards.instructions_version
     AND (kind='board_created' OR (kind='board_updated' AND EXISTS(
       SELECT 1 FROM json_each(events.data,'$.fields') WHERE value='instructions')))
   ORDER BY seq DESC LIMIT 1);
-- Exact cumulative overflow counts live separately from the bounded digest body.
CREATE TABLE inbox_overflow_topics (
 recipient TEXT NOT NULL REFERENCES agents(id), topic TEXT NOT NULL, count INTEGER NOT NULL,
 PRIMARY KEY(recipient,topic));
CREATE TABLE inbox_overflow_items (
 recipient TEXT NOT NULL REFERENCES agents(id), item TEXT NOT NULL, board_slug TEXT NOT NULL, number INTEGER NOT NULL, count INTEGER NOT NULL,
 PRIMARY KEY(recipient,item));
CREATE INDEX inbox_overflow_top ON inbox_overflow_items(recipient,count DESC,item);

ALTER TABLE idempotency ADD COLUMN inbox_cursor TEXT;
