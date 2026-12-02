-- Who last saved each item title and description (mentions follow-up to
-- phase 15). `mentions_of` reads `mentioned_by` from here (comments use their
-- author), not from the event log, and a source without a row is one never
-- saved since mentions were introduced: its first save takes the parsed old
-- text as the baseline, so old mentions are not announced as new.
CREATE TABLE mention_sources (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    source_kind TEXT NOT NULL CHECK(source_kind IN ('title','description')),
    saved_by TEXT REFERENCES agents(id),
    saved_at INTEGER NOT NULL,
    PRIMARY KEY(item,source_kind)
) WITHOUT ROWID;

-- Sources saved under 0019 that hold occurrences: their saver is the actor
-- of the newest event recording a mention change for that source. This
-- scans the event log once, here, instead of on every page.
INSERT INTO mention_sources(item,source_kind,saved_by,saved_at)
SELECT m.item,m.source_kind,(
    SELECT me.actor FROM mention_events me JOIN events e ON e.seq=me.seq
    WHERE me.item=m.item AND EXISTS(
        SELECT 1 FROM json_each(e.data,'$.changes') ch
        WHERE json_extract(ch.value,'$.field')='mentions'
          AND json_extract(ch.value,'$.source.kind')=m.source_kind
    )
    ORDER BY me.seq DESC LIMIT 1
),MAX(m.created_at)
FROM mentions m WHERE m.source_kind IN ('title','description')
GROUP BY m.item,m.source_kind;
