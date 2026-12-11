-- PostgreSQL migration 0002: the operational tables.
--
-- Matches: SQLite schema version 43 for settings, idempotency, hook_cursors,
-- inbox_overflow_topics, inbox_overflow_items, delivery_channels and
-- deliveries. These tables have no triggers.

CREATE TABLE settings (
    key text COLLATE "C" PRIMARY KEY,
    value text COLLATE "C" NOT NULL
);

CREATE TABLE idempotency (
    agent text COLLATE "C" NOT NULL REFERENCES agents (id),
    key text COLLATE "C" NOT NULL,
    method text COLLATE "C" NOT NULL,
    fingerprint text COLLATE "C" NOT NULL,
    result text COLLATE "C" NOT NULL,
    cursor text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    inbox_cursor text COLLATE "C",
    PRIMARY KEY (agent, key)
);
CREATE INDEX idempotency_age ON idempotency (created_at);
CREATE INDEX idempotency_method ON idempotency (method);

CREATE TABLE hook_cursors (
    agent text COLLATE "C" NOT NULL REFERENCES agents (id),
    session text COLLATE "C" NOT NULL,
    seq bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (agent, session)
);

CREATE TABLE inbox_overflow_topics (
    recipient text COLLATE "C" NOT NULL REFERENCES agents (id),
    topic text COLLATE "C" NOT NULL,
    count bigint NOT NULL,
    PRIMARY KEY (recipient, topic)
);

CREATE TABLE inbox_overflow_items (
    recipient text COLLATE "C" NOT NULL REFERENCES agents (id),
    item text COLLATE "C" NOT NULL,
    board_slug text COLLATE "C" NOT NULL,
    number bigint NOT NULL,
    count bigint NOT NULL,
    PRIMARY KEY (recipient, item)
);
CREATE INDEX inbox_overflow_top ON inbox_overflow_items (recipient, count DESC, item);

CREATE TABLE delivery_channels (
    id text COLLATE "C" PRIMARY KEY,
    agent text COLLATE "C" NOT NULL REFERENCES agents (id),
    active bigint NOT NULL DEFAULT 1,
    state text COLLATE "C" NOT NULL DEFAULT 'ok',
    consecutive_dead bigint NOT NULL DEFAULT 0,
    data text COLLATE "C" NOT NULL,
    next_probe_at bigint,
    pending_session text COLLATE "C",
    repoint_refused text COLLATE "C"
);
CREATE INDEX delivery_channels_agent ON delivery_channels (agent, active, id);
CREATE INDEX delivery_channels_ready ON delivery_channels (active, state, id);
CREATE INDEX delivery_channels_probe_due ON delivery_channels (next_probe_at)
    WHERE state = 'degraded' AND active = 1;

CREATE TABLE deliveries (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    channel_id text COLLATE "C" NOT NULL REFERENCES delivery_channels (id),
    message_id text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL DEFAULT 'pending',
    created_at bigint NOT NULL,
    next_at bigint NOT NULL,
    batch_key text COLLATE "C",
    batch_data text COLLATE "C",
    attempt bigint NOT NULL DEFAULT 0,
    started_at bigint,
    finished_at bigint,
    failing_ms bigint NOT NULL DEFAULT 0,
    interval_at bigint,
    waits bigint NOT NULL DEFAULT 0,
    lane text COLLATE "C" NOT NULL DEFAULT 'immediate' CHECK (lane IN ('immediate', 'digest')),
    UNIQUE (channel_id, message_id)
);
CREATE INDEX deliveries_channel_order ON deliveries (channel_id, state, seq);
CREATE INDEX deliveries_due ON deliveries (state, next_at, seq);
CREATE INDEX deliveries_batch ON deliveries (batch_key, state);
CREATE INDEX deliveries_message ON deliveries (message_id, state);
CREATE INDEX deliveries_lease ON deliveries (started_at) WHERE state = 'in_flight';
CREATE INDEX deliveries_retention ON deliveries (state, finished_at);
CREATE INDEX deliveries_batch_data ON deliveries (seq) WHERE batch_data IS NOT NULL;
CREATE INDEX deliveries_live_head_lane ON deliveries (channel_id, lane, seq)
    WHERE state IN ('pending', 'retrying', 'in_flight');
