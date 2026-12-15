-- PostgreSQL migration 0007: SQLite 46 multi-wait table (`item_waits`).

SELECT "__workspace__".acquire_workspace_write_lock();

CREATE TABLE "__workspace__".item_waits (
    wait_id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    agent_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    asker_id pg_catalog.text COLLATE pg_catalog."C",
    state pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (state OPERATOR(pg_catalog.=) ANY (ARRAY[
            'active'::pg_catalog.text,
            'cleared'::pg_catalog.text,
            'answered'::pg_catalog.text,
            'withdrawn'::pg_catalog.text,
            'forced'::pg_catalog.text,
            'replaced'::pg_catalog.text
        ])),
    question pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    since pg_catalog.int8 NOT NULL,
    ended_at pg_catalog.int8,
    ended_seq pg_catalog.int8,
    ended_by pg_catalog.text COLLATE pg_catalog."C",
    ended_comment pg_catalog.text COLLATE pg_catalog."C",
    target_expired pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8
        CHECK (target_expired OPERATOR(pg_catalog.=) ANY (ARRAY[0::pg_catalog.int8, 1::pg_catalog.int8])),
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL
);

CREATE UNIQUE INDEX item_waits_active_key
    ON "__workspace__".item_waits (
        item_id,
        agent_id,
        COALESCE(asker_id, '') COLLATE pg_catalog."C" NULLS FIRST
    )
    WHERE state OPERATOR(pg_catalog.=) 'active';

CREATE INDEX item_waits_active_item
    ON "__workspace__".item_waits (item_id, since, wait_id)
    WHERE state OPERATOR(pg_catalog.=) 'active';

CREATE INDEX item_waits_active_agent_since
    ON "__workspace__".item_waits (agent_id, since, item_id, wait_id)
    WHERE state OPERATOR(pg_catalog.=) 'active';

CREATE INDEX item_waits_item_ended
    ON "__workspace__".item_waits (item_id, ended_seq NULLS FIRST, wait_id)
    WHERE state OPERATOR(pg_catalog.<>) 'active';

CREATE INDEX item_waits_board_ended
    ON "__workspace__".item_waits (item_id, board_id, ended_seq NULLS FIRST, wait_id)
    WHERE state OPERATOR(pg_catalog.<>) 'active';

CREATE INDEX item_waits_item ON "__workspace__".item_waits (item_id);

UPDATE "__workspace__".meta SET value = '46' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
