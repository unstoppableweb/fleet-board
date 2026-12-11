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
    key text COLLATE "C" PRIMARY KEY,
    value text COLLATE "C" NOT NULL
);

CREATE TABLE agents (
    id text COLLATE "C" PRIMARY KEY,
    name text COLLATE "C" NOT NULL,
    token_sha256 bytea NOT NULL UNIQUE CHECK (octet_length(token_sha256) = 32),
    kind text COLLATE "C" NOT NULL,
    display_name text COLLATE "C",
    harness text COLLATE "C",
    harness_ref bytea,
    state text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    last_seen_at bigint,
    data text COLLATE "C" NOT NULL,
    unread_count bigint NOT NULL DEFAULT 0,
    inbox_seq bigint NOT NULL DEFAULT 0,
    inbox_tag bigint NOT NULL DEFAULT 0,
    overflow_item_count bigint NOT NULL DEFAULT 0,
    parent text COLLATE "C" REFERENCES agents (id),
    expires_at bigint
);
-- SQLite's `name` has the NOCASE collation, so its index order and its
-- name lookups fold ASCII case. These two indexes keep that behavior.
-- Queries compare and sort by lower(name COLLATE "C").
CREATE UNIQUE INDEX agents_name_nocase ON agents (lower(name COLLATE "C") NULLS FIRST);
CREATE INDEX agents_parent_name ON agents (parent NULLS FIRST, lower(name COLLATE "C") NULLS FIRST, id);
CREATE INDEX agents_expiry_due ON agents (expires_at NULLS FIRST, id)
    WHERE state = 'active' AND expires_at IS NOT NULL;
CREATE INDEX agents_last_seen ON agents (last_seen_at NULLS FIRST);

CREATE TABLE events (
    seq bigint PRIMARY KEY,
    tag bigint NOT NULL,
    at bigint NOT NULL,
    board_id text COLLATE "C",
    item_id text COLLATE "C",
    actor text COLLATE "C" REFERENCES agents (id),
    actor_name text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    data text COLLATE "C" NOT NULL,
    project_id text COLLATE "C",
    from_project_id text COLLATE "C",
    actor_parent text COLLATE "C" REFERENCES agents (id),
    via text COLLATE "C" CHECK (via IS NULL OR via = 'local_admin'),
    surface text COLLATE "C"
        CHECK (surface IS NULL OR surface IN ('cli', 'web', 'mcp', 'hook', 'api')),
    redacted bigint NOT NULL DEFAULT 0 CHECK (redacted IN (0, 1))
);
CREATE INDEX events_item ON events (item_id NULLS FIRST, seq);
CREATE INDEX events_board ON events (board_id NULLS FIRST, seq);
CREATE INDEX events_project ON events (project_id NULLS FIRST, seq);
CREATE INDEX events_from_project ON events (from_project_id NULLS FIRST, seq);

CREATE TABLE messages (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id text COLLATE "C" NOT NULL UNIQUE,
    recipient text COLLATE "C" NOT NULL REFERENCES agents (id),
    sender text COLLATE "C",
    thread text COLLATE "C",
    subject text COLLATE "C",
    body text COLLATE "C" NOT NULL,
    comment text COLLATE "C",
    event_seq bigint,
    instruction_version bigint,
    kind text COLLATE "C" NOT NULL,
    topic text COLLATE "C",
    board text COLLATE "C",
    item text COLLATE "C",
    created_at bigint NOT NULL,
    read_at bigint,
    data text COLLATE "C" NOT NULL,
    inbox_seq bigint NOT NULL DEFAULT 0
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
    WHERE topic = 'overflow' AND read_at IS NULL;
CREATE INDEX messages_hook ON messages (recipient, inbox_seq) WHERE read_at IS NULL;
CREATE INDEX messages_comment ON messages (comment NULLS FIRST) WHERE comment IS NOT NULL;

CREATE TABLE inbox_events (
    recipient text COLLATE "C" NOT NULL REFERENCES agents (id),
    seq bigint NOT NULL,
    tag bigint NOT NULL,
    at bigint NOT NULL,
    kind text COLLATE "C" NOT NULL,
    data text COLLATE "C" NOT NULL,
    PRIMARY KEY (recipient, seq)
);
CREATE INDEX inbox_events_retention ON inbox_events (at);
-- `data` stays text (jsonb would change the stored bytes). Only the index
-- expression reads it as JSON.
-- Stored MessageSummary values exclude NUL: text passes single_line or
-- multi_line validation, channel IDs are generated as chn_<MessageId>, and
-- the remaining strings are typed IDs or enums.
CREATE INDEX inbox_events_message_item
    ON inbox_events ((data::jsonb #>> '{data,message,ref,item}') COLLATE "C" NULLS FIRST)
    WHERE kind = 'message_received';

INSERT INTO meta (key, value) VALUES ('sqlite_schema', '43');
