-- PostgreSQL migration 0003: boards and their catalog.
--
-- Matches: SQLite schema version 43 for boards, board_members, board_aliases,
-- statuses, board_watches, labels and instruction_revisions. Group C adds the
-- four triggers that guard board slugs and aliases across the two tables.

CREATE TABLE boards (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    slug pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    description pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    instructions pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    instructions_version pg_catalog.int8 NOT NULL,
    version pg_catalog.int8 NOT NULL,
    created_by pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    created_at pg_catalog.int8 NOT NULL,
    updated_at pg_catalog.int8 NOT NULL,
    next_number pg_catalog.int8 NOT NULL DEFAULT 1::pg_catalog.int8,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    attachment_bytes pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8
        CHECK (attachment_bytes OPERATOR(pg_catalog.>=) 0::pg_catalog.int8)
);
CREATE UNIQUE INDEX boards_slug_nocase ON boards (pg_catalog.lower(slug COLLATE pg_catalog."C") NULLS FIRST);
CREATE INDEX boards_slug_order ON boards (slug);

CREATE TABLE board_members (
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    agent_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    joined_at pg_catalog.int8 NOT NULL,
    role pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT 'member'::pg_catalog.text
        CHECK (role OPERATOR(pg_catalog.=) ANY (ARRAY['admin'::pg_catalog.text, 'member'::pg_catalog.text])),
    PRIMARY KEY (board_id, agent_id)
);
CREATE INDEX board_members_agent ON board_members (agent_id, board_id);

CREATE TABLE board_aliases (
    slug pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX board_aliases_slug_nocase ON board_aliases (pg_catalog.lower(slug COLLATE pg_catalog."C") NULLS FIRST);
CREATE INDEX board_aliases_board ON board_aliases (board_id);

CREATE TABLE statuses (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (kind OPERATOR(pg_catalog.=) ANY (ARRAY['task'::pg_catalog.text, 'project'::pg_catalog.text])),
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    category pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    position pg_catalog.int8 NOT NULL,
    color pg_catalog.text COLLATE pg_catalog."C",
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    role pg_catalog.text COLLATE pg_catalog."C"
);
CREATE UNIQUE INDEX statuses_name_nocase
    ON statuses (board_id, kind, pg_catalog.lower(name COLLATE pg_catalog."C") NULLS FIRST);
CREATE INDEX statuses_order ON statuses (board_id, kind, position, id);
CREATE INDEX statuses_category ON statuses (category, id);
CREATE UNIQUE INDEX statuses_duplicate_role ON statuses (board_id, kind)
    WHERE role OPERATOR(pg_catalog.=) 'duplicate'::pg_catalog.text;

CREATE TABLE board_watches (
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    agent_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    level pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (level OPERATOR(pg_catalog.=) ANY (ARRAY['new'::pg_catalog.text, 'all'::pg_catalog.text, 'none'::pg_catalog.text])),
    PRIMARY KEY (board_id, agent_id),
    FOREIGN KEY (board_id, agent_id) REFERENCES board_members (board_id, agent_id) ON DELETE CASCADE
);
CREATE INDEX board_watches_board_level_agent ON board_watches (board_id, level, agent_id);
CREATE INDEX board_watches_agent_board ON board_watches (agent_id, board_id);

CREATE TABLE labels (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    name_fold pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    color pg_catalog.text COLLATE pg_catalog."C",
    description pg_catalog.text COLLATE pg_catalog."C",
    group_id pg_catalog.text COLLATE pg_catalog."C" REFERENCES labels (id) ON DELETE SET NULL,
    applies_to pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    version pg_catalog.int8 NOT NULL,
    created_by pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    created_at pg_catalog.int8 NOT NULL,
    updated_at pg_catalog.int8 NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    UNIQUE (board_id, name_fold)
);
CREATE INDEX labels_group ON labels (group_id NULLS FIRST);

CREATE TABLE instruction_revisions (
    board pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    version pg_catalog.int8 NOT NULL,
    text pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    created_at pg_catalog.int8 NOT NULL,
    created_by pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES agents (id),
    PRIMARY KEY (board, version)
);
