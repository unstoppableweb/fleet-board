-- Item watchers are renamed to subscribers (protocol 4). This is not a reset:
-- every row, the store_id and every cursor survive; only names change.
--
-- Stored JSON is compact serde output (or SQLite's equally compact json_set
-- output). Inside a JSON string every `"` is escaped as `\"`, so a pattern
-- such as `,"watcher_ids":` (a comma, an unescaped quote, the name, an
-- unescaped quote, a colon) only ever matches an object key spelled exactly
-- that way, and `,"topic":"watch"` only the topic key with exactly the value
-- `watch`. None of the renamed keys is ever an object's first key, so the
-- leading comma always precedes it. These quoted-key replaces cannot touch
-- user text. Fixed paths use json_set instead.

-- The subscriber set table and its by-agent index.
ALTER TABLE item_watchers RENAME TO item_subscribers;
DROP INDEX item_watchers_agent;
CREATE INDEX item_subscribers_agent ON item_subscribers(agent,item);

-- Card keys: the card and detail projections on items, the cards carried by
-- event payloads, and replayable idempotency results.
UPDATE items SET
 card=replace(replace(card,',"watcher_ids":',',"subscriber_ids":'),',"watcher_count":',',"subscriber_count":'),
 data=replace(replace(data,',"watcher_ids":',',"subscriber_ids":'),',"watcher_count":',',"subscriber_count":')
 WHERE instr(card,',"watcher_')>0 OR instr(data,',"watcher_')>0;
UPDATE events SET
 data=replace(replace(data,',"watcher_ids":',',"subscriber_ids":'),',"watcher_count":',',"subscriber_count":')
 WHERE instr(data,',"watcher_')>0;
UPDATE idempotency SET
 result=replace(replace(replace(result,',"watcher_ids":',',"subscriber_ids":'),',"watcher_count":',',"subscriber_count":'),',"topic":"watch"',',"topic":"subscribe"')
 WHERE instr(result,',"watcher_')>0 OR instr(result,',"topic":"watch"')>0;

-- The event kind (stored beside its payload, never inside it) and the
-- method names that idempotency replay dispatches on.
UPDATE events SET kind='subscribers_changed' WHERE kind='watchers_changed';
UPDATE idempotency SET method='add_subscribers' WHERE method='add_watchers';
UPDATE idempotency SET method='remove_subscribers' WHERE method='remove_watchers';

-- Generated text of earlier subscriber notifications, anchored on exactly what
-- the generator wrote: the subject's ": Added as watcher" suffix (the result
-- is cut to 200 characters, as the generator cuts subjects) and the body's
-- "You were added as a watcher of " prefix. Titles and slugs stay as written.
UPDATE messages SET
 subject=substr(substr(subject,1,length(subject)-16)||'Added as subscriber',1,200),
 data=json_set(data,'$.subject',substr(substr(subject,1,length(subject)-16)||'Added as subscriber',1,200))
 WHERE topic='watch' AND kind='notification' AND substr(subject,-18)=': Added as watcher';
UPDATE messages SET
 body='You were added as a subscriber of '||substr(body,32),
 data=json_set(data,'$.body','You were added as a subscriber of '||substr(body,32))
 WHERE topic='watch' AND kind='notification' AND substr(body,1,31)='You were added as a watcher of ';
-- The topic itself, in the indexed column and in the stored message.
UPDATE messages SET topic='subscribe',data=json_set(data,'$.topic','subscribe') WHERE topic='watch';

-- Overflow digests: the cumulative counts by topic and the rendered
-- "- watch: N" line. A digest body holds only generated text (topic names,
-- slugs, typed ids and integers), and slug lines read "- slug#N", never
-- "- watch: ".
UPDATE inbox_overflow_topics SET topic='subscribe' WHERE topic='watch';
UPDATE messages SET
 body=replace(body,char(10)||'- watch: ',char(10)||'- subscribe: '),
 data=json_set(data,'$.body',replace(body,char(10)||'- watch: ',char(10)||'- subscribe: '))
 WHERE topic='overflow' AND kind='notification' AND instr(body,char(10)||'- watch: ')>0;

-- Private inbox stream: message_received events carry the message summary
-- (topic and subject, never the body).
UPDATE inbox_events SET
 data=json_set(data,'$.data.message.subject',substr(substr(json_extract(data,'$.data.message.subject'),1,length(json_extract(data,'$.data.message.subject'))-16)||'Added as subscriber',1,200))
 WHERE kind='message_received' AND json_extract(data,'$.data.message.topic')='watch'
 AND substr(json_extract(data,'$.data.message.subject'),-18)=': Added as watcher';
UPDATE inbox_events SET data=json_set(data,'$.data.message.topic','subscribe')
 WHERE kind='message_received' AND json_extract(data,'$.data.message.topic')='watch';

-- Frozen delivery batches: the summary is built from the batch's last
-- message, so its generated text is rewritten when that message was a
-- subscriber notification or a digest (digests are ASCII, so the 2048-byte
-- excerpt bound is 2048 characters). Then every member's topic.
UPDATE deliveries SET
 batch_data=json_set(batch_data,
  '$.payload.summary.subject',substr(substr(json_extract(batch_data,'$.payload.summary.subject'),1,length(json_extract(batch_data,'$.payload.summary.subject'))-16)||'Added as subscriber',1,200))
 WHERE batch_data IS NOT NULL AND json_extract(batch_data,'$.payload.messages[#-1].topic')='watch'
 AND substr(json_extract(batch_data,'$.payload.summary.subject'),-18)=': Added as watcher';
UPDATE deliveries SET
 batch_data=json_set(batch_data,
  '$.payload.summary.body_excerpt','You were added as a subscriber of '||substr(json_extract(batch_data,'$.payload.summary.body_excerpt'),32))
 WHERE batch_data IS NOT NULL AND json_extract(batch_data,'$.payload.messages[#-1].topic')='watch'
 AND substr(json_extract(batch_data,'$.payload.summary.body_excerpt'),1,31)='You were added as a watcher of ';
UPDATE deliveries SET
 batch_data=json_set(batch_data,
  '$.payload.summary.body_excerpt',substr(replace(json_extract(batch_data,'$.payload.summary.body_excerpt'),char(10)||'- watch: ',char(10)||'- subscribe: '),1,2048))
 WHERE batch_data IS NOT NULL AND json_extract(batch_data,'$.payload.messages[#-1].topic')='overflow'
 AND instr(json_extract(batch_data,'$.payload.summary.body_excerpt'),char(10)||'- watch: ')>0;
UPDATE deliveries SET batch_data=replace(batch_data,',"topic":"watch"',',"topic":"subscribe"')
 WHERE batch_data IS NOT NULL AND instr(batch_data,',"topic":"watch"')>0;
