-- PostgreSQL migration 0001: the replica input tables.
--
-- Numbering: PostgreSQL migrations have their own sequence. It is separate
-- from the SQLite sequence, starts at 0001 and gets the next number in merge
-- order.
--
-- Matches: SQLite schema version 43 (board-store-sqlite migrations 0001 to
-- 0043), for these 5 tables only: meta, agents, events, messages,
-- inbox_events. Every foreign key of these tables points into this set, and
-- no SQLite trigger is on them. `meta` records the version as
-- `sqlite_schema`. The live parity test compares these tables with SQLite.
--
-- Not here: boards, board_members and board_aliases (their slug triggers
-- read each other, so they move together), idempotency, and every other
-- table. Later migrations add them.
--
-- Type map: TEXT is text COLLATE "C" (bytewise order), INTEGER is bigint,
-- BLOB is bytea. A NOCASE unique column is a unique index on
-- lower(column COLLATE "C"), which folds ASCII letters only, like NOCASE.
-- events.seq has no sequence: the writer assigns it in commit order, so a
-- rolled-back write leaves no gap. messages.seq is an identity column,
-- because its gaps are allowed.

CREATE TABLE meta (
    key pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    value pg_catalog.text COLLATE pg_catalog."C" NOT NULL
);

CREATE TABLE agents (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    token_sha256 pg_catalog.bytea NOT NULL UNIQUE CHECK (pg_catalog.octet_length(token_sha256) OPERATOR(pg_catalog.=) 32::pg_catalog.int4),
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    display_name pg_catalog.text COLLATE pg_catalog."C",
    harness pg_catalog.text COLLATE pg_catalog."C",
    harness_ref pg_catalog.bytea,
    state pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    created_at pg_catalog.int8 NOT NULL,
    last_seen_at pg_catalog.int8,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    unread_count pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    inbox_seq pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    inbox_tag pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    overflow_item_count pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    parent pg_catalog.text COLLATE pg_catalog."C" REFERENCES agents (id),
    expires_at pg_catalog.int8
);
-- SQLite's `name` has the NOCASE collation, so its index order and its
-- name lookups fold ASCII case. These two indexes keep that behavior.
-- Queries compare and sort by lower(name COLLATE "C").
CREATE UNIQUE INDEX agents_name_nocase ON agents (pg_catalog.lower(name COLLATE pg_catalog."C") NULLS FIRST);
CREATE INDEX agents_parent_name ON agents (parent NULLS FIRST, pg_catalog.lower(name COLLATE pg_catalog."C") NULLS FIRST, id);
CREATE INDEX agents_expiry_due ON agents (expires_at NULLS FIRST, id)
    WHERE state OPERATOR(pg_catalog.=) 'active'::pg_catalog.text AND expires_at IS NOT NULL;
CREATE INDEX agents_last_seen ON agents (last_seen_at NULLS FIRST);

CREATE TABLE events (
    seq pg_catalog.int8 PRIMARY KEY,
    tag pg_catalog.int8 NOT NULL,
    at pg_catalog.int8 NOT NULL,
    board_id pg_catalog.text COLLATE pg_catalog."C",
    item_id pg_catalog.text COLLATE pg_catalog."C",
    actor pg_catalog.text COLLATE pg_catalog."C" REFERENCES agents (id),
    actor_name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    project_id pg_catalog.text COLLATE pg_catalog."C",
    from_project_id pg_catalog.text COLLATE pg_catalog."C",
    actor_parent pg_catalog.text COLLATE pg_catalog."C" REFERENCES agents (id),
    via pg_catalog.text COLLATE pg_catalog."C" CHECK (via IS NULL OR via OPERATOR(pg_catalog.=) 'local_admin'::pg_catalog.text),
    surface pg_catalog.text COLLATE pg_catalog."C"
        CHECK (surface IS NULL OR surface OPERATOR(pg_catalog.=) ANY (ARRAY[
            'cli'::pg_catalog.text, 'web'::pg_catalog.text, 'mcp'::pg_catalog.text,
            'hook'::pg_catalog.text, 'api'::pg_catalog.text])),
    redacted pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8 CHECK (redacted OPERATOR(pg_catalog.=) ANY (ARRAY[0::pg_catalog.int8, 1::pg_catalog.int8]))
);
CREATE INDEX events_item ON events (item_id NULLS FIRST, seq);
CREATE INDEX events_board ON events (board_id NULLS FIRST, seq);
CREATE INDEX events_project ON events (project_id NULLS FIRST, seq);
CREATE INDEX events_from_project ON events (from_project_id NULLS FIRST, seq);

CREATE TABLE messages (
    seq pg_catalog.int8 GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id pg_catalog.text COLLATE pg_catalog."C" NOT NULL UNIQUE,
    recipient pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    sender pg_catalog.text COLLATE pg_catalog."C",
    thread pg_catalog.text COLLATE pg_catalog."C",
    subject pg_catalog.text COLLATE pg_catalog."C",
    body pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    comment pg_catalog.text COLLATE pg_catalog."C",
    event_seq pg_catalog.int8,
    instruction_version pg_catalog.int8,
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    topic pg_catalog.text COLLATE pg_catalog."C",
    board pg_catalog.text COLLATE pg_catalog."C",
    item pg_catalog.text COLLATE pg_catalog."C",
    created_at pg_catalog.int8 NOT NULL,
    read_at pg_catalog.int8,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    inbox_seq pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8
);
CREATE INDEX messages_recipient_time ON messages (recipient, created_at DESC, id DESC);
CREATE INDEX messages_unread ON messages (recipient, created_at DESC, id DESC)
    WHERE read_at IS NULL;
CREATE INDEX messages_read_retention ON messages (read_at NULLS FIRST) WHERE read_at IS NOT NULL;
CREATE INDEX messages_topic ON messages (recipient, topic NULLS FIRST, created_at DESC, id DESC);
CREATE INDEX messages_board ON messages (recipient, board NULLS FIRST, created_at DESC, id DESC);
CREATE INDEX messages_revision ON messages (board NULLS FIRST, instruction_version NULLS FIRST)
    WHERE instruction_version IS NOT NULL;
CREATE INDEX messages_sender ON messages (recipient, sender NULLS FIRST, created_at DESC, id DESC);
CREATE UNIQUE INDEX messages_digest ON messages (recipient)
    WHERE topic OPERATOR(pg_catalog.=) 'overflow'::pg_catalog.text AND read_at IS NULL;
CREATE INDEX messages_hook ON messages (recipient, inbox_seq) WHERE read_at IS NULL;
CREATE INDEX messages_comment ON messages (comment NULLS FIRST) WHERE comment IS NOT NULL;

CREATE TABLE inbox_events (
    recipient pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    seq pg_catalog.int8 NOT NULL,
    tag pg_catalog.int8 NOT NULL,
    at pg_catalog.int8 NOT NULL,
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (recipient, seq)
);
CREATE INDEX inbox_events_retention ON inbox_events (at);
-- `data` stays text (jsonb would change the stored bytes). Only the index
-- expression reads it as JSON.
-- Stored MessageSummary values exclude NUL. Board-core validates
-- MessageRef.channel (no NUL or control characters), MessageSubject, and
-- ResolvedWaitAnswer. The remaining strings are typed IDs or enums.
CREATE INDEX inbox_events_message_item
    ON inbox_events ((data::pg_catalog.jsonb OPERATOR(pg_catalog.#>>) '{data,message,ref,item}'::pg_catalog.text[]) COLLATE pg_catalog."C" NULLS FIRST)
    WHERE kind OPERATOR(pg_catalog.=) 'message_received'::pg_catalog.text;

INSERT INTO meta (key, value) VALUES ('sqlite_schema', '43');
