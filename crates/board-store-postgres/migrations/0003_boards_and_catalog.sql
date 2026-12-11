-- PostgreSQL migration 0003: boards and their catalog.
--
-- Matches: SQLite schema version 43 for boards, board_members, board_aliases,
-- statuses, board_watches, labels and instruction_revisions. Group C adds the
-- four triggers that guard board slugs and aliases across the two tables.

CREATE TABLE boards (
    id text COLLATE "C" PRIMARY KEY,
    slug text COLLATE "C" NOT NULL,
    name text COLLATE "C" NOT NULL,
    description text COLLATE "C" NOT NULL,
    instructions text COLLATE "C" NOT NULL,
    instructions_version bigint NOT NULL,
    version bigint NOT NULL,
    created_by text COLLATE "C" NOT NULL REFERENCES agents (id),
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    next_number bigint NOT NULL DEFAULT 1,
    data text COLLATE "C" NOT NULL,
    attachment_bytes bigint NOT NULL DEFAULT 0 CHECK (attachment_bytes >= 0)
);
CREATE UNIQUE INDEX boards_slug_nocase ON boards (lower(slug COLLATE "C"));
CREATE INDEX boards_slug_order ON boards (slug);

CREATE TABLE board_members (
    board_id text COLLATE "C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    agent_id text COLLATE "C" NOT NULL REFERENCES agents (id),
    joined_at bigint NOT NULL,
    role text COLLATE "C" NOT NULL DEFAULT 'member' CHECK (role IN ('admin', 'member')),
    PRIMARY KEY (board_id, agent_id)
);
CREATE INDEX board_members_agent ON board_members (agent_id, board_id);

CREATE TABLE board_aliases (
    slug text COLLATE "C" PRIMARY KEY,
    board_id text COLLATE "C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX board_aliases_slug_nocase ON board_aliases (lower(slug COLLATE "C"));
CREATE INDEX board_aliases_board ON board_aliases (board_id);

CREATE TABLE statuses (
    id text COLLATE "C" PRIMARY KEY,
    board_id text COLLATE "C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    kind text COLLATE "C" NOT NULL CHECK (kind IN ('task', 'project')),
    name text COLLATE "C" NOT NULL,
    category text COLLATE "C" NOT NULL,
    position bigint NOT NULL,
    color text COLLATE "C",
    data text COLLATE "C" NOT NULL,
    role text COLLATE "C"
);
CREATE UNIQUE INDEX statuses_name_nocase ON statuses (board_id, kind, lower(name COLLATE "C"));
CREATE INDEX statuses_order ON statuses (board_id, kind, position, id);
CREATE INDEX statuses_category ON statuses (category, id);
CREATE UNIQUE INDEX statuses_duplicate_role ON statuses (board_id, kind) WHERE role = 'duplicate';

CREATE TABLE board_watches (
    board_id text COLLATE "C" NOT NULL,
    agent_id text COLLATE "C" NOT NULL,
    level text COLLATE "C" NOT NULL CHECK (level IN ('new', 'all', 'none')),
    PRIMARY KEY (board_id, agent_id),
    FOREIGN KEY (board_id, agent_id) REFERENCES board_members (board_id, agent_id) ON DELETE CASCADE
);
CREATE INDEX board_watches_board_level_agent ON board_watches (board_id, level, agent_id);
CREATE INDEX board_watches_agent_board ON board_watches (agent_id, board_id);

CREATE TABLE labels (
    id text COLLATE "C" PRIMARY KEY,
    board_id text COLLATE "C" NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    name text COLLATE "C" NOT NULL,
    name_fold text COLLATE "C" NOT NULL,
    color text COLLATE "C",
    description text COLLATE "C",
    group_id text COLLATE "C" REFERENCES labels (id) ON DELETE SET NULL,
    applies_to text COLLATE "C" NOT NULL,
    version bigint NOT NULL,
    created_by text COLLATE "C" NOT NULL REFERENCES agents (id),
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    data text COLLATE "C" NOT NULL,
    UNIQUE (board_id, name_fold)
);
CREATE INDEX labels_group ON labels (group_id);

CREATE TABLE instruction_revisions (
    board text COLLATE "C" NOT NULL,
    version bigint NOT NULL,
    text text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    created_by text COLLATE "C" NOT NULL REFERENCES agents (id),
    PRIMARY KEY (board, version)
);
