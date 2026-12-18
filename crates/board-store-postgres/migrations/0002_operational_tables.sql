-- PostgreSQL migration 0002: the operational tables.
--
-- Matches: SQLite schema version 43 for settings, idempotency, hook_cursors,
-- inbox_overflow_topics, inbox_overflow_items, delivery_channels and
-- deliveries. These tables have no triggers.

CREATE TABLE settings (
    key pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    value pg_catalog.text COLLATE pg_catalog."C" NOT NULL
);

CREATE TABLE idempotency (
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    key pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    method pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    fingerprint pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    result pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    cursor pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    created_at pg_catalog.int8 NOT NULL,
    inbox_cursor pg_catalog.text COLLATE pg_catalog."C",
    PRIMARY KEY (agent, key)
);
CREATE INDEX idempotency_age ON idempotency (created_at);
CREATE INDEX idempotency_method ON idempotency (method);

CREATE TABLE hook_cursors (
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    session pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    seq pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    PRIMARY KEY (agent, session)
);

CREATE TABLE inbox_overflow_topics (
    recipient pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    topic pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    count pg_catalog.int8 NOT NULL,
    PRIMARY KEY (recipient, topic)
);

CREATE TABLE inbox_overflow_items (
    recipient pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    board_slug pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    number pg_catalog.int8 NOT NULL,
    count pg_catalog.int8 NOT NULL,
    PRIMARY KEY (recipient, item)
);
CREATE INDEX inbox_overflow_top ON inbox_overflow_items (recipient, count DESC, item);

CREATE TABLE delivery_channels (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    active pg_catalog.int8 NOT NULL DEFAULT 1::pg_catalog.int8,
    state pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT 'ok'::pg_catalog.text,
    consecutive_dead pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    next_probe_at pg_catalog.int8,
    pending_session pg_catalog.text COLLATE pg_catalog."C",
    repoint_refused pg_catalog.text COLLATE pg_catalog."C"
);
CREATE INDEX delivery_channels_agent ON delivery_channels (agent, active, id);
CREATE INDEX delivery_channels_ready ON delivery_channels (active, state, id);
CREATE INDEX delivery_channels_probe_due ON delivery_channels (next_probe_at NULLS FIRST)
    WHERE state OPERATOR(pg_catalog.=) 'degraded'::pg_catalog.text
        AND active OPERATOR(pg_catalog.=) 1::pg_catalog.int8;

CREATE TABLE deliveries (
    seq pg_catalog.int8 GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    channel_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES delivery_channels (id),
    message_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    state pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT 'pending'::pg_catalog.text,
    created_at pg_catalog.int8 NOT NULL,
    next_at pg_catalog.int8 NOT NULL,
    batch_key pg_catalog.text COLLATE pg_catalog."C",
    batch_data pg_catalog.text COLLATE pg_catalog."C",
    attempt pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    started_at pg_catalog.int8,
    finished_at pg_catalog.int8,
    failing_ms pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    interval_at pg_catalog.int8,
    waits pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    lane pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT 'immediate'::pg_catalog.text
        CHECK (lane OPERATOR(pg_catalog.=) ANY (ARRAY['immediate'::pg_catalog.text, 'digest'::pg_catalog.text])),
    UNIQUE (channel_id, message_id)
);
CREATE INDEX deliveries_channel_order ON deliveries (channel_id, state, seq);
CREATE INDEX deliveries_due ON deliveries (state, next_at, seq);
CREATE INDEX deliveries_batch ON deliveries (batch_key NULLS FIRST, state);
CREATE INDEX deliveries_message ON deliveries (message_id, state);
CREATE INDEX deliveries_lease ON deliveries (started_at NULLS FIRST)
    WHERE state OPERATOR(pg_catalog.=) 'in_flight'::pg_catalog.text;
CREATE INDEX deliveries_retention ON deliveries (state, finished_at NULLS FIRST);
CREATE INDEX deliveries_batch_data ON deliveries (seq) WHERE batch_data IS NOT NULL;
CREATE INDEX deliveries_live_head_lane ON deliveries (channel_id, lane, seq)
    WHERE state OPERATOR(pg_catalog.=) ANY (ARRAY[
        'pending'::pg_catalog.text, 'retrying'::pg_catalog.text, 'in_flight'::pg_catalog.text]);
