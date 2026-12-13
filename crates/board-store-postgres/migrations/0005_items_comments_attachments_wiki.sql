-- PostgreSQL migration 0005: SQLite 44 item graph, comments, mentions,
-- attachments and wiki, plus the hosted per-digest state and erasure fence.

-- Take the store writer's lock before DDL locks any of its tables.
CREATE FUNCTION "__workspace__".acquire_workspace_write_lock() RETURNS pg_catalog.void
LANGUAGE plpgsql VOLATILE
SET search_path TO ''
AS $write_lock$
BEGIN
    INSERT INTO "__workspace__".settings AS locked (key, value)
    VALUES ('postgres_write_lock', '')
    ON CONFLICT (key) DO UPDATE SET value = locked.value;
    IF NOT FOUND THEN
        RAISE EXCEPTION USING ERRCODE = '40001', MESSAGE = 'workspace_write_lock_unavailable';
    END IF;
END;
$write_lock$;

SELECT "__workspace__".acquire_workspace_write_lock();

CREATE TABLE "__workspace__".items (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (kind OPERATOR(pg_catalog.=) ANY (ARRAY['task', 'project']::pg_catalog.text[])),
    status_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".statuses (id),
    number pg_catalog.int8 NOT NULL,
    key pg_catalog.text COLLATE pg_catalog."C",
    key_fingerprint pg_catalog.text COLLATE pg_catalog."C",
    title pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    description pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    owner pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id),
    priority pg_catalog.int8 NOT NULL,
    rank pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    project_id pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".items (id),
    parent_id pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".items (id),
    version pg_catalog.int8 NOT NULL,
    comment_count pg_catalog.int8 NOT NULL,
    child_count pg_catalog.int8,
    task_count pg_catalog.int8,
    open_task_count pg_catalog.int8,
    created_by pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    created_by_name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    created_at pg_catalog.int8 NOT NULL,
    updated_at pg_catalog.int8 NOT NULL,
    status_changed_at pg_catalog.int8 NOT NULL,
    claimed_at pg_catalog.int8,
    completed_at pg_catalog.int8,
    card pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    open_deps pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    dep_count pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8,
    owner_active_at pg_catalog.int8,
    waiting_on pg_catalog.text COLLATE pg_catalog."C",
    waiting_by pg_catalog.text COLLATE pg_catalog."C",
    waiting_question pg_catalog.text COLLATE pg_catalog."C",
    waiting_since pg_catalog.int8,
    attachment_count pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8
        CHECK (attachment_count OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
    open_child_count pg_catalog.int8
        CHECK (open_child_count OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
    estimate pg_catalog.int8
        CHECK (estimate IS NULL OR (estimate OPERATOR(pg_catalog.>=) 0
                                    AND estimate OPERATOR(pg_catalog.<=) 64)),
    due pg_catalog.text COLLATE pg_catalog."C"
        CHECK (
            due IS NULL OR (
                due OPERATOR(pg_catalog.~) '^[0-9]{4}-[0-9]{2}-[0-9]{2}$'
                AND due OPERATOR(pg_catalog.>=) '1970-01-01'
                AND pg_catalog.pg_input_is_valid(due, 'pg_catalog.date')
            )
        ),
    UNIQUE (board_id, number),
    CHECK (kind OPERATOR(pg_catalog.=) 'task' OR (project_id IS NULL AND parent_id IS NULL))
);
CREATE INDEX items_activity
    ON "__workspace__".items (
        (owner_active_at IS NULL) NULLS FIRST,
        COALESCE(owner_active_at, 9223372036854775807::pg_catalog.int8) NULLS FIRST, id
    );
CREATE INDEX items_board_kind_activity
    ON "__workspace__".items (
        board_id, kind, (owner_active_at IS NULL) NULLS FIRST,
        COALESCE(owner_active_at, 9223372036854775807::pg_catalog.int8) NULLS FIRST, id
    );
CREATE INDEX items_board_kind_completed ON "__workspace__".items (board_id, kind, completed_at NULLS FIRST, id);
CREATE INDEX items_board_kind_created ON "__workspace__".items (board_id, kind, created_at, id);
CREATE INDEX items_board_kind_due ON "__workspace__".items (board_id, kind, due NULLS FIRST, id);
CREATE INDEX items_board_kind_estimate ON "__workspace__".items (board_id, kind, estimate NULLS FIRST, id);
CREATE INDEX items_board_kind_priority ON "__workspace__".items (board_id, kind, priority, id);
CREATE INDEX items_board_kind_status_changed ON "__workspace__".items (board_id, kind, status_changed_at, id);
CREATE INDEX items_board_kind_title
    ON "__workspace__".items (board_id, kind, pg_catalog.lower(title COLLATE pg_catalog."C") NULLS FIRST, id);
CREATE INDEX items_board_kind_updated ON "__workspace__".items (board_id, kind, updated_at, id);
CREATE INDEX items_claim_next
    ON "__workspace__".items (board_id, status_id, priority DESC, rank, id)
    WHERE kind OPERATOR(pg_catalog.=) 'task' AND owner IS NULL AND open_deps OPERATOR(pg_catalog.=) 0::pg_catalog.int8;
CREATE INDEX items_column ON "__workspace__".items (status_id, rank, id);
CREATE INDEX items_created_by ON "__workspace__".items (created_by);
CREATE UNIQUE INDEX items_key
    ON "__workspace__".items (board_id, key NULLS FIRST)
    WHERE key IS NOT NULL;
CREATE INDEX items_kind_completed ON "__workspace__".items (kind, completed_at NULLS FIRST, id);
CREATE INDEX items_kind_created ON "__workspace__".items (kind, created_at, id);
CREATE INDEX items_kind_due ON "__workspace__".items (kind, due NULLS FIRST, id);
CREATE INDEX items_kind_estimate ON "__workspace__".items (kind, estimate NULLS FIRST, id);
CREATE INDEX items_kind_priority ON "__workspace__".items (kind, priority, id);
CREATE INDEX items_kind_status_changed ON "__workspace__".items (kind, status_changed_at, id);
CREATE INDEX items_kind_title
    ON "__workspace__".items (kind, pg_catalog.lower(title COLLATE pg_catalog."C") NULLS FIRST, id);
CREATE INDEX items_kind_updated ON "__workspace__".items (kind, updated_at, id);
CREATE INDEX items_owner ON "__workspace__".items (owner NULLS FIRST);
CREATE INDEX items_owner_activity
    ON "__workspace__".items (owner NULLS FIRST, owner_active_at NULLS FIRST)
    WHERE owner IS NOT NULL;
CREATE INDEX items_owner_board_number ON "__workspace__".items (owner NULLS FIRST, board_id, number);
CREATE INDEX items_parent ON "__workspace__".items (parent_id NULLS FIRST);
CREATE INDEX items_project ON "__workspace__".items (project_id NULLS FIRST);
CREATE INDEX items_status_priority ON "__workspace__".items (status_id, priority, rank, id);
CREATE INDEX items_status_priority_owner_rank
    ON "__workspace__".items (status_id, priority, owner NULLS FIRST, rank, id);
CREATE INDEX items_waiting_on
    ON "__workspace__".items (waiting_on NULLS FIRST, board_id, number)
    WHERE waiting_on IS NOT NULL;
CREATE INDEX items_waiting_since
    ON "__workspace__".items (waiting_on NULLS FIRST, waiting_since NULLS FIRST, id)
    WHERE waiting_on IS NOT NULL;

CREATE TABLE "__workspace__".item_aliases (
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    number pg_catalog.int8 NOT NULL
        CHECK (number OPERATOR(pg_catalog.>) 0::pg_catalog.int8),
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    PRIMARY KEY (board_id, number)
);
CREATE INDEX item_aliases_item ON "__workspace__".item_aliases (item_id);

CREATE TABLE "__workspace__".item_key_aliases (
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    key pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    PRIMARY KEY (board_id, key)
);
CREATE INDEX item_key_aliases_item ON "__workspace__".item_key_aliases (item_id);

CREATE TABLE "__workspace__".item_description_revisions (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    revision pg_catalog.int8 NOT NULL,
    text pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    author pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id),
    at pg_catalog.int8 NOT NULL,
    PRIMARY KEY (item, revision)
);
CREATE INDEX item_description_revisions_order
    ON "__workspace__".item_description_revisions (item, revision DESC);

CREATE TABLE "__workspace__".item_fields (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    key pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    value pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (item, key)
);
CREATE INDEX item_fields_lookup ON "__workspace__".item_fields (key, value, item);

CREATE TABLE "__workspace__".item_labels (
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    label_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".labels (id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, label_id)
);
CREATE INDEX item_labels_label ON "__workspace__".item_labels (label_id, item_id);

CREATE TABLE "__workspace__".item_links (
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    position pg_catalog.int8 NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    kind pg_catalog.text COLLATE pg_catalog."C",
    target pg_catalog.text COLLATE pg_catalog."C",
    PRIMARY KEY (item_id, position)
);
CREATE INDEX item_links_target ON "__workspace__".item_links (kind NULLS FIRST, target NULLS FIRST, item_id);

CREATE TABLE "__workspace__".item_pull_requests (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    owner pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    repo pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    number pg_catalog.int8 NOT NULL
        CHECK (number OPERATOR(pg_catalog.>=) 1 AND number OPERATOR(pg_catalog.<=) 2147483647),
    PRIMARY KEY (item, owner, repo, number)
);
CREATE INDEX item_pull_requests_ref ON "__workspace__".item_pull_requests (owner, repo, number);
CREATE INDEX item_pull_requests_repo ON "__workspace__".item_pull_requests (owner, repo);

CREATE TABLE "__workspace__".item_relations (
    kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (kind OPERATOR(pg_catalog.=) ANY (ARRAY['duplicates', 'related']::pg_catalog.text[])),
    a pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    b pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT '{}'::pg_catalog.text,
    created_by pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id) ON DELETE CASCADE,
    created_at pg_catalog.int8 NOT NULL,
    PRIMARY KEY (kind, a, b),
    CHECK (a OPERATOR(pg_catalog.<>) b),
    CHECK (kind OPERATOR(pg_catalog.<>) 'related' OR a OPERATOR(pg_catalog.<) b)
);
CREATE UNIQUE INDEX item_relations_one_canonical
    ON "__workspace__".item_relations (a)
    WHERE kind OPERATOR(pg_catalog.=) 'duplicates';
CREATE INDEX item_relations_reverse ON "__workspace__".item_relations (b, kind, a);

CREATE TABLE "__workspace__".item_subscribers (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    level pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT 'status'::pg_catalog.text,
    PRIMARY KEY (item, agent)
);
CREATE INDEX item_subscribers_agent ON "__workspace__".item_subscribers (agent, item);

CREATE TABLE "__workspace__".task_deps (
    task pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    depends_on pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    PRIMARY KEY (task, depends_on)
);
CREATE INDEX task_deps_reverse ON "__workspace__".task_deps (depends_on, task);

CREATE TABLE "__workspace__".comments (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    created_at pg_catalog.int8 NOT NULL,
    author pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    author_name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    data pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    reply_to pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    resolved_at pg_catalog.int8,
    resolved_by pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id),
    resolved_by_comment pg_catalog.text COLLATE pg_catalog."C"
        REFERENCES "__workspace__".comments (id) ON DELETE SET NULL,
    revision pg_catalog.int8 NOT NULL DEFAULT 0::pg_catalog.int8
        CHECK (revision OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
    edited_at pg_catalog.int8,
    edited_by pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id),
    deleted_at pg_catalog.int8,
    deleted_by pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id)
);
CREATE INDEX comments_item ON "__workspace__".comments (item_id, created_at, id);
CREATE INDEX comments_resolved_by_comment
    ON "__workspace__".comments (resolved_by_comment NULLS FIRST)
    WHERE resolved_by_comment IS NOT NULL;
CREATE INDEX comments_thread_replies
    ON "__workspace__".comments (reply_to NULLS FIRST, created_at, id)
    WHERE reply_to IS NOT NULL;

CREATE TABLE "__workspace__".comment_revisions (
    comment_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    revision pg_catalog.int8 NOT NULL
        CHECK (revision OPERATOR(pg_catalog.>=) 1::pg_catalog.int8),
    body pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    mentions pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT '[]'::pg_catalog.text,
    editor pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    at pg_catalog.int8 NOT NULL,
    PRIMARY KEY (comment_id, revision)
);

CREATE TABLE "__workspace__".comment_reactions (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    comment_id pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    at pg_catalog.int8 NOT NULL
);
CREATE INDEX comment_reactions_comment
    ON "__workspace__".comment_reactions (comment_id NULLS FIRST, name, at)
    WHERE comment_id IS NOT NULL;
CREATE INDEX comment_reactions_description
    ON "__workspace__".comment_reactions (item, name, at)
    WHERE comment_id IS NULL;
CREATE UNIQUE INDEX comment_reactions_one
    ON "__workspace__".comment_reactions (item, COALESCE(comment_id, '') COLLATE pg_catalog."C" NULLS FIRST, agent, name);

CREATE TABLE "__workspace__".comment_reaction_notices (
    comment_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (comment_id, agent, name)
);

CREATE TABLE "__workspace__".comment_thread_participants (
    root_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    agent_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id) ON DELETE CASCADE,
    PRIMARY KEY (root_id, agent_id)
);
CREATE INDEX comment_thread_participants_agent ON "__workspace__".comment_thread_participants (agent_id);

CREATE TABLE "__workspace__".mentions (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    source_kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (source_kind OPERATOR(pg_catalog.=) ANY (ARRAY['title', 'description', 'comment']::pg_catalog.text[])),
    source_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    start pg_catalog.int8 NOT NULL
        CHECK (start OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
    len pg_catalog.int8 NOT NULL
        CHECK (len OPERATOR(pg_catalog.>) 0::pg_catalog.int8),
    agent pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    created_at pg_catalog.int8 NOT NULL,
    PRIMARY KEY (item, source_kind, source_id, start)
);
CREATE INDEX mentions_agent_created ON "__workspace__".mentions (agent, created_at DESC, item, start);
CREATE INDEX mentions_item ON "__workspace__".mentions (item);

CREATE TABLE "__workspace__".mention_sources (
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    source_kind pg_catalog.text COLLATE pg_catalog."C" NOT NULL
        CHECK (source_kind OPERATOR(pg_catalog.=) ANY (ARRAY['title', 'description']::pg_catalog.text[])),
    saved_by pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".agents (id),
    saved_at pg_catalog.int8 NOT NULL,
    PRIMARY KEY (item, source_kind)
);

CREATE TABLE "__workspace__".mention_events (
    seq pg_catalog.int8 PRIMARY KEY REFERENCES "__workspace__".events (seq) ON DELETE CASCADE,
    item pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    actor pg_catalog.text COLLATE pg_catalog."C",
    at pg_catalog.int8 NOT NULL,
    notice_agents pg_catalog.text COLLATE pg_catalog."C" NOT NULL DEFAULT '[]'::pg_catalog.text
);
CREATE INDEX mention_events_actor_at ON "__workspace__".mention_events (actor NULLS FIRST, at, seq);
CREATE INDEX mention_events_item_at ON "__workspace__".mention_events (item, at, seq);

-- Keep a row even when no object exists, so every operation locks the same
-- key. The attachment foreign key and index record the live references.
CREATE TABLE "__workspace__".blob_states (
    key pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY
        CHECK (key OPERATOR(pg_catalog.~) '^sha256/[0-9a-f]{64}$'),
    generation pg_catalog.numeric
        CHECK (generation OPERATOR(pg_catalog.>=) 1
               AND generation OPERATOR(pg_catalog.<=) 18446744073709551615
               AND generation OPERATOR(pg_catalog.=) pg_catalog.trunc(generation))
);

CREATE TABLE "__workspace__".attachments (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    item_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
    comment_id pg_catalog.text COLLATE pg_catalog."C" REFERENCES "__workspace__".comments (id) ON DELETE CASCADE,
    blob_key pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    size pg_catalog.int8 NOT NULL
        CHECK (size OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
    content_type pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    sha256 pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    uploader pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".agents (id),
    uploader_name pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    created_at pg_catalog.int8 NOT NULL,
    FOREIGN KEY (blob_key) REFERENCES "__workspace__".blob_states (key),
    CHECK (blob_key OPERATOR(pg_catalog.=) pg_catalog.concat('sha256/', sha256))
);
CREATE INDEX attachments_blob_key ON "__workspace__".attachments (blob_key);
CREATE INDEX attachments_comment ON "__workspace__".attachments (comment_id NULLS FIRST, id);
CREATE INDEX attachments_item ON "__workspace__".attachments (item_id, id);

CREATE TABLE "__workspace__".blob_erasures (
    key pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
    at pg_catalog.int8 NOT NULL,
    generation pg_catalog.numeric NOT NULL
        CHECK (generation OPERATOR(pg_catalog.>=) 1
               AND generation OPERATOR(pg_catalog.<=) 18446744073709551615
               AND generation OPERATOR(pg_catalog.=) pg_catalog.trunc(generation)),
    FOREIGN KEY (key) REFERENCES "__workspace__".blob_states (key)
);

CREATE TABLE "__workspace__".blob_erasure_sources (
    key pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".blob_erasures (key) ON DELETE CASCADE,
    comment_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (key, comment_id)
);
CREATE INDEX blob_erasure_sources_comment ON "__workspace__".blob_erasure_sources (comment_id);

CREATE TABLE "__workspace__".wiki_pages (
    id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY NOT NULL,
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE RESTRICT,
    path pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    revision pg_catalog.int8 NOT NULL
        CHECK (revision OPERATOR(pg_catalog.>=) 1::pg_catalog.int8),
    markdown pg_catalog.bytea NOT NULL
);
CREATE INDEX wiki_pages_path_lookup
    ON "__workspace__".wiki_pages (board_id, pg_catalog.left(path, 256) NULLS FIRST);

CREATE TABLE "__workspace__".wiki_revisions (
    page_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".wiki_pages (id) ON DELETE RESTRICT,
    revision pg_catalog.int8 NOT NULL
        CHECK (revision OPERATOR(pg_catalog.>=) 1::pg_catalog.int8),
    markdown pg_catalog.bytea NOT NULL,
    PRIMARY KEY (page_id, revision)
);

CREATE TABLE "__workspace__".wiki_vault_usage (
    board_id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    markdown_bytes pg_catalog.int8 NOT NULL
        CHECK (markdown_bytes OPERATOR(pg_catalog.>=) 0::pg_catalog.int8)
);

-- Item keys and aliases share a reservation within each board. The upsert
-- serializes competing inserts even when neither table has the key yet.
CREATE TABLE "__workspace__".item_key_locks (
    board_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".boards (id) ON DELETE CASCADE,
    key pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
    PRIMARY KEY (board_id, key)
);

CREATE FUNCTION "__workspace__".guard_item_key() RETURNS pg_catalog.trigger
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path TO ''
AS $item_key$
DECLARE
    reserved pg_catalog.bool;
BEGIN
    IF NEW.key IS NULL THEN
        RETURN NEW;
    END IF;
    INSERT INTO "__workspace__".item_key_locks (board_id, key) VALUES (NEW.board_id, NEW.key)
    ON CONFLICT (board_id, key) DO UPDATE SET key = EXCLUDED.key;

    IF TG_TABLE_NAME OPERATOR(pg_catalog.=) 'items'::pg_catalog.name THEN
        SELECT EXISTS (
            SELECT 1 FROM "__workspace__".item_key_aliases
            WHERE board_id OPERATOR(pg_catalog.=) NEW.board_id
              AND key OPERATOR(pg_catalog.=) NEW.key
              AND item_id OPERATOR(pg_catalog.<>) NEW.id
        ) INTO reserved;
    ELSE
        SELECT EXISTS (
            SELECT 1 FROM "__workspace__".items
            WHERE board_id OPERATOR(pg_catalog.=) NEW.board_id
              AND key OPERATOR(pg_catalog.=) NEW.key
              AND id OPERATOR(pg_catalog.<>) NEW.item_id
        ) INTO reserved;
    END IF;
    IF reserved THEN
        RAISE EXCEPTION USING ERRCODE = '23505', MESSAGE = 'key_exists';
    END IF;
    RETURN NEW;
END;
$item_key$;

CREATE TRIGGER items_key_alias_reserved_insert
BEFORE INSERT ON "__workspace__".items
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_item_key();

CREATE TRIGGER items_key_alias_reserved_update
BEFORE UPDATE OF board_id, key ON "__workspace__".items
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_item_key();

CREATE TRIGGER item_key_aliases_live_key_insert
BEFORE INSERT ON "__workspace__".item_key_aliases
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_item_key();

CREATE TRIGGER item_key_aliases_live_key_update
BEFORE UPDATE OF board_id, key, item_id ON "__workspace__".item_key_aliases
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_item_key();

-- Use the FK action to clear surviving references during a bulk cascade,
-- then remove the matching field from the stored comment projection.
CREATE FUNCTION "__workspace__".clear_comment_resolution() RETURNS pg_catalog.trigger
LANGUAGE plpgsql VOLATILE
SET search_path TO ''
AS $comment_resolution$
BEGIN
    IF OLD.resolved_by_comment IS NOT NULL AND NEW.resolved_by_comment IS NULL THEN
        NEW.data := (NEW.data::pg_catalog.jsonb OPERATOR(pg_catalog.-) 'resolved_by_comment'::pg_catalog.text)::pg_catalog.text;
    END IF;
    RETURN NEW;
END;
$comment_resolution$;

CREATE TRIGGER comments_resolved_by_comment_set_null
BEFORE UPDATE OF resolved_by_comment ON "__workspace__".comments
FOR EACH ROW EXECUTE FUNCTION "__workspace__".clear_comment_resolution();

CREATE FUNCTION "__workspace__".lock_workspace_write() RETURNS pg_catalog.trigger
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path TO ''
AS $workspace_write$
BEGIN
    PERFORM "__workspace__".acquire_workspace_write_lock();
    RETURN NULL;
END;
$workspace_write$;

CREATE TRIGGER meta_lock_update_delete
BEFORE UPDATE OR DELETE ON "__workspace__".meta
FOR EACH STATEMENT EXECUTE FUNCTION "__workspace__".lock_workspace_write();

-- Serialize path writers before they lock any wiki page rows.
CREATE TRIGGER wiki_pages_lock_path_writes
BEFORE INSERT OR UPDATE OF board_id, path ON "__workspace__".wiki_pages
FOR EACH STATEMENT EXECUTE FUNCTION "__workspace__".lock_workspace_write();

CREATE FUNCTION "__workspace__".guard_wiki_path() RETURNS pg_catalog.trigger
LANGUAGE plpgsql VOLATILE
SET search_path TO ''
AS $wiki_path$
DECLARE
    previous_id pg_catalog.text;
BEGIN
    IF TG_OP OPERATOR(pg_catalog.=) 'UPDATE' THEN
        previous_id := OLD.id;
    END IF;
    IF EXISTS (
        SELECT 1 FROM "__workspace__".wiki_pages
        WHERE board_id OPERATOR(pg_catalog.=) NEW.board_id
          AND pg_catalog.left(path, 256) OPERATOR(pg_catalog.=) pg_catalog.left(NEW.path, 256)
          AND path OPERATOR(pg_catalog.=) NEW.path
          AND id IS DISTINCT FROM previous_id
    ) THEN
        RAISE EXCEPTION USING ERRCODE = '23505', MESSAGE = 'wiki_path_exists';
    END IF;
    RETURN NEW;
END;
$wiki_path$;

CREATE TRIGGER wiki_pages_guard_path
BEFORE INSERT OR UPDATE OF board_id, path ON "__workspace__".wiki_pages
FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_wiki_path();

REVOKE ALL ON TABLE "__workspace__".item_key_locks FROM PUBLIC CASCADE;
REVOKE EXECUTE ON FUNCTION "__workspace__".guard_item_key(),
    "__workspace__".clear_comment_resolution(), "__workspace__".lock_workspace_write(),
    "__workspace__".acquire_workspace_write_lock(), "__workspace__".guard_wiki_path()
    FROM PUBLIC CASCADE;

DO $$
DECLARE
    grant_target pg_catalog.record;
BEGIN
    FOR grant_target IN
        SELECT 'TABLE "__workspace__".item_key_locks' AS object, roles.rolname
        FROM pg_catalog.pg_class AS locks
        CROSS JOIN LATERAL pg_catalog.aclexplode(locks.relacl) AS acl
        JOIN pg_catalog.pg_roles AS roles ON roles.oid OPERATOR(pg_catalog.=) acl.grantee
        WHERE locks.oid OPERATOR(pg_catalog.=) '"__workspace__".item_key_locks'::pg_catalog.regclass
          AND acl.grantee OPERATOR(pg_catalog.<>) locks.relowner
        UNION ALL
        SELECT pg_catalog.format('FUNCTION "__workspace__".%I()', p.proname), roles.rolname
        FROM pg_catalog.pg_proc AS p
        CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) AS acl
        JOIN pg_catalog.pg_roles AS roles ON roles.oid OPERATOR(pg_catalog.=) acl.grantee
        WHERE p.oid OPERATOR(pg_catalog.=) ANY (ARRAY[
            '"__workspace__".guard_item_key()'::pg_catalog.regprocedure,
            '"__workspace__".clear_comment_resolution()'::pg_catalog.regprocedure,
            '"__workspace__".lock_workspace_write()'::pg_catalog.regprocedure,
            '"__workspace__".acquire_workspace_write_lock()'::pg_catalog.regprocedure,
            '"__workspace__".guard_wiki_path()'::pg_catalog.regprocedure
        ])
          AND acl.grantee OPERATOR(pg_catalog.<>) p.proowner
    LOOP
        EXECUTE pg_catalog.format('REVOKE ALL ON %s FROM %I CASCADE', grant_target.object, grant_target.rolname);
    END LOOP;
END;
$$;

UPDATE "__workspace__".meta SET value = '44' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
