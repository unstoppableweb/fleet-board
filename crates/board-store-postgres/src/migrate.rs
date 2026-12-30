//! The PostgreSQL schema migrations of one workspace schema.
//!
//! The migrator role runs them. It owns the workspace schema. The runtime
//! role has no DDL privilege, so it cannot migrate. PostgreSQL migrations
//! have their own numbers, separate from SQLite's, in merge order.

use std::{
    fmt,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use board_core::{
    Agent, AgentName, AgentRef, BoardId, EventBody, ItemCard, ItemDetail, StoreId, Timestamp,
    WaitCardEntry, WaitQuestion, wait_question_preview,
};
use postgres::{
    CancelToken, Client, Config, IsolationLevel, Socket,
    error::SqlState,
    tls::{MakeTlsConnect, TlsConnect},
};
use serde::Serialize;

use crate::open::{Hidden, LOG_SETTINGS, Sql, logging_is_safe};

const V1_SQL: &str = include_str!("../migrations/0001_replica_inputs.sql");
const V2_SQL: &str = include_str!("../migrations/0002_operational_tables.sql");
const V3_SQL: &str = include_str!("../migrations/0003_boards_and_catalog.sql");
const V4_SQL: &str = include_str!("../migrations/0004_board_slug_triggers.sql");

const V5_SQL: &str = include_str!("../migrations/0005_items_comments_attachments_wiki.sql");
const V6_SQL: &str = include_str!("../migrations/0006_client_session.sql");
const V8_SQL: &str = include_str!("../migrations/0008_events_actor.sql");
const FAVORITES_SQL: &str = include_str!("../migrations/0007_favorites.sql");
const FAVORITES_VERSION: i64 = 7;
const ITEM_WAITS_SQL: &str = include_str!("../migrations/0009_item_waits.sql");
const ITEM_WAITS_VERSION: i64 = 9;
const EVENT_SCOPE_SQL: &str = include_str!("../migrations/0010_event_scope_boards.sql");
const EVENT_SCOPE_VERSION: i64 = 10;
const TRGM_SQL: &str = include_str!("../migrations/0011_items_title_trgm.sql");
const TRGM_VERSION: i64 = 11;
const TITLE_FOLD_SQL: &str = include_str!("../migrations/0012_items_title_fold.sql");
/// Builds the replacement `items_title_trgm` GIN index on `title_fold`.
/// Runs after `backfill_title_fold` so the batch UPDATE does not maintain
/// the GIN index per row.
const TITLE_FOLD_INDEX_SQL: &str = r#"
DO $$
DECLARE
    trgm_ns pg_catalog.text;
BEGIN
    SELECT n.nspname::pg_catalog.text
      INTO trgm_ns
      FROM pg_catalog.pg_extension e
      JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) e.extnamespace
     WHERE e.extname OPERATOR(pg_catalog.=) 'pg_trgm'::pg_catalog.name;
    IF trgm_ns IS NULL THEN
        RAISE EXCEPTION
            'pg_trgm is not installed; run CREATE EXTENSION pg_trgm first';
    END IF;
    EXECUTE pg_catalog.format(
        'CREATE INDEX items_title_trgm ON "__workspace__".items'
        ' USING gin'
        ' (title_fold %I.gin_trgm_ops)',
        trgm_ns
    );
END $$;
"#;
const TITLE_FOLD_VERSION: i64 = 12;
const BOARD_APPEARANCE_SQL: &str = include_str!("../migrations/0013_board_appearance.sql");
const BOARD_APPEARANCE_VERSION: i64 = 13;
const PROJECT_MILESTONES_SQL: &str = include_str!("../migrations/0014_project_milestones.sql");
const PROJECT_MILESTONES_VERSION: i64 = 14;
const PROJECT_APPEARANCE_SQL: &str = include_str!("../migrations/0015_project_appearance.sql");
const PROJECT_APPEARANCE_VERSION: i64 = 15;
const OWNER_ASSIGNMENT_SQL: &str = include_str!("../migrations/0016_owner_assignment.sql");
const OWNER_ASSIGNMENT_VERSION: i64 = 16;
const BOARD_ORDER_SQL: &str = include_str!("../migrations/0017_board_order.sql");

/// Events that one scope backfill step reads.
const EVENT_SCOPE_BATCH: usize = 1000;

/// The schema version this code writes and reads.
pub const CURRENT_VERSION: i64 = 17;

/// The `meta` key of the PostgreSQL schema version.
const VERSION_KEY: &str = "postgres_schema";

const FRESH_SCHEMA_OBJECTS: &str = r#"
WITH workspace AS (
    SELECT oid FROM pg_catalog.pg_namespace WHERE nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
), lock_table AS (
    SELECT c.oid, c.reltype, t.typarray FROM workspace w
    JOIN pg_catalog.pg_class c ON c.relnamespace OPERATOR(pg_catalog.=) w.oid
    JOIN pg_catalog.pg_type t ON t.oid OPERATOR(pg_catalog.=) c.reltype
    WHERE c.relname OPERATOR(pg_catalog.=) 'migration_lock'::pg_catalog.name
      AND c.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog."char"
)
SELECT EXISTS (
    SELECT 1 FROM workspace w JOIN pg_catalog.pg_class c ON c.relnamespace OPERATOR(pg_catalog.=) w.oid
    WHERE NOT EXISTS (SELECT 1 FROM lock_table l WHERE l.oid OPERATOR(pg_catalog.=) c.oid)
    UNION ALL
    SELECT 1 FROM workspace w JOIN pg_catalog.pg_collation c ON c.collnamespace OPERATOR(pg_catalog.=) w.oid
    UNION ALL
    SELECT 1 FROM workspace w JOIN pg_catalog.pg_proc p ON p.pronamespace OPERATOR(pg_catalog.=) w.oid
    UNION ALL
    SELECT 1 FROM workspace w JOIN pg_catalog.pg_operator o ON o.oprnamespace OPERATOR(pg_catalog.=) w.oid
    UNION ALL
    SELECT 1 FROM workspace w JOIN pg_catalog.pg_type t ON t.typnamespace OPERATOR(pg_catalog.=) w.oid
    WHERE NOT EXISTS (SELECT 1 FROM lock_table l
        WHERE t.oid OPERATOR(pg_catalog.=) l.reltype OR t.oid OPERATOR(pg_catalog.=) l.typarray)
)
"#;

macro_rules! catalog_facts {
    ($tables:literal) => {
        concat!(
            r#"
WITH ported AS (
    SELECT c.oid, c.relname::pg_catalog.text AS name, c.relkind, c.relpersistence, c.relnamespace,
           c.relrowsecurity, c.relforcerowsecurity
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
    WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
      AND c.relname OPERATOR(pg_catalog.=) ANY (ARRAY["#,
            $tables,
            r#"]::pg_catalog.name[])
), collations AS (
    SELECT c.oid, n.nspname::pg_catalog.text OPERATOR(pg_catalog.||) '.'
               OPERATOR(pg_catalog.||) c.collname::pg_catalog.text AS name
    FROM pg_catalog.pg_collation c
    JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.collnamespace
)
SELECT ARRAY['table', p.name, p.relkind::pg_catalog.text, p.relpersistence::pg_catalog.text,
             p.relrowsecurity::pg_catalog.text, p.relforcerowsecurity::pg_catalog.text]
FROM ported p
UNION ALL
SELECT ARRAY['column', p.name, a.attnum::pg_catalog.text, a.attname::pg_catalog.text,
             pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull::pg_catalog.text,
             coalesce(pg_catalog.pg_get_expr(d.adbin, d.adrelid, false), ''),
             a.attidentity::pg_catalog.text, a.attgenerated::pg_catalog.text, coalesce(co.name, '')]
FROM ported p JOIN pg_catalog.pg_attribute a ON a.attrelid OPERATOR(pg_catalog.=) p.oid
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid OPERATOR(pg_catalog.=) a.attrelid
                               AND d.adnum OPERATOR(pg_catalog.=) a.attnum
LEFT JOIN collations co ON co.oid OPERATOR(pg_catalog.=) a.attcollation
WHERE a.attnum OPERATOR(pg_catalog.>) 0 AND NOT a.attisdropped
UNION ALL
SELECT ARRAY['sequence', p.name, a.attname::pg_catalog.text, s.seqstart::pg_catalog.text,
             s.seqincrement::pg_catalog.text, s.seqmin::pg_catalog.text, s.seqmax::pg_catalog.text,
             s.seqcache::pg_catalog.text, s.seqcycle::pg_catalog.text]
FROM ported p JOIN pg_catalog.pg_attribute a ON a.attrelid OPERATOR(pg_catalog.=) p.oid
JOIN pg_catalog.pg_depend d ON d.refobjid OPERATOR(pg_catalog.=) a.attrelid
 AND d.refobjsubid OPERATOR(pg_catalog.=) a.attnum
 AND d.refclassid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
 AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
 AND d.objsubid OPERATOR(pg_catalog.=) 0
 AND d.deptype OPERATOR(pg_catalog.=) 'i'::pg_catalog."char"
JOIN pg_catalog.pg_sequence s ON s.seqrelid OPERATOR(pg_catalog.=) d.objid
WHERE a.attidentity OPERATOR(pg_catalog.<>) ''::pg_catalog."char"
UNION ALL
SELECT ARRAY['constraint', p.name, c.conname::pg_catalog.text, c.contype::pg_catalog.text,
             coalesce(c.conkey::pg_catalog.text, ''), c.convalidated::pg_catalog.text,
             c.condeferrable::pg_catalog.text, c.condeferred::pg_catalog.text,
             coalesce(pg_catalog.pg_get_expr(c.conbin, c.conrelid, false), ''),
             coalesce(t.relname::pg_catalog.text, ''),
             coalesce((t.relnamespace OPERATOR(pg_catalog.=) p.relnamespace)::pg_catalog.text, ''),
             coalesce(c.confkey::pg_catalog.text, ''),
             CASE WHEN t.oid IS NOT NULL THEN c.confupdtype::pg_catalog.text ELSE '' END,
             CASE WHEN t.oid IS NOT NULL THEN c.confdeltype::pg_catalog.text ELSE '' END,
             CASE WHEN t.oid IS NOT NULL THEN c.confmatchtype::pg_catalog.text ELSE '' END]
FROM ported p JOIN pg_catalog.pg_constraint c ON c.conrelid OPERATOR(pg_catalog.=) p.oid
LEFT JOIN pg_catalog.pg_class t ON t.oid OPERATOR(pg_catalog.=) c.confrelid
UNION ALL
SELECT ARRAY['fk_triggers', p.name, c.conname::pg_catalog.text, pg_catalog.count(*)::pg_catalog.text,
             pg_catalog.bool_and(t.tgenabled OPERATOR(pg_catalog.=) 'O'::pg_catalog."char")::pg_catalog.text]
FROM ported p JOIN pg_catalog.pg_constraint c ON c.conrelid OPERATOR(pg_catalog.=) p.oid
JOIN pg_catalog.pg_trigger t ON t.tgconstraint OPERATOR(pg_catalog.=) c.oid AND t.tgisinternal
WHERE c.contype OPERATOR(pg_catalog.=) 'f'::pg_catalog."char"
GROUP BY p.name, c.conname
UNION ALL
SELECT ARRAY['index', p.name, c.relname::pg_catalog.text, am.amname::pg_catalog.text,
             i.indisunique::pg_catalog.text, i.indisprimary::pg_catalog.text,
             (i.indisvalid AND i.indisready AND i.indislive AND i.indimmediate
              AND NOT i.indnullsnotdistinct)::pg_catalog.text,
             i.indkey::pg_catalog.text, i.indoption::pg_catalog.text,
             coalesce(pg_catalog.pg_get_expr(i.indexprs, i.indrelid, false), ''),
             coalesce(pg_catalog.pg_get_expr(i.indpred, i.indrelid, false), '')]
FROM ported p JOIN pg_catalog.pg_index i ON i.indrelid OPERATOR(pg_catalog.=) p.oid
JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) i.indexrelid
JOIN pg_catalog.pg_am am ON am.oid OPERATOR(pg_catalog.=) c.relam
UNION ALL
SELECT ARRAY['index key', p.name, c.relname::pg_catalog.text, k.pos::pg_catalog.text,
             coalesce(co.name, ''), n.nspname::pg_catalog.text, op.opcname::pg_catalog.text]
FROM ported p JOIN pg_catalog.pg_index i ON i.indrelid OPERATOR(pg_catalog.=) p.oid
JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) i.indexrelid
CROSS JOIN LATERAL pg_catalog.unnest(i.indclass::pg_catalog.oid[]) WITH ORDINALITY k(oid, pos)
JOIN pg_catalog.pg_opclass op ON op.oid OPERATOR(pg_catalog.=) k.oid
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) op.opcnamespace
LEFT JOIN collations co ON co.oid OPERATOR(pg_catalog.=) i.indcollation[k.pos OPERATOR(pg_catalog.-) 1]
UNION ALL
SELECT ARRAY['trigger', p.name, t.tgname::pg_catalog.text, t.tgtype::pg_catalog.text,
             t.tgattr::pg_catalog.text, t.tgenabled::pg_catalog.text, f.proname::pg_catalog.text,
             (f.pronamespace OPERATOR(pg_catalog.=) p.relnamespace)::pg_catalog.text,
             (t.tgnargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2
              AND t.tgconstraint OPERATOR(pg_catalog.=) 0::pg_catalog.oid
              AND t.tgqual IS NULL AND t.tgoldtable IS NULL AND t.tgnewtable IS NULL)::pg_catalog.text]
FROM ported p JOIN pg_catalog.pg_trigger t ON t.tgrelid OPERATOR(pg_catalog.=) p.oid
JOIN pg_catalog.pg_proc f ON f.oid OPERATOR(pg_catalog.=) t.tgfoid
WHERE NOT t.tgisinternal
"#
        )
    };
}

const V1_CATALOG_FACTS: &str =
    catalog_facts!("'meta', 'agents', 'events', 'messages', 'inbox_events'");
const V2_CATALOG_FACTS: &str = catalog_facts!(
    "'meta', 'agents', 'events', 'messages', 'inbox_events', 'settings', 'idempotency', \
     'hook_cursors', 'inbox_overflow_topics', 'inbox_overflow_items', 'delivery_channels', 'deliveries'"
);
const V3_CATALOG_FACTS: &str = catalog_facts!(
    "'meta', 'agents', 'events', 'messages', 'inbox_events', 'settings', 'idempotency', \
     'hook_cursors', 'inbox_overflow_topics', 'inbox_overflow_items', 'delivery_channels', 'deliveries', \
     'boards', 'board_members', 'board_aliases', 'statuses', 'board_watches', 'labels', 'instruction_revisions'"
);
const V4_CATALOG_FACTS: &str = catalog_facts!(
    "'meta', 'agents', 'events', 'messages', 'inbox_events', 'settings', 'idempotency', \
     'hook_cursors', 'inbox_overflow_topics', 'inbox_overflow_items', 'delivery_channels', 'deliveries', \
     'boards', 'board_members', 'board_aliases', 'statuses', 'board_watches', 'labels', 'instruction_revisions', \
     'board_slug_locks'"
);

const V5_CATALOG_FACTS: &str = catalog_facts!(
    "'items', 'item_aliases', 'item_key_aliases', 'item_key_locks', 'item_description_revisions', \
     'item_fields', 'item_labels', 'item_links', 'item_pull_requests', 'item_relations', \
     'item_subscribers', 'task_deps', 'comments', 'comment_revisions', 'comment_reactions', \
     'comment_reaction_notices', 'comment_thread_participants', 'mentions', 'mention_sources', \
     'mention_events', 'attachments', 'blob_states', 'blob_erasures', 'blob_erasure_sources', \
     'wiki_pages', 'wiki_revisions', 'wiki_vault_usage'"
);

const V5_GUARD_FACTS: &str = r#"
WITH workspace AS (
    SELECT oid, nspowner FROM pg_catalog.pg_namespace WHERE nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
), expected(name, body, definer, result_type) AS (
    VALUES ('guard_item_key'::pg_catalog.name, $2::pg_catalog.text, true, 'pg_catalog.trigger'::pg_catalog.regtype),
           ('clear_comment_resolution', $3::pg_catalog.text, false, 'pg_catalog.trigger'::pg_catalog.regtype),
           ('lock_workspace_write', $4::pg_catalog.text, true, 'pg_catalog.trigger'::pg_catalog.regtype),
           ('acquire_workspace_write_lock', $5::pg_catalog.text, false, 'pg_catalog.void'::pg_catalog.regtype),
           ('guard_wiki_path', $6::pg_catalog.text, false, 'pg_catalog.trigger'::pg_catalog.regtype)
)
SELECT ARRAY['function', p.proname::pg_catalog.text, l.lanname::pg_catalog.text,
             (p.prorettype OPERATOR(pg_catalog.=) e.result_type
              AND p.pronargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2 AND NOT p.proretset
              AND NOT p.proisstrict AND NOT p.proleakproof
              AND p.prosecdef OPERATOR(pg_catalog.=) e.definer
              AND p.prokind OPERATOR(pg_catalog.=) 'f'::pg_catalog."char"
              AND p.provolatile OPERATOR(pg_catalog.=) 'v'::pg_catalog."char"
              AND p.proparallel OPERATOR(pg_catalog.=) 'u'::pg_catalog."char"
              AND p.proowner OPERATOR(pg_catalog.=) w.nspowner
              AND NOT EXISTS (
                  SELECT 1 FROM pg_catalog.aclexplode(coalesce(
                      p.proacl, pg_catalog.acldefault('f'::pg_catalog."char", p.proowner)
                  )) AS acl WHERE acl.grantee OPERATOR(pg_catalog.<>) p.proowner
              )
              AND p.prosrc COLLATE pg_catalog."C" OPERATOR(pg_catalog.=) e.body
              AND coalesce(p.proconfig OPERATOR(pg_catalog.=)
                           ARRAY['search_path=""']::pg_catalog.text[], false))::pg_catalog.text]
FROM workspace w
JOIN pg_catalog.pg_proc p ON p.pronamespace OPERATOR(pg_catalog.=) w.oid
JOIN pg_catalog.pg_language l ON l.oid OPERATOR(pg_catalog.=) p.prolang
JOIN expected e ON p.proname OPERATOR(pg_catalog.=) e.name
UNION ALL
SELECT ARRAY['acl', c.relname::pg_catalog.text,
             (c.relowner OPERATOR(pg_catalog.=) w.nspowner AND NOT EXISTS (
    SELECT 1 FROM pg_catalog.aclexplode(c.relacl) AS acl
    WHERE acl.grantee OPERATOR(pg_catalog.<>) c.relowner
    UNION ALL
    SELECT 1 FROM pg_catalog.pg_attribute a
    CROSS JOIN LATERAL pg_catalog.aclexplode(a.attacl) AS acl
    WHERE a.attrelid OPERATOR(pg_catalog.=) c.oid
      AND acl.grantee OPERATOR(pg_catalog.<>) c.relowner
))::pg_catalog.text]
FROM workspace w
JOIN pg_catalog.pg_class c ON c.relnamespace OPERATOR(pg_catalog.=) w.oid
WHERE c.relname OPERATOR(pg_catalog.=) 'item_key_locks'::pg_catalog.name
  AND c.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog."char"
"#;

const MILESTONES_GUARD_FACTS: &str = "SELECT ARRAY['function', p.proname::pg_catalog.text, l.lanname::pg_catalog.text, \
 (p.prorettype OPERATOR(pg_catalog.=) 'pg_catalog.trigger'::pg_catalog.regtype \
  AND p.pronargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2 AND NOT p.proretset \
  AND NOT p.proisstrict AND NOT p.proleakproof AND NOT p.prosecdef \
  AND p.prokind OPERATOR(pg_catalog.=) 'f'::pg_catalog.\"char\" AND p.provolatile OPERATOR(pg_catalog.=) 'v'::pg_catalog.\"char\" \
  AND p.proparallel OPERATOR(pg_catalog.=) 'u'::pg_catalog.\"char\" AND p.proowner OPERATOR(pg_catalog.=) w.nspowner \
  AND NOT EXISTS (SELECT 1 FROM pg_catalog.aclexplode(coalesce(p.proacl, pg_catalog.acldefault('f'::pg_catalog.\"char\", p.proowner))) AS acl WHERE acl.grantee OPERATOR(pg_catalog.<>) p.proowner) \
  AND p.prosrc COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text \
  AND coalesce(p.proconfig OPERATOR(pg_catalog.=) ARRAY['search_path=\"\"']::pg_catalog.text[], false))::pg_catalog.text] \
 FROM pg_catalog.pg_namespace w JOIN pg_catalog.pg_proc p ON p.pronamespace OPERATOR(pg_catalog.=) w.oid \
 JOIN pg_catalog.pg_language l ON l.oid OPERATOR(pg_catalog.=) p.prolang \
 WHERE w.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name AND p.proname OPERATOR(pg_catalog.=) 'guard_milestone'::pg_catalog.name";

const V4_GUARD_FACTS: &str = r#"
SELECT ARRAY['function', p.proname::pg_catalog.text, l.lanname::pg_catalog.text,
             (p.prorettype OPERATOR(pg_catalog.=) 'pg_catalog.trigger'::pg_catalog.regtype
              AND p.pronargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2 AND NOT p.proretset
              AND NOT p.proisstrict AND NOT p.proleakproof AND p.prosecdef
              AND p.prokind OPERATOR(pg_catalog.=) 'f'::pg_catalog."char"
              AND p.provolatile OPERATOR(pg_catalog.=) 'v'::pg_catalog."char"
              AND p.proparallel OPERATOR(pg_catalog.=) 'u'::pg_catalog."char"
              AND p.proowner OPERATOR(pg_catalog.=) n.nspowner
              AND p.proowner OPERATOR(pg_catalog.=) locks.relowner
              AND pg_catalog.has_table_privilege(p.proowner, locks.oid, 'SELECT')
              AND pg_catalog.has_table_privilege(p.proowner, locks.oid, 'INSERT')
              AND pg_catalog.has_table_privilege(p.proowner, locks.oid, 'UPDATE')
              AND pg_catalog.has_table_privilege(p.proowner, boards.oid, 'SELECT')
              AND pg_catalog.has_table_privilege(p.proowner, aliases.oid, 'SELECT')
              AND NOT EXISTS (
                  SELECT 1 FROM pg_catalog.aclexplode(coalesce(
                      p.proacl, pg_catalog.acldefault('f'::pg_catalog."char", p.proowner)
                  )) AS acl WHERE acl.grantee OPERATOR(pg_catalog.<>) p.proowner
              )
              AND p.prosrc COLLATE pg_catalog."C" OPERATOR(pg_catalog.=) $2::pg_catalog.text
              AND coalesce(p.proconfig OPERATOR(pg_catalog.=)
                           ARRAY['search_path=""']::pg_catalog.text[], false))::pg_catalog.text]
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) p.pronamespace
JOIN pg_catalog.pg_language l ON l.oid OPERATOR(pg_catalog.=) p.prolang
JOIN pg_catalog.pg_class locks ON locks.relnamespace OPERATOR(pg_catalog.=) n.oid
  AND locks.relname OPERATOR(pg_catalog.=) 'board_slug_locks'::pg_catalog.name
JOIN pg_catalog.pg_class boards ON boards.relnamespace OPERATOR(pg_catalog.=) n.oid
  AND boards.relname OPERATOR(pg_catalog.=) 'boards'::pg_catalog.name
JOIN pg_catalog.pg_class aliases ON aliases.relnamespace OPERATOR(pg_catalog.=) n.oid
  AND aliases.relname OPERATOR(pg_catalog.=) 'board_aliases'::pg_catalog.name
WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
  AND p.proname OPERATOR(pg_catalog.=) 'guard_board_slug'::pg_catalog.name
UNION ALL
SELECT ARRAY['acl', c.relname::pg_catalog.text, (NOT EXISTS (
    SELECT 1 FROM pg_catalog.aclexplode(c.relacl) AS acl
    WHERE acl.grantee OPERATOR(pg_catalog.<>) c.relowner
    UNION ALL
    SELECT 1 FROM pg_catalog.pg_attribute AS a
    CROSS JOIN LATERAL pg_catalog.aclexplode(a.attacl) AS acl
    WHERE a.attrelid OPERATOR(pg_catalog.=) c.oid
      AND acl.grantee OPERATOR(pg_catalog.<>) c.relowner
))::pg_catalog.text]
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
  AND c.relname OPERATOR(pg_catalog.=) ANY (ARRAY['board_slug_locks', 'migration_lock']::pg_catalog.name[])
  AND c.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog."char"
"#;

/// The expected catalog rows for migration 0001.
const V1_FACTS: &str = r#"
column|agents|1|id|text|true||||pg_catalog.C
column|agents|2|name|text|true||||pg_catalog.C
column|agents|3|token_sha256|bytea|true||||
column|agents|4|kind|text|true||||pg_catalog.C
column|agents|5|display_name|text|false||||pg_catalog.C
column|agents|6|harness|text|false||||pg_catalog.C
column|agents|7|harness_ref|bytea|false||||
column|agents|8|state|text|true||||pg_catalog.C
column|agents|9|created_at|bigint|true||||
column|agents|10|last_seen_at|bigint|false||||
column|agents|11|data|text|true||||pg_catalog.C
column|agents|12|unread_count|bigint|true|(0)::bigint|||
column|agents|13|inbox_seq|bigint|true|(0)::bigint|||
column|agents|14|inbox_tag|bigint|true|(0)::bigint|||
column|agents|15|overflow_item_count|bigint|true|(0)::bigint|||
column|agents|16|parent|text|false||||pg_catalog.C
column|agents|17|expires_at|bigint|false||||
column|events|1|seq|bigint|true||||
column|events|2|tag|bigint|true||||
column|events|3|at|bigint|true||||
column|events|4|board_id|text|false||||pg_catalog.C
column|events|5|item_id|text|false||||pg_catalog.C
column|events|6|actor|text|false||||pg_catalog.C
column|events|7|actor_name|text|true||||pg_catalog.C
column|events|8|kind|text|true||||pg_catalog.C
column|events|9|data|text|true||||pg_catalog.C
column|events|10|project_id|text|false||||pg_catalog.C
column|events|11|from_project_id|text|false||||pg_catalog.C
column|events|12|actor_parent|text|false||||pg_catalog.C
column|events|13|via|text|false||||pg_catalog.C
column|events|14|surface|text|false||||pg_catalog.C
column|events|15|redacted|bigint|true|(0)::bigint|||
column|inbox_events|1|recipient|text|true||||pg_catalog.C
column|inbox_events|2|seq|bigint|true||||
column|inbox_events|3|tag|bigint|true||||
column|inbox_events|4|at|bigint|true||||
column|inbox_events|5|kind|text|true||||pg_catalog.C
column|inbox_events|6|data|text|true||||pg_catalog.C
column|messages|1|seq|bigint|true||a||
column|messages|2|id|text|true||||pg_catalog.C
column|messages|3|recipient|text|true||||pg_catalog.C
column|messages|4|sender|text|false||||pg_catalog.C
column|messages|5|thread|text|false||||pg_catalog.C
column|messages|6|subject|text|false||||pg_catalog.C
column|messages|7|body|text|true||||pg_catalog.C
column|messages|8|comment|text|false||||pg_catalog.C
column|messages|9|event_seq|bigint|false||||
column|messages|10|instruction_version|bigint|false||||
column|messages|11|kind|text|true||||pg_catalog.C
column|messages|12|topic|text|false||||pg_catalog.C
column|messages|13|board|text|false||||pg_catalog.C
column|messages|14|item|text|false||||pg_catalog.C
column|messages|15|created_at|bigint|true||||
column|messages|16|read_at|bigint|false||||
column|messages|17|data|text|true||||pg_catalog.C
column|messages|18|inbox_seq|bigint|true|(0)::bigint|||
column|meta|1|key|text|true||||pg_catalog.C
column|meta|2|value|text|true||||pg_catalog.C
constraint|agents|agents_parent_fkey|f|{16}|true|false|false||agents|true|{1}|a|a|s
constraint|agents|agents_pkey|p|{1}|true|false|false|||||||
constraint|agents|agents_token_sha256_check|c|{3}|true|false|false|(octet_length(token_sha256) = 32)||||||
constraint|agents|agents_token_sha256_key|u|{3}|true|false|false|||||||
constraint|events|events_actor_fkey|f|{6}|true|false|false||agents|true|{1}|a|a|s
constraint|events|events_actor_parent_fkey|f|{12}|true|false|false||agents|true|{1}|a|a|s
constraint|events|events_pkey|p|{1}|true|false|false|||||||
constraint|events|events_redacted_check|c|{15}|true|false|false|(redacted = ANY (ARRAY[(0)::bigint, (1)::bigint]))||||||
constraint|events|events_surface_check|c|{14}|true|false|false|((surface IS NULL) OR (surface = ANY (ARRAY['cli'::text, 'web'::text, 'mcp'::text, 'hook'::text, 'api'::text])))||||||
constraint|events|events_via_check|c|{13}|true|false|false|((via IS NULL) OR (via = 'local_admin'::text))||||||
constraint|inbox_events|inbox_events_pkey|p|{1,2}|true|false|false|||||||
constraint|inbox_events|inbox_events_recipient_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|messages|messages_id_key|u|{2}|true|false|false|||||||
constraint|messages|messages_pkey|p|{1}|true|false|false|||||||
constraint|messages|messages_recipient_fkey|f|{3}|true|false|false||agents|true|{1}|a|a|s
constraint|meta|meta_pkey|p|{1}|true|false|false|||||||
fk_triggers|agents|agents_parent_fkey|4|true
fk_triggers|events|events_actor_fkey|4|true
fk_triggers|events|events_actor_parent_fkey|4|true
fk_triggers|inbox_events|inbox_events_recipient_fkey|4|true
fk_triggers|messages|messages_recipient_fkey|4|true
index|agents|agents_expiry_due|btree|false|false|true|17 1|2 0||((state = 'active'::text) AND (expires_at IS NOT NULL))
index|agents|agents_last_seen|btree|false|false|true|10|2||
index|agents|agents_name_nocase|btree|true|false|true|0|2|lower((name COLLATE "C"))|
index|agents|agents_parent_name|btree|false|false|true|16 0 1|2 2 0|lower((name COLLATE "C"))|
index|agents|agents_pkey|btree|true|true|true|1|0||
index|agents|agents_token_sha256_key|btree|true|false|true|3|0||
index|events|events_board|btree|false|false|true|4 1|2 0||
index|events|events_from_project|btree|false|false|true|11 1|2 0||
index|events|events_item|btree|false|false|true|5 1|2 0||
index|events|events_pkey|btree|true|true|true|1|0||
index|events|events_project|btree|false|false|true|10 1|2 0||
index|inbox_events|inbox_events_message_item|btree|false|false|true|0|2|((data)::jsonb #>> '{data,message,ref,item}'::text[])|(kind = 'message_received'::text)
index|inbox_events|inbox_events_pkey|btree|true|true|true|1 2|0 0||
index|inbox_events|inbox_events_retention|btree|false|false|true|4|0||
index|messages|messages_board|btree|false|false|true|3 13 15 2|0 2 3 3||
index|messages|messages_comment|btree|false|false|true|8|2||(comment IS NOT NULL)
index|messages|messages_digest|btree|true|false|true|3|0||((topic = 'overflow'::text) AND (read_at IS NULL))
index|messages|messages_hook|btree|false|false|true|3 18|0 0||(read_at IS NULL)
index|messages|messages_id_key|btree|true|false|true|2|0||
index|messages|messages_pkey|btree|true|true|true|1|0||
index|messages|messages_read_retention|btree|false|false|true|16|2||(read_at IS NOT NULL)
index|messages|messages_recipient_time|btree|false|false|true|3 15 2|0 3 3||
index|messages|messages_revision|btree|false|false|true|13 10|2 2||(instruction_version IS NOT NULL)
index|messages|messages_sender|btree|false|false|true|3 4 15 2|0 2 3 3||
index|messages|messages_topic|btree|false|false|true|3 12 15 2|0 2 3 3||
index|messages|messages_unread|btree|false|false|true|3 15 2|0 3 3||(read_at IS NULL)
index|meta|meta_pkey|btree|true|true|true|1|0||
index key|agents|agents_expiry_due|2|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_expiry_due|1||pg_catalog|int8_ops
index key|agents|agents_last_seen|1||pg_catalog|int8_ops
index key|agents|agents_name_nocase|1|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_parent_name|2|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_parent_name|1|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_parent_name|3|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|agents|agents_token_sha256_key|1||pg_catalog|bytea_ops
index key|events|events_board|1|pg_catalog.C|pg_catalog|text_ops
index key|events|events_board|2||pg_catalog|int8_ops
index key|events|events_from_project|1|pg_catalog.C|pg_catalog|text_ops
index key|events|events_from_project|2||pg_catalog|int8_ops
index key|events|events_item|1|pg_catalog.C|pg_catalog|text_ops
index key|events|events_item|2||pg_catalog|int8_ops
index key|events|events_pkey|1||pg_catalog|int8_ops
index key|events|events_project|1|pg_catalog.C|pg_catalog|text_ops
index key|events|events_project|2||pg_catalog|int8_ops
index key|inbox_events|inbox_events_message_item|1|pg_catalog.C|pg_catalog|text_ops
index key|inbox_events|inbox_events_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|inbox_events|inbox_events_pkey|2||pg_catalog|int8_ops
index key|inbox_events|inbox_events_retention|1||pg_catalog|int8_ops
index key|messages|messages_board|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_board|2|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_board|3||pg_catalog|int8_ops
index key|messages|messages_board|4|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_comment|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_digest|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_hook|2||pg_catalog|int8_ops
index key|messages|messages_hook|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_id_key|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_pkey|1||pg_catalog|int8_ops
index key|messages|messages_read_retention|1||pg_catalog|int8_ops
index key|messages|messages_recipient_time|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_recipient_time|2||pg_catalog|int8_ops
index key|messages|messages_recipient_time|3|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_revision|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_revision|2||pg_catalog|int8_ops
index key|messages|messages_sender|2|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_sender|4|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_sender|3||pg_catalog|int8_ops
index key|messages|messages_sender|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_topic|4|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_topic|3||pg_catalog|int8_ops
index key|messages|messages_topic|2|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_topic|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_unread|2||pg_catalog|int8_ops
index key|messages|messages_unread|1|pg_catalog.C|pg_catalog|text_ops
index key|messages|messages_unread|3|pg_catalog.C|pg_catalog|text_ops
index key|meta|meta_pkey|1|pg_catalog.C|pg_catalog|text_ops
sequence|messages|seq|1|1|1|9223372036854775807|1|false
table|agents|r|p|false|false
table|events|r|p|false|false
table|inbox_events|r|p|false|false
table|messages|r|p|false|false
table|meta|r|p|false|false
"#;

/// The catalog rows that migration 0002 adds to [`V1_FACTS`].
const V2_FACTS: &str = "
column|deliveries|1|seq|bigint|true||a||
column|deliveries|2|channel_id|text|true||||pg_catalog.C
column|deliveries|3|message_id|text|true||||pg_catalog.C
column|deliveries|4|state|text|true|'pending'::text|||pg_catalog.C
column|deliveries|5|created_at|bigint|true||||
column|deliveries|6|next_at|bigint|true||||
column|deliveries|7|batch_key|text|false||||pg_catalog.C
column|deliveries|8|batch_data|text|false||||pg_catalog.C
column|deliveries|9|attempt|bigint|true|(0)::bigint|||
column|deliveries|10|started_at|bigint|false||||
column|deliveries|11|finished_at|bigint|false||||
column|deliveries|12|failing_ms|bigint|true|(0)::bigint|||
column|deliveries|13|interval_at|bigint|false||||
column|deliveries|14|waits|bigint|true|(0)::bigint|||
column|deliveries|15|lane|text|true|'immediate'::text|||pg_catalog.C
column|delivery_channels|1|id|text|true||||pg_catalog.C
column|delivery_channels|2|agent|text|true||||pg_catalog.C
column|delivery_channels|3|active|bigint|true|(1)::bigint|||
column|delivery_channels|4|state|text|true|'ok'::text|||pg_catalog.C
column|delivery_channels|5|consecutive_dead|bigint|true|(0)::bigint|||
column|delivery_channels|6|data|text|true||||pg_catalog.C
column|delivery_channels|7|next_probe_at|bigint|false||||
column|delivery_channels|8|pending_session|text|false||||pg_catalog.C
column|delivery_channels|9|repoint_refused|text|false||||pg_catalog.C
column|hook_cursors|1|agent|text|true||||pg_catalog.C
column|hook_cursors|2|session|text|true||||pg_catalog.C
column|hook_cursors|3|seq|bigint|true|(0)::bigint|||
column|idempotency|1|agent|text|true||||pg_catalog.C
column|idempotency|2|key|text|true||||pg_catalog.C
column|idempotency|3|method|text|true||||pg_catalog.C
column|idempotency|4|fingerprint|text|true||||pg_catalog.C
column|idempotency|5|result|text|true||||pg_catalog.C
column|idempotency|6|cursor|text|true||||pg_catalog.C
column|idempotency|7|created_at|bigint|true||||
column|idempotency|8|inbox_cursor|text|false||||pg_catalog.C
column|inbox_overflow_items|1|recipient|text|true||||pg_catalog.C
column|inbox_overflow_items|2|item|text|true||||pg_catalog.C
column|inbox_overflow_items|3|board_slug|text|true||||pg_catalog.C
column|inbox_overflow_items|4|number|bigint|true||||
column|inbox_overflow_items|5|count|bigint|true||||
column|inbox_overflow_topics|1|recipient|text|true||||pg_catalog.C
column|inbox_overflow_topics|2|topic|text|true||||pg_catalog.C
column|inbox_overflow_topics|3|count|bigint|true||||
column|settings|1|key|text|true||||pg_catalog.C
column|settings|2|value|text|true||||pg_catalog.C
constraint|deliveries|deliveries_channel_id_fkey|f|{2}|true|false|false||delivery_channels|true|{1}|a|a|s
constraint|deliveries|deliveries_channel_id_message_id_key|u|{2,3}|true|false|false|||||||
constraint|deliveries|deliveries_lane_check|c|{15}|true|false|false|(lane = ANY (ARRAY['immediate'::text, 'digest'::text]))||||||
constraint|deliveries|deliveries_pkey|p|{1}|true|false|false|||||||
constraint|delivery_channels|delivery_channels_agent_fkey|f|{2}|true|false|false||agents|true|{1}|a|a|s
constraint|delivery_channels|delivery_channels_pkey|p|{1}|true|false|false|||||||
constraint|hook_cursors|hook_cursors_agent_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|hook_cursors|hook_cursors_pkey|p|{1,2}|true|false|false|||||||
constraint|idempotency|idempotency_agent_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|idempotency|idempotency_pkey|p|{1,2}|true|false|false|||||||
constraint|inbox_overflow_items|inbox_overflow_items_pkey|p|{1,2}|true|false|false|||||||
constraint|inbox_overflow_items|inbox_overflow_items_recipient_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|inbox_overflow_topics|inbox_overflow_topics_pkey|p|{1,2}|true|false|false|||||||
constraint|inbox_overflow_topics|inbox_overflow_topics_recipient_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|settings|settings_pkey|p|{1}|true|false|false|||||||
fk_triggers|deliveries|deliveries_channel_id_fkey|4|true
fk_triggers|delivery_channels|delivery_channels_agent_fkey|4|true
fk_triggers|hook_cursors|hook_cursors_agent_fkey|4|true
fk_triggers|idempotency|idempotency_agent_fkey|4|true
fk_triggers|inbox_overflow_items|inbox_overflow_items_recipient_fkey|4|true
fk_triggers|inbox_overflow_topics|inbox_overflow_topics_recipient_fkey|4|true
index|deliveries|deliveries_batch|btree|false|false|true|7 4|2 0||
index|deliveries|deliveries_batch_data|btree|false|false|true|1|0||(batch_data IS NOT NULL)
index|deliveries|deliveries_channel_id_message_id_key|btree|true|false|true|2 3|0 0||
index|deliveries|deliveries_channel_order|btree|false|false|true|2 4 1|0 0 0||
index|deliveries|deliveries_due|btree|false|false|true|4 6 1|0 0 0||
index|deliveries|deliveries_lease|btree|false|false|true|10|2||(state = 'in_flight'::text)
index|deliveries|deliveries_live_head_lane|btree|false|false|true|2 15 1|0 0 0||(state = ANY (ARRAY['pending'::text, 'retrying'::text, 'in_flight'::text]))
index|deliveries|deliveries_message|btree|false|false|true|3 4|0 0||
index|deliveries|deliveries_pkey|btree|true|true|true|1|0||
index|deliveries|deliveries_retention|btree|false|false|true|4 11|0 2||
index|delivery_channels|delivery_channels_agent|btree|false|false|true|2 3 1|0 0 0||
index|delivery_channels|delivery_channels_pkey|btree|true|true|true|1|0||
index|delivery_channels|delivery_channels_probe_due|btree|false|false|true|7|2||((state = 'degraded'::text) AND (active = (1)::bigint))
index|delivery_channels|delivery_channels_ready|btree|false|false|true|3 4 1|0 0 0||
index|hook_cursors|hook_cursors_pkey|btree|true|true|true|1 2|0 0||
index|idempotency|idempotency_age|btree|false|false|true|7|0||
index|idempotency|idempotency_method|btree|false|false|true|3|0||
index|idempotency|idempotency_pkey|btree|true|true|true|1 2|0 0||
index|inbox_overflow_items|inbox_overflow_items_pkey|btree|true|true|true|1 2|0 0||
index|inbox_overflow_items|inbox_overflow_top|btree|false|false|true|1 5 2|0 3 0||
index|inbox_overflow_topics|inbox_overflow_topics_pkey|btree|true|true|true|1 2|0 0||
index|settings|settings_pkey|btree|true|true|true|1|0||
index key|deliveries|deliveries_batch|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_batch|2|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_batch_data|1||pg_catalog|int8_ops
index key|deliveries|deliveries_channel_id_message_id_key|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_channel_id_message_id_key|2|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_channel_order|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_channel_order|2|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_channel_order|3||pg_catalog|int8_ops
index key|deliveries|deliveries_due|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_due|2||pg_catalog|int8_ops
index key|deliveries|deliveries_due|3||pg_catalog|int8_ops
index key|deliveries|deliveries_lease|1||pg_catalog|int8_ops
index key|deliveries|deliveries_live_head_lane|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_live_head_lane|2|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_live_head_lane|3||pg_catalog|int8_ops
index key|deliveries|deliveries_message|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_message|2|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_pkey|1||pg_catalog|int8_ops
index key|deliveries|deliveries_retention|1|pg_catalog.C|pg_catalog|text_ops
index key|deliveries|deliveries_retention|2||pg_catalog|int8_ops
index key|delivery_channels|delivery_channels_agent|1|pg_catalog.C|pg_catalog|text_ops
index key|delivery_channels|delivery_channels_agent|2||pg_catalog|int8_ops
index key|delivery_channels|delivery_channels_agent|3|pg_catalog.C|pg_catalog|text_ops
index key|delivery_channels|delivery_channels_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|delivery_channels|delivery_channels_probe_due|1||pg_catalog|int8_ops
index key|delivery_channels|delivery_channels_ready|1||pg_catalog|int8_ops
index key|delivery_channels|delivery_channels_ready|2|pg_catalog.C|pg_catalog|text_ops
index key|delivery_channels|delivery_channels_ready|3|pg_catalog.C|pg_catalog|text_ops
index key|hook_cursors|hook_cursors_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|hook_cursors|hook_cursors_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|idempotency|idempotency_age|1||pg_catalog|int8_ops
index key|idempotency|idempotency_method|1|pg_catalog.C|pg_catalog|text_ops
index key|idempotency|idempotency_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|idempotency|idempotency_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_items|inbox_overflow_items_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_items|inbox_overflow_items_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_items|inbox_overflow_top|1|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_items|inbox_overflow_top|2||pg_catalog|int8_ops
index key|inbox_overflow_items|inbox_overflow_top|3|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_topics|inbox_overflow_topics_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|inbox_overflow_topics|inbox_overflow_topics_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|settings|settings_pkey|1|pg_catalog.C|pg_catalog|text_ops
sequence|deliveries|seq|1|1|1|9223372036854775807|1|false
table|deliveries|r|p|false|false
table|delivery_channels|r|p|false|false
table|hook_cursors|r|p|false|false
table|idempotency|r|p|false|false
table|inbox_overflow_items|r|p|false|false
table|inbox_overflow_topics|r|p|false|false
table|settings|r|p|false|false
";

/// The catalog rows that migration 0003 adds to the earlier versions.
const V3_FACTS: &str = r#"
column|board_aliases|1|slug|text|true||||pg_catalog.C
column|board_aliases|2|board_id|text|true||||pg_catalog.C
column|board_members|1|board_id|text|true||||pg_catalog.C
column|board_members|2|agent_id|text|true||||pg_catalog.C
column|board_members|3|joined_at|bigint|true||||
column|board_members|4|role|text|true|'member'::text|||pg_catalog.C
column|board_watches|1|board_id|text|true||||pg_catalog.C
column|board_watches|2|agent_id|text|true||||pg_catalog.C
column|board_watches|3|level|text|true||||pg_catalog.C
column|boards|1|id|text|true||||pg_catalog.C
column|boards|2|slug|text|true||||pg_catalog.C
column|boards|3|name|text|true||||pg_catalog.C
column|boards|4|description|text|true||||pg_catalog.C
column|boards|5|instructions|text|true||||pg_catalog.C
column|boards|6|instructions_version|bigint|true||||
column|boards|7|version|bigint|true||||
column|boards|8|created_by|text|true||||pg_catalog.C
column|boards|9|created_at|bigint|true||||
column|boards|10|updated_at|bigint|true||||
column|boards|11|next_number|bigint|true|(1)::bigint|||
column|boards|12|data|text|true||||pg_catalog.C
column|boards|13|attachment_bytes|bigint|true|(0)::bigint|||
column|instruction_revisions|1|board|text|true||||pg_catalog.C
column|instruction_revisions|2|version|bigint|true||||
column|instruction_revisions|3|text|text|true||||pg_catalog.C
column|instruction_revisions|4|created_at|bigint|true||||
column|instruction_revisions|5|created_by|text|true||||pg_catalog.C
column|labels|1|id|text|true||||pg_catalog.C
column|labels|2|board_id|text|true||||pg_catalog.C
column|labels|3|name|text|true||||pg_catalog.C
column|labels|4|name_fold|text|true||||pg_catalog.C
column|labels|5|color|text|false||||pg_catalog.C
column|labels|6|description|text|false||||pg_catalog.C
column|labels|7|group_id|text|false||||pg_catalog.C
column|labels|8|applies_to|text|true||||pg_catalog.C
column|labels|9|version|bigint|true||||
column|labels|10|created_by|text|true||||pg_catalog.C
column|labels|11|created_at|bigint|true||||
column|labels|12|updated_at|bigint|true||||
column|labels|13|data|text|true||||pg_catalog.C
column|statuses|1|id|text|true||||pg_catalog.C
column|statuses|2|board_id|text|true||||pg_catalog.C
column|statuses|3|kind|text|true||||pg_catalog.C
column|statuses|4|name|text|true||||pg_catalog.C
column|statuses|5|category|text|true||||pg_catalog.C
column|statuses|6|position|bigint|true||||
column|statuses|7|color|text|false||||pg_catalog.C
column|statuses|8|data|text|true||||pg_catalog.C
column|statuses|9|role|text|false||||pg_catalog.C
constraint|board_aliases|board_aliases_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|c|s
constraint|board_aliases|board_aliases_pkey|p|{1}|true|false|false|||||||
constraint|board_members|board_members_agent_id_fkey|f|{2}|true|false|false||agents|true|{1}|a|a|s
constraint|board_members|board_members_board_id_fkey|f|{1}|true|false|false||boards|true|{1}|a|c|s
constraint|board_members|board_members_pkey|p|{1,2}|true|false|false|||||||
constraint|board_members|board_members_role_check|c|{4}|true|false|false|(role = ANY (ARRAY['admin'::text, 'member'::text]))||||||
constraint|board_watches|board_watches_board_id_agent_id_fkey|f|{1,2}|true|false|false||board_members|true|{1,2}|a|c|s
constraint|board_watches|board_watches_level_check|c|{3}|true|false|false|(level = ANY (ARRAY['new'::text, 'all'::text, 'none'::text]))||||||
constraint|board_watches|board_watches_pkey|p|{1,2}|true|false|false|||||||
constraint|boards|boards_attachment_bytes_check|c|{13}|true|false|false|(attachment_bytes >= (0)::bigint)||||||
constraint|boards|boards_created_by_fkey|f|{8}|true|false|false||agents|true|{1}|a|a|s
constraint|boards|boards_pkey|p|{1}|true|false|false|||||||
constraint|instruction_revisions|instruction_revisions_created_by_fkey|f|{5}|true|false|false||agents|true|{1}|a|a|s
constraint|instruction_revisions|instruction_revisions_pkey|p|{1,2}|true|false|false|||||||
constraint|labels|labels_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|c|s
constraint|labels|labels_board_id_name_fold_key|u|{2,4}|true|false|false|||||||
constraint|labels|labels_created_by_fkey|f|{10}|true|false|false||agents|true|{1}|a|a|s
constraint|labels|labels_group_id_fkey|f|{7}|true|false|false||labels|true|{1}|a|n|s
constraint|labels|labels_pkey|p|{1}|true|false|false|||||||
constraint|statuses|statuses_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|c|s
constraint|statuses|statuses_kind_check|c|{3}|true|false|false|(kind = ANY (ARRAY['task'::text, 'project'::text]))||||||
constraint|statuses|statuses_pkey|p|{1}|true|false|false|||||||
fk_triggers|board_aliases|board_aliases_board_id_fkey|4|true
fk_triggers|board_members|board_members_agent_id_fkey|4|true
fk_triggers|board_members|board_members_board_id_fkey|4|true
fk_triggers|board_watches|board_watches_board_id_agent_id_fkey|4|true
fk_triggers|boards|boards_created_by_fkey|4|true
fk_triggers|instruction_revisions|instruction_revisions_created_by_fkey|4|true
fk_triggers|labels|labels_board_id_fkey|4|true
fk_triggers|labels|labels_created_by_fkey|4|true
fk_triggers|labels|labels_group_id_fkey|4|true
fk_triggers|statuses|statuses_board_id_fkey|4|true
index|board_aliases|board_aliases_board|btree|false|false|true|2|0||
index|board_aliases|board_aliases_pkey|btree|true|true|true|1|0||
index|board_aliases|board_aliases_slug_nocase|btree|true|false|true|0|2|lower((slug COLLATE "C"))|
index|board_members|board_members_agent|btree|false|false|true|2 1|0 0||
index|board_members|board_members_pkey|btree|true|true|true|1 2|0 0||
index|board_watches|board_watches_agent_board|btree|false|false|true|2 1|0 0||
index|board_watches|board_watches_board_level_agent|btree|false|false|true|1 3 2|0 0 0||
index|board_watches|board_watches_pkey|btree|true|true|true|1 2|0 0||
index|boards|boards_pkey|btree|true|true|true|1|0||
index|boards|boards_slug_nocase|btree|true|false|true|0|2|lower((slug COLLATE "C"))|
index|boards|boards_slug_order|btree|false|false|true|2|0||
index|instruction_revisions|instruction_revisions_pkey|btree|true|true|true|1 2|0 0||
index|labels|labels_board_id_name_fold_key|btree|true|false|true|2 4|0 0||
index|labels|labels_group|btree|false|false|true|7|2||
index|labels|labels_pkey|btree|true|true|true|1|0||
index|statuses|statuses_category|btree|false|false|true|5 1|0 0||
index|statuses|statuses_duplicate_role|btree|true|false|true|2 3|0 0||(role = 'duplicate'::text)
index|statuses|statuses_name_nocase|btree|true|false|true|2 3 0|0 0 2|lower((name COLLATE "C"))|
index|statuses|statuses_order|btree|false|false|true|2 3 6 1|0 0 0 0||
index|statuses|statuses_pkey|btree|true|true|true|1|0||
index key|board_aliases|board_aliases_board|1|pg_catalog.C|pg_catalog|text_ops
index key|board_aliases|board_aliases_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|board_aliases|board_aliases_slug_nocase|1|pg_catalog.C|pg_catalog|text_ops
index key|board_members|board_members_agent|1|pg_catalog.C|pg_catalog|text_ops
index key|board_members|board_members_agent|2|pg_catalog.C|pg_catalog|text_ops
index key|board_members|board_members_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|board_members|board_members_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_agent_board|1|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_agent_board|2|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_board_level_agent|1|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_board_level_agent|2|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_board_level_agent|3|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|board_watches|board_watches_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|boards|boards_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|boards|boards_slug_nocase|1|pg_catalog.C|pg_catalog|text_ops
index key|boards|boards_slug_order|1|pg_catalog.C|pg_catalog|text_ops
index key|instruction_revisions|instruction_revisions_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|instruction_revisions|instruction_revisions_pkey|2||pg_catalog|int8_ops
index key|labels|labels_board_id_name_fold_key|1|pg_catalog.C|pg_catalog|text_ops
index key|labels|labels_board_id_name_fold_key|2|pg_catalog.C|pg_catalog|text_ops
index key|labels|labels_group|1|pg_catalog.C|pg_catalog|text_ops
index key|labels|labels_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_category|1|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_category|2|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_duplicate_role|1|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_duplicate_role|2|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_name_nocase|1|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_name_nocase|2|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_name_nocase|3|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_order|1|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_order|2|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_order|3||pg_catalog|int8_ops
index key|statuses|statuses_order|4|pg_catalog.C|pg_catalog|text_ops
index key|statuses|statuses_pkey|1|pg_catalog.C|pg_catalog|text_ops
table|board_aliases|r|p|false|false
table|board_members|r|p|false|false
table|board_watches|r|p|false|false
table|boards|r|p|false|false
table|instruction_revisions|r|p|false|false
table|labels|r|p|false|false
table|statuses|r|p|false|false
"#;

/// The additional catalog rows for migration 0004.
const V4_FACTS: &str = "
acl|board_slug_locks|true
acl|migration_lock|true
column|board_slug_locks|1|slug|text|true||||pg_catalog.C
constraint|board_slug_locks|board_slug_locks_pkey|p|{1}|true|false|false|||||||
function|guard_board_slug|plpgsql|true
index|board_slug_locks|board_slug_locks_pkey|btree|true|true|true|1|0||
index key|board_slug_locks|board_slug_locks_pkey|1|pg_catalog.C|pg_catalog|text_ops
table|board_slug_locks|r|p|false|false
trigger|board_aliases|board_aliases_not_current_slug_insert|7||O|guard_board_slug|true|true
trigger|board_aliases|board_aliases_not_current_slug_update|19|1 2|O|guard_board_slug|true|true
trigger|boards|boards_slug_not_alias_insert|7||O|guard_board_slug|true|true
trigger|boards|boards_slug_not_alias_update|19|2|O|guard_board_slug|true|true
";

/// The additional expected catalog rows for migration 0005.
const V5_FACTS: &str = r#"
column|attachments|1|id|text|true||||pg_catalog.C
column|attachments|10|uploader|text|true||||pg_catalog.C
column|attachments|11|uploader_name|text|true||||pg_catalog.C
column|attachments|12|created_at|bigint|true||||
column|attachments|2|board_id|text|true||||pg_catalog.C
column|attachments|3|item_id|text|true||||pg_catalog.C
column|attachments|4|comment_id|text|false||||pg_catalog.C
column|attachments|5|blob_key|text|true||||pg_catalog.C
column|attachments|6|name|text|true||||pg_catalog.C
column|attachments|7|size|bigint|true||||
column|attachments|8|content_type|text|true||||pg_catalog.C
column|attachments|9|sha256|text|true||||pg_catalog.C
column|blob_erasure_sources|1|key|text|true||||pg_catalog.C
column|blob_erasure_sources|2|comment_id|text|true||||pg_catalog.C
column|blob_erasures|1|key|text|true||||pg_catalog.C
column|blob_erasures|2|at|bigint|true||||
column|blob_erasures|3|generation|numeric|true||||
column|blob_states|1|key|text|true||||pg_catalog.C
column|blob_states|2|generation|numeric|false||||
column|comment_reaction_notices|1|comment_id|text|true||||pg_catalog.C
column|comment_reaction_notices|2|agent|text|true||||pg_catalog.C
column|comment_reaction_notices|3|name|text|true||||pg_catalog.C
column|comment_reactions|1|item|text|true||||pg_catalog.C
column|comment_reactions|2|comment_id|text|false||||pg_catalog.C
column|comment_reactions|3|agent|text|true||||pg_catalog.C
column|comment_reactions|4|name|text|true||||pg_catalog.C
column|comment_reactions|5|at|bigint|true||||
column|comment_revisions|1|comment_id|text|true||||pg_catalog.C
column|comment_revisions|2|revision|bigint|true||||
column|comment_revisions|3|body|text|true||||pg_catalog.C
column|comment_revisions|4|mentions|text|true|'[]'::text|||pg_catalog.C
column|comment_revisions|5|editor|text|true||||pg_catalog.C
column|comment_revisions|6|at|bigint|true||||
column|comment_thread_participants|1|root_id|text|true||||pg_catalog.C
column|comment_thread_participants|2|agent_id|text|true||||pg_catalog.C
column|comments|1|id|text|true||||pg_catalog.C
column|comments|10|resolved_by_comment|text|false||||pg_catalog.C
column|comments|11|revision|bigint|true|(0)::bigint|||
column|comments|12|edited_at|bigint|false||||
column|comments|13|edited_by|text|false||||pg_catalog.C
column|comments|14|deleted_at|bigint|false||||
column|comments|15|deleted_by|text|false||||pg_catalog.C
column|comments|2|item_id|text|true||||pg_catalog.C
column|comments|3|created_at|bigint|true||||
column|comments|4|author|text|true||||pg_catalog.C
column|comments|5|author_name|text|true||||pg_catalog.C
column|comments|6|data|text|true||||pg_catalog.C
column|comments|7|reply_to|text|false||||pg_catalog.C
column|comments|8|resolved_at|bigint|false||||
column|comments|9|resolved_by|text|false||||pg_catalog.C
column|item_aliases|1|board_id|text|true||||pg_catalog.C
column|item_aliases|2|number|bigint|true||||
column|item_aliases|3|item_id|text|true||||pg_catalog.C
column|item_description_revisions|1|item|text|true||||pg_catalog.C
column|item_description_revisions|2|revision|bigint|true||||
column|item_description_revisions|3|text|text|true||||pg_catalog.C
column|item_description_revisions|4|author|text|false||||pg_catalog.C
column|item_description_revisions|5|at|bigint|true||||
column|item_fields|1|item|text|true||||pg_catalog.C
column|item_fields|2|key|text|true||||pg_catalog.C
column|item_fields|3|value|text|true||||pg_catalog.C
column|item_key_aliases|1|board_id|text|true||||pg_catalog.C
column|item_key_aliases|2|key|text|true||||pg_catalog.C
column|item_key_aliases|3|item_id|text|true||||pg_catalog.C
column|item_key_locks|1|board_id|text|true||||pg_catalog.C
column|item_key_locks|2|key|text|true||||pg_catalog.C
column|item_labels|1|item_id|text|true||||pg_catalog.C
column|item_labels|2|label_id|text|true||||pg_catalog.C
column|item_links|1|item_id|text|true||||pg_catalog.C
column|item_links|2|position|bigint|true||||
column|item_links|3|data|text|true||||pg_catalog.C
column|item_links|4|kind|text|false||||pg_catalog.C
column|item_links|5|target|text|false||||pg_catalog.C
column|item_pull_requests|1|item|text|true||||pg_catalog.C
column|item_pull_requests|2|owner|text|true||||pg_catalog.C
column|item_pull_requests|3|repo|text|true||||pg_catalog.C
column|item_pull_requests|4|number|bigint|true||||
column|item_relations|1|kind|text|true||||pg_catalog.C
column|item_relations|2|a|text|true||||pg_catalog.C
column|item_relations|3|b|text|true||||pg_catalog.C
column|item_relations|4|data|text|true|'{}'::text|||pg_catalog.C
column|item_relations|5|created_by|text|true||||pg_catalog.C
column|item_relations|6|created_at|bigint|true||||
column|item_subscribers|1|item|text|true||||pg_catalog.C
column|item_subscribers|2|agent|text|true||||pg_catalog.C
column|item_subscribers|3|level|text|true|'status'::text|||pg_catalog.C
column|items|1|id|text|true||||pg_catalog.C
column|items|10|owner|text|false||||pg_catalog.C
column|items|11|priority|bigint|true||||
column|items|12|rank|text|true||||pg_catalog.C
column|items|13|project_id|text|false||||pg_catalog.C
column|items|14|parent_id|text|false||||pg_catalog.C
column|items|15|version|bigint|true||||
column|items|16|comment_count|bigint|true||||
column|items|17|child_count|bigint|false||||
column|items|18|task_count|bigint|false||||
column|items|19|open_task_count|bigint|false||||
column|items|2|board_id|text|true||||pg_catalog.C
column|items|20|created_by|text|true||||pg_catalog.C
column|items|21|created_by_name|text|true||||pg_catalog.C
column|items|22|created_at|bigint|true||||
column|items|23|updated_at|bigint|true||||
column|items|24|status_changed_at|bigint|true||||
column|items|25|claimed_at|bigint|false||||
column|items|26|completed_at|bigint|false||||
column|items|27|card|text|true||||pg_catalog.C
column|items|28|data|text|true||||pg_catalog.C
column|items|29|open_deps|bigint|true|(0)::bigint|||
column|items|3|kind|text|true||||pg_catalog.C
column|items|30|dep_count|bigint|true|(0)::bigint|||
column|items|31|owner_active_at|bigint|false||||
column|items|32|waiting_on|text|false||||pg_catalog.C
column|items|33|waiting_by|text|false||||pg_catalog.C
column|items|34|waiting_question|text|false||||pg_catalog.C
column|items|35|waiting_since|bigint|false||||
column|items|36|attachment_count|bigint|true|(0)::bigint|||
column|items|37|open_child_count|bigint|false||||
column|items|38|estimate|bigint|false||||
column|items|39|due|text|false||||pg_catalog.C
column|items|4|status_id|text|true||||pg_catalog.C
column|items|5|number|bigint|true||||
column|items|6|key|text|false||||pg_catalog.C
column|items|7|key_fingerprint|text|false||||pg_catalog.C
column|items|8|title|text|true||||pg_catalog.C
column|items|9|description|text|true||||pg_catalog.C
column|mention_events|1|seq|bigint|true||||
column|mention_events|2|item|text|true||||pg_catalog.C
column|mention_events|3|actor|text|false||||pg_catalog.C
column|mention_events|4|at|bigint|true||||
column|mention_events|5|notice_agents|text|true|'[]'::text|||pg_catalog.C
column|mention_sources|1|item|text|true||||pg_catalog.C
column|mention_sources|2|source_kind|text|true||||pg_catalog.C
column|mention_sources|3|saved_by|text|false||||pg_catalog.C
column|mention_sources|4|saved_at|bigint|true||||
column|mentions|1|item|text|true||||pg_catalog.C
column|mentions|2|source_kind|text|true||||pg_catalog.C
column|mentions|3|source_id|text|true||||pg_catalog.C
column|mentions|4|start|bigint|true||||
column|mentions|5|len|bigint|true||||
column|mentions|6|agent|text|true||||pg_catalog.C
column|mentions|7|created_at|bigint|true||||
column|task_deps|1|task|text|true||||pg_catalog.C
column|task_deps|2|depends_on|text|true||||pg_catalog.C
column|wiki_pages|1|id|text|true||||pg_catalog.C
column|wiki_pages|2|board_id|text|true||||pg_catalog.C
column|wiki_pages|3|path|text|true||||pg_catalog.C
column|wiki_pages|4|revision|bigint|true||||
column|wiki_pages|5|markdown|bytea|true||||
column|wiki_revisions|1|page_id|text|true||||pg_catalog.C
column|wiki_revisions|2|revision|bigint|true||||
column|wiki_revisions|3|markdown|bytea|true||||
column|wiki_vault_usage|1|board_id|text|true||||pg_catalog.C
column|wiki_vault_usage|2|markdown_bytes|bigint|true||||
constraint|attachments|attachments_blob_key_fkey|f|{5}|true|false|false||blob_states|true|{1}|a|a|s
constraint|attachments|attachments_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|c|s
constraint|attachments|attachments_check|c|{5,9}|true|false|false|(blob_key = concat('sha256/', sha256))||||||
constraint|attachments|attachments_comment_id_fkey|f|{4}|true|false|false||comments|true|{1}|a|c|s
constraint|attachments|attachments_item_id_fkey|f|{3}|true|false|false||items|true|{1}|a|c|s
constraint|attachments|attachments_pkey|p|{1}|true|false|false|||||||
constraint|attachments|attachments_size_check|c|{7}|true|false|false|(size >= (0)::bigint)||||||
constraint|attachments|attachments_uploader_fkey|f|{10}|true|false|false||agents|true|{1}|a|a|s
constraint|blob_erasure_sources|blob_erasure_sources_key_fkey|f|{1}|true|false|false||blob_erasures|true|{1}|a|c|s
constraint|blob_erasure_sources|blob_erasure_sources_pkey|p|{1,2}|true|false|false|||||||
constraint|blob_erasures|blob_erasures_generation_check|c|{3}|true|false|false|((generation >= (1)::numeric) AND (generation <= '18446744073709551615'::numeric) AND (generation = trunc(generation)))||||||
constraint|blob_erasures|blob_erasures_key_fkey|f|{1}|true|false|false||blob_states|true|{1}|a|a|s
constraint|blob_erasures|blob_erasures_pkey|p|{1}|true|false|false|||||||
constraint|blob_states|blob_states_generation_check|c|{2}|true|false|false|((generation >= (1)::numeric) AND (generation <= '18446744073709551615'::numeric) AND (generation = trunc(generation)))||||||
constraint|blob_states|blob_states_key_check|c|{1}|true|false|false|(key ~ '^sha256/[0-9a-f]{64}$'::text)||||||
constraint|blob_states|blob_states_pkey|p|{1}|true|false|false|||||||
constraint|comment_reaction_notices|comment_reaction_notices_comment_id_fkey|f|{1}|true|false|false||comments|true|{1}|a|c|s
constraint|comment_reaction_notices|comment_reaction_notices_pkey|p|{1,2,3}|true|false|false|||||||
constraint|comment_reactions|comment_reactions_agent_fkey|f|{3}|true|false|false||agents|true|{1}|a|a|s
constraint|comment_reactions|comment_reactions_comment_id_fkey|f|{2}|true|false|false||comments|true|{1}|a|c|s
constraint|comment_reactions|comment_reactions_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|comment_revisions|comment_revisions_comment_id_fkey|f|{1}|true|false|false||comments|true|{1}|a|c|s
constraint|comment_revisions|comment_revisions_editor_fkey|f|{5}|true|false|false||agents|true|{1}|a|a|s
constraint|comment_revisions|comment_revisions_pkey|p|{1,2}|true|false|false|||||||
constraint|comment_revisions|comment_revisions_revision_check|c|{2}|true|false|false|(revision >= (1)::bigint)||||||
constraint|comment_thread_participants|comment_thread_participants_agent_id_fkey|f|{2}|true|false|false||agents|true|{1}|a|c|s
constraint|comment_thread_participants|comment_thread_participants_pkey|p|{1,2}|true|false|false|||||||
constraint|comment_thread_participants|comment_thread_participants_root_id_fkey|f|{1}|true|false|false||comments|true|{1}|a|c|s
constraint|comments|comments_author_fkey|f|{4}|true|false|false||agents|true|{1}|a|a|s
constraint|comments|comments_deleted_by_fkey|f|{15}|true|false|false||agents|true|{1}|a|a|s
constraint|comments|comments_edited_by_fkey|f|{13}|true|false|false||agents|true|{1}|a|a|s
constraint|comments|comments_item_id_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|comments|comments_pkey|p|{1}|true|false|false|||||||
constraint|comments|comments_reply_to_fkey|f|{7}|true|false|false||comments|true|{1}|a|c|s
constraint|comments|comments_resolved_by_comment_fkey|f|{10}|true|false|false||comments|true|{1}|a|n|s
constraint|comments|comments_resolved_by_fkey|f|{9}|true|false|false||agents|true|{1}|a|a|s
constraint|comments|comments_revision_check|c|{11}|true|false|false|(revision >= (0)::bigint)||||||
constraint|item_aliases|item_aliases_board_id_fkey|f|{1}|true|false|false||boards|true|{1}|a|c|s
constraint|item_aliases|item_aliases_item_id_fkey|f|{3}|true|false|false||items|true|{1}|a|c|s
constraint|item_aliases|item_aliases_number_check|c|{2}|true|false|false|(number > (0)::bigint)||||||
constraint|item_aliases|item_aliases_pkey|p|{1,2}|true|false|false|||||||
constraint|item_description_revisions|item_description_revisions_author_fkey|f|{4}|true|false|false||agents|true|{1}|a|a|s
constraint|item_description_revisions|item_description_revisions_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_description_revisions|item_description_revisions_pkey|p|{1,2}|true|false|false|||||||
constraint|item_fields|item_fields_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_fields|item_fields_pkey|p|{1,2}|true|false|false|||||||
constraint|item_key_aliases|item_key_aliases_board_id_fkey|f|{1}|true|false|false||boards|true|{1}|a|c|s
constraint|item_key_aliases|item_key_aliases_item_id_fkey|f|{3}|true|false|false||items|true|{1}|a|c|s
constraint|item_key_aliases|item_key_aliases_pkey|p|{1,2}|true|false|false|||||||
constraint|item_key_locks|item_key_locks_board_id_fkey|f|{1}|true|false|false||boards|true|{1}|a|c|s
constraint|item_key_locks|item_key_locks_pkey|p|{1,2}|true|false|false|||||||
constraint|item_labels|item_labels_item_id_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_labels|item_labels_label_id_fkey|f|{2}|true|false|false||labels|true|{1}|a|c|s
constraint|item_labels|item_labels_pkey|p|{1,2}|true|false|false|||||||
constraint|item_links|item_links_item_id_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_links|item_links_pkey|p|{1,2}|true|false|false|||||||
constraint|item_pull_requests|item_pull_requests_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_pull_requests|item_pull_requests_number_check|c|{4}|true|false|false|((number >= 1) AND (number <= 2147483647))||||||
constraint|item_pull_requests|item_pull_requests_pkey|p|{1,2,3,4}|true|false|false|||||||
constraint|item_relations|item_relations_a_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|item_relations|item_relations_b_fkey|f|{3}|true|false|false||items|true|{1}|a|c|s
constraint|item_relations|item_relations_check|c|{2,3}|true|false|false|(a <> b)||||||
constraint|item_relations|item_relations_check1|c|{1,2,3}|true|false|false|((kind <> 'related'::text) OR (a < b))||||||
constraint|item_relations|item_relations_created_by_fkey|f|{5}|true|false|false||agents|true|{1}|a|c|s
constraint|item_relations|item_relations_kind_check|c|{1}|true|false|false|(kind = ANY (ARRAY['duplicates'::text, 'related'::text]))||||||
constraint|item_relations|item_relations_pkey|p|{1,2,3}|true|false|false|||||||
constraint|item_subscribers|item_subscribers_agent_fkey|f|{2}|true|false|false||agents|true|{1}|a|a|s
constraint|item_subscribers|item_subscribers_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|item_subscribers|item_subscribers_pkey|p|{1,2}|true|false|false|||||||
constraint|items|items_attachment_count_check|c|{36}|true|false|false|(attachment_count >= (0)::bigint)||||||
constraint|items|items_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|c|s
constraint|items|items_board_id_number_key|u|{2,5}|true|false|false|||||||
constraint|items|items_check|c|{3,13,14}|true|false|false|((kind = 'task'::text) OR ((project_id IS NULL) AND (parent_id IS NULL)))||||||
constraint|items|items_created_by_fkey|f|{20}|true|false|false||agents|true|{1}|a|a|s
constraint|items|items_due_check|c|{39}|true|false|false|((due IS NULL) OR ((due ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}$'::text) AND (due >= '1970-01-01'::text) AND pg_input_is_valid(due, 'pg_catalog.date'::text)))||||||
constraint|items|items_estimate_check|c|{38}|true|false|false|((estimate IS NULL) OR ((estimate >= 0) AND (estimate <= 64)))||||||
constraint|items|items_kind_check|c|{3}|true|false|false|(kind = ANY (ARRAY['task'::text, 'project'::text]))||||||
constraint|items|items_open_child_count_check|c|{37}|true|false|false|(open_child_count >= (0)::bigint)||||||
constraint|items|items_owner_fkey|f|{10}|true|false|false||agents|true|{1}|a|a|s
constraint|items|items_parent_id_fkey|f|{14}|true|false|false||items|true|{1}|a|a|s
constraint|items|items_pkey|p|{1}|true|false|false|||||||
constraint|items|items_project_id_fkey|f|{13}|true|false|false||items|true|{1}|a|a|s
constraint|items|items_status_id_fkey|f|{4}|true|false|false||statuses|true|{1}|a|a|s
constraint|mention_events|mention_events_pkey|p|{1}|true|false|false|||||||
constraint|mention_events|mention_events_seq_fkey|f|{1}|true|false|false||events|true|{1}|a|c|s
constraint|mention_sources|mention_sources_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|mention_sources|mention_sources_pkey|p|{1,2}|true|false|false|||||||
constraint|mention_sources|mention_sources_saved_by_fkey|f|{3}|true|false|false||agents|true|{1}|a|a|s
constraint|mention_sources|mention_sources_source_kind_check|c|{2}|true|false|false|(source_kind = ANY (ARRAY['title'::text, 'description'::text]))||||||
constraint|mentions|mentions_agent_fkey|f|{6}|true|false|false||agents|true|{1}|a|a|s
constraint|mentions|mentions_item_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|mentions|mentions_len_check|c|{5}|true|false|false|(len > (0)::bigint)||||||
constraint|mentions|mentions_pkey|p|{1,2,3,4}|true|false|false|||||||
constraint|mentions|mentions_source_kind_check|c|{2}|true|false|false|(source_kind = ANY (ARRAY['title'::text, 'description'::text, 'comment'::text]))||||||
constraint|mentions|mentions_start_check|c|{4}|true|false|false|(start >= (0)::bigint)||||||
constraint|task_deps|task_deps_depends_on_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|task_deps|task_deps_pkey|p|{1,2}|true|false|false|||||||
constraint|task_deps|task_deps_task_fkey|f|{1}|true|false|false||items|true|{1}|a|c|s
constraint|wiki_pages|wiki_pages_board_id_fkey|f|{2}|true|false|false||boards|true|{1}|a|r|s
constraint|wiki_pages|wiki_pages_pkey|p|{1}|true|false|false|||||||
constraint|wiki_pages|wiki_pages_revision_check|c|{4}|true|false|false|(revision >= (1)::bigint)||||||
constraint|wiki_revisions|wiki_revisions_page_id_fkey|f|{1}|true|false|false||wiki_pages|true|{1}|a|r|s
constraint|wiki_revisions|wiki_revisions_pkey|p|{1,2}|true|false|false|||||||
constraint|wiki_revisions|wiki_revisions_revision_check|c|{2}|true|false|false|(revision >= (1)::bigint)||||||
constraint|wiki_vault_usage|wiki_vault_usage_board_id_fkey|f|{1}|true|false|false||boards|true|{1}|a|c|s
constraint|wiki_vault_usage|wiki_vault_usage_markdown_bytes_check|c|{2}|true|false|false|(markdown_bytes >= (0)::bigint)||||||
constraint|wiki_vault_usage|wiki_vault_usage_pkey|p|{1}|true|false|false|||||||
fk_triggers|attachments|attachments_blob_key_fkey|4|true
fk_triggers|attachments|attachments_board_id_fkey|4|true
fk_triggers|attachments|attachments_comment_id_fkey|4|true
fk_triggers|attachments|attachments_item_id_fkey|4|true
fk_triggers|attachments|attachments_uploader_fkey|4|true
fk_triggers|blob_erasure_sources|blob_erasure_sources_key_fkey|4|true
fk_triggers|blob_erasures|blob_erasures_key_fkey|4|true
fk_triggers|comment_reaction_notices|comment_reaction_notices_comment_id_fkey|4|true
fk_triggers|comment_reactions|comment_reactions_agent_fkey|4|true
fk_triggers|comment_reactions|comment_reactions_comment_id_fkey|4|true
fk_triggers|comment_reactions|comment_reactions_item_fkey|4|true
fk_triggers|comment_revisions|comment_revisions_comment_id_fkey|4|true
fk_triggers|comment_revisions|comment_revisions_editor_fkey|4|true
fk_triggers|comment_thread_participants|comment_thread_participants_agent_id_fkey|4|true
fk_triggers|comment_thread_participants|comment_thread_participants_root_id_fkey|4|true
fk_triggers|comments|comments_author_fkey|4|true
fk_triggers|comments|comments_deleted_by_fkey|4|true
fk_triggers|comments|comments_edited_by_fkey|4|true
fk_triggers|comments|comments_item_id_fkey|4|true
fk_triggers|comments|comments_reply_to_fkey|4|true
fk_triggers|comments|comments_resolved_by_comment_fkey|4|true
fk_triggers|comments|comments_resolved_by_fkey|4|true
fk_triggers|item_aliases|item_aliases_board_id_fkey|4|true
fk_triggers|item_aliases|item_aliases_item_id_fkey|4|true
fk_triggers|item_description_revisions|item_description_revisions_author_fkey|4|true
fk_triggers|item_description_revisions|item_description_revisions_item_fkey|4|true
fk_triggers|item_fields|item_fields_item_fkey|4|true
fk_triggers|item_key_aliases|item_key_aliases_board_id_fkey|4|true
fk_triggers|item_key_aliases|item_key_aliases_item_id_fkey|4|true
fk_triggers|item_key_locks|item_key_locks_board_id_fkey|4|true
fk_triggers|item_labels|item_labels_item_id_fkey|4|true
fk_triggers|item_labels|item_labels_label_id_fkey|4|true
fk_triggers|item_links|item_links_item_id_fkey|4|true
fk_triggers|item_pull_requests|item_pull_requests_item_fkey|4|true
fk_triggers|item_relations|item_relations_a_fkey|4|true
fk_triggers|item_relations|item_relations_b_fkey|4|true
fk_triggers|item_relations|item_relations_created_by_fkey|4|true
fk_triggers|item_subscribers|item_subscribers_agent_fkey|4|true
fk_triggers|item_subscribers|item_subscribers_item_fkey|4|true
fk_triggers|items|items_board_id_fkey|4|true
fk_triggers|items|items_created_by_fkey|4|true
fk_triggers|items|items_owner_fkey|4|true
fk_triggers|items|items_parent_id_fkey|4|true
fk_triggers|items|items_project_id_fkey|4|true
fk_triggers|items|items_status_id_fkey|4|true
fk_triggers|mention_events|mention_events_seq_fkey|4|true
fk_triggers|mention_sources|mention_sources_item_fkey|4|true
fk_triggers|mention_sources|mention_sources_saved_by_fkey|4|true
fk_triggers|mentions|mentions_agent_fkey|4|true
fk_triggers|mentions|mentions_item_fkey|4|true
fk_triggers|task_deps|task_deps_depends_on_fkey|4|true
fk_triggers|task_deps|task_deps_task_fkey|4|true
fk_triggers|wiki_pages|wiki_pages_board_id_fkey|4|true
fk_triggers|wiki_revisions|wiki_revisions_page_id_fkey|4|true
fk_triggers|wiki_vault_usage|wiki_vault_usage_board_id_fkey|4|true
index|attachments|attachments_blob_key|btree|false|false|true|5|0||
index|attachments|attachments_comment|btree|false|false|true|4 1|2 0||
index|attachments|attachments_item|btree|false|false|true|3 1|0 0||
index|attachments|attachments_pkey|btree|true|true|true|1|0||
index|blob_erasure_sources|blob_erasure_sources_comment|btree|false|false|true|2|0||
index|blob_erasure_sources|blob_erasure_sources_pkey|btree|true|true|true|1 2|0 0||
index|blob_erasures|blob_erasures_pkey|btree|true|true|true|1|0||
index|blob_states|blob_states_pkey|btree|true|true|true|1|0||
index|comment_reaction_notices|comment_reaction_notices_pkey|btree|true|true|true|1 2 3|0 0 0||
index|comment_reactions|comment_reactions_comment|btree|false|false|true|2 4 5|2 0 0||(comment_id IS NOT NULL)
index|comment_reactions|comment_reactions_description|btree|false|false|true|1 4 5|0 0 0||(comment_id IS NULL)
index|comment_reactions|comment_reactions_one|btree|true|false|true|1 0 3 4|0 2 0 0|COALESCE(comment_id, ''::text)|
index|comment_revisions|comment_revisions_pkey|btree|true|true|true|1 2|0 0||
index|comment_thread_participants|comment_thread_participants_agent|btree|false|false|true|2|0||
index|comment_thread_participants|comment_thread_participants_pkey|btree|true|true|true|1 2|0 0||
index|comments|comments_item|btree|false|false|true|2 3 1|0 0 0||
index|comments|comments_pkey|btree|true|true|true|1|0||
index|comments|comments_resolved_by_comment|btree|false|false|true|10|2||(resolved_by_comment IS NOT NULL)
index|comments|comments_thread_replies|btree|false|false|true|7 3 1|2 0 0||(reply_to IS NOT NULL)
index|item_aliases|item_aliases_item|btree|false|false|true|3|0||
index|item_aliases|item_aliases_pkey|btree|true|true|true|1 2|0 0||
index|item_description_revisions|item_description_revisions_order|btree|false|false|true|1 2|0 3||
index|item_description_revisions|item_description_revisions_pkey|btree|true|true|true|1 2|0 0||
index|item_fields|item_fields_lookup|btree|false|false|true|2 3 1|0 0 0||
index|item_fields|item_fields_pkey|btree|true|true|true|1 2|0 0||
index|item_key_aliases|item_key_aliases_item|btree|false|false|true|3|0||
index|item_key_aliases|item_key_aliases_pkey|btree|true|true|true|1 2|0 0||
index|item_key_locks|item_key_locks_pkey|btree|true|true|true|1 2|0 0||
index|item_labels|item_labels_label|btree|false|false|true|2 1|0 0||
index|item_labels|item_labels_pkey|btree|true|true|true|1 2|0 0||
index|item_links|item_links_pkey|btree|true|true|true|1 2|0 0||
index|item_links|item_links_target|btree|false|false|true|4 5 1|2 2 0||
index|item_pull_requests|item_pull_requests_pkey|btree|true|true|true|1 2 3 4|0 0 0 0||
index|item_pull_requests|item_pull_requests_ref|btree|false|false|true|2 3 4|0 0 0||
index|item_pull_requests|item_pull_requests_repo|btree|false|false|true|2 3|0 0||
index|item_relations|item_relations_one_canonical|btree|true|false|true|2|0||(kind = 'duplicates'::text)
index|item_relations|item_relations_pkey|btree|true|true|true|1 2 3|0 0 0||
index|item_relations|item_relations_reverse|btree|false|false|true|3 1 2|0 0 0||
index|item_subscribers|item_subscribers_agent|btree|false|false|true|2 1|0 0||
index|item_subscribers|item_subscribers_pkey|btree|true|true|true|1 2|0 0||
index|items|items_activity|btree|false|false|true|0 0 1|2 2 0|(owner_active_at IS NULL), COALESCE(owner_active_at, '9223372036854775807'::bigint)|
index|items|items_board_id_number_key|btree|true|false|true|2 5|0 0||
index|items|items_board_kind_activity|btree|false|false|true|2 3 0 0 1|0 0 2 2 0|(owner_active_at IS NULL), COALESCE(owner_active_at, '9223372036854775807'::bigint)|
index|items|items_board_kind_completed|btree|false|false|true|2 3 26 1|0 0 2 0||
index|items|items_board_kind_created|btree|false|false|true|2 3 22 1|0 0 0 0||
index|items|items_board_kind_due|btree|false|false|true|2 3 39 1|0 0 2 0||
index|items|items_board_kind_estimate|btree|false|false|true|2 3 38 1|0 0 2 0||
index|items|items_board_kind_priority|btree|false|false|true|2 3 11 1|0 0 0 0||
index|items|items_board_kind_status_changed|btree|false|false|true|2 3 24 1|0 0 0 0||
index|items|items_board_kind_title|btree|false|false|true|2 3 0 1|0 0 2 0|lower((title COLLATE "C"))|
index|items|items_board_kind_updated|btree|false|false|true|2 3 23 1|0 0 0 0||
index|items|items_claim_next|btree|false|false|true|2 4 11 12 1|0 0 3 0 0||((kind = 'task'::text) AND (owner IS NULL) AND (open_deps = (0)::bigint))
index|items|items_column|btree|false|false|true|4 12 1|0 0 0||
index|items|items_created_by|btree|false|false|true|20|0||
index|items|items_key|btree|true|false|true|2 6|0 2||(key IS NOT NULL)
index|items|items_kind_completed|btree|false|false|true|3 26 1|0 2 0||
index|items|items_kind_created|btree|false|false|true|3 22 1|0 0 0||
index|items|items_kind_due|btree|false|false|true|3 39 1|0 2 0||
index|items|items_kind_estimate|btree|false|false|true|3 38 1|0 2 0||
index|items|items_kind_priority|btree|false|false|true|3 11 1|0 0 0||
index|items|items_kind_status_changed|btree|false|false|true|3 24 1|0 0 0||
index|items|items_kind_title|btree|false|false|true|3 0 1|0 2 0|lower((title COLLATE "C"))|
index|items|items_kind_updated|btree|false|false|true|3 23 1|0 0 0||
index|items|items_owner|btree|false|false|true|10|2||
index|items|items_owner_activity|btree|false|false|true|10 31|2 2||(owner IS NOT NULL)
index|items|items_owner_board_number|btree|false|false|true|10 2 5|2 0 0||
index|items|items_parent|btree|false|false|true|14|2||
index|items|items_pkey|btree|true|true|true|1|0||
index|items|items_project|btree|false|false|true|13|2||
index|items|items_status_priority|btree|false|false|true|4 11 12 1|0 0 0 0||
index|items|items_status_priority_owner_rank|btree|false|false|true|4 11 10 12 1|0 0 2 0 0||
index|items|items_waiting_on|btree|false|false|true|32 2 5|2 0 0||(waiting_on IS NOT NULL)
index|items|items_waiting_since|btree|false|false|true|32 35 1|2 2 0||(waiting_on IS NOT NULL)
index|mention_events|mention_events_actor_at|btree|false|false|true|3 4 1|2 0 0||
index|mention_events|mention_events_item_at|btree|false|false|true|2 4 1|0 0 0||
index|mention_events|mention_events_pkey|btree|true|true|true|1|0||
index|mention_sources|mention_sources_pkey|btree|true|true|true|1 2|0 0||
index|mentions|mentions_agent_created|btree|false|false|true|6 7 1 4|0 3 0 0||
index|mentions|mentions_item|btree|false|false|true|1|0||
index|mentions|mentions_pkey|btree|true|true|true|1 2 3 4|0 0 0 0||
index|task_deps|task_deps_pkey|btree|true|true|true|1 2|0 0||
index|task_deps|task_deps_reverse|btree|false|false|true|2 1|0 0||
index|wiki_pages|wiki_pages_path_lookup|btree|false|false|true|2 0|0 2|"left"(path, 256)|
index|wiki_pages|wiki_pages_pkey|btree|true|true|true|1|0||
index|wiki_revisions|wiki_revisions_pkey|btree|true|true|true|1 2|0 0||
index|wiki_vault_usage|wiki_vault_usage_pkey|btree|true|true|true|1|0||
index key|attachments|attachments_blob_key|1|pg_catalog.C|pg_catalog|text_ops
index key|attachments|attachments_comment|1|pg_catalog.C|pg_catalog|text_ops
index key|attachments|attachments_comment|2|pg_catalog.C|pg_catalog|text_ops
index key|attachments|attachments_item|1|pg_catalog.C|pg_catalog|text_ops
index key|attachments|attachments_item|2|pg_catalog.C|pg_catalog|text_ops
index key|attachments|attachments_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|blob_erasure_sources|blob_erasure_sources_comment|1|pg_catalog.C|pg_catalog|text_ops
index key|blob_erasure_sources|blob_erasure_sources_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|blob_erasure_sources|blob_erasure_sources_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|blob_erasures|blob_erasures_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|blob_states|blob_states_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_reaction_notices|comment_reaction_notices_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_reaction_notices|comment_reaction_notices_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|comment_reaction_notices|comment_reaction_notices_pkey|3|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_comment|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_comment|2|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_comment|3||pg_catalog|int8_ops
index key|comment_reactions|comment_reactions_description|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_description|2|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_description|3||pg_catalog|int8_ops
index key|comment_reactions|comment_reactions_one|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_one|2|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_one|3|pg_catalog.C|pg_catalog|text_ops
index key|comment_reactions|comment_reactions_one|4|pg_catalog.C|pg_catalog|text_ops
index key|comment_revisions|comment_revisions_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_revisions|comment_revisions_pkey|2||pg_catalog|int8_ops
index key|comment_thread_participants|comment_thread_participants_agent|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_thread_participants|comment_thread_participants_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|comment_thread_participants|comment_thread_participants_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_item|1|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_item|2||pg_catalog|int8_ops
index key|comments|comments_item|3|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_resolved_by_comment|1|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_thread_replies|1|pg_catalog.C|pg_catalog|text_ops
index key|comments|comments_thread_replies|2||pg_catalog|int8_ops
index key|comments|comments_thread_replies|3|pg_catalog.C|pg_catalog|text_ops
index key|item_aliases|item_aliases_item|1|pg_catalog.C|pg_catalog|text_ops
index key|item_aliases|item_aliases_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_aliases|item_aliases_pkey|2||pg_catalog|int8_ops
index key|item_description_revisions|item_description_revisions_order|1|pg_catalog.C|pg_catalog|text_ops
index key|item_description_revisions|item_description_revisions_order|2||pg_catalog|int8_ops
index key|item_description_revisions|item_description_revisions_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_description_revisions|item_description_revisions_pkey|2||pg_catalog|int8_ops
index key|item_fields|item_fields_lookup|1|pg_catalog.C|pg_catalog|text_ops
index key|item_fields|item_fields_lookup|2|pg_catalog.C|pg_catalog|text_ops
index key|item_fields|item_fields_lookup|3|pg_catalog.C|pg_catalog|text_ops
index key|item_fields|item_fields_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_fields|item_fields_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_key_aliases|item_key_aliases_item|1|pg_catalog.C|pg_catalog|text_ops
index key|item_key_aliases|item_key_aliases_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_key_aliases|item_key_aliases_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_key_locks|item_key_locks_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_key_locks|item_key_locks_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_labels|item_labels_label|1|pg_catalog.C|pg_catalog|text_ops
index key|item_labels|item_labels_label|2|pg_catalog.C|pg_catalog|text_ops
index key|item_labels|item_labels_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_labels|item_labels_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_links|item_links_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_links|item_links_pkey|2||pg_catalog|int8_ops
index key|item_links|item_links_target|1|pg_catalog.C|pg_catalog|text_ops
index key|item_links|item_links_target|2|pg_catalog.C|pg_catalog|text_ops
index key|item_links|item_links_target|3|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_pkey|3|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_pkey|4||pg_catalog|int8_ops
index key|item_pull_requests|item_pull_requests_ref|1|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_ref|2|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_ref|3||pg_catalog|int8_ops
index key|item_pull_requests|item_pull_requests_repo|1|pg_catalog.C|pg_catalog|text_ops
index key|item_pull_requests|item_pull_requests_repo|2|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_one_canonical|1|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_pkey|3|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_reverse|1|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_reverse|2|pg_catalog.C|pg_catalog|text_ops
index key|item_relations|item_relations_reverse|3|pg_catalog.C|pg_catalog|text_ops
index key|item_subscribers|item_subscribers_agent|1|pg_catalog.C|pg_catalog|text_ops
index key|item_subscribers|item_subscribers_agent|2|pg_catalog.C|pg_catalog|text_ops
index key|item_subscribers|item_subscribers_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|item_subscribers|item_subscribers_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_activity|1||pg_catalog|bool_ops
index key|items|items_activity|2||pg_catalog|int8_ops
index key|items|items_activity|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_id_number_key|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_id_number_key|2||pg_catalog|int8_ops
index key|items|items_board_kind_activity|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_activity|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_activity|3||pg_catalog|bool_ops
index key|items|items_board_kind_activity|4||pg_catalog|int8_ops
index key|items|items_board_kind_activity|5|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_completed|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_completed|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_completed|3||pg_catalog|int8_ops
index key|items|items_board_kind_completed|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_created|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_created|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_created|3||pg_catalog|int8_ops
index key|items|items_board_kind_created|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_due|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_due|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_due|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_due|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_estimate|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_estimate|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_estimate|3||pg_catalog|int8_ops
index key|items|items_board_kind_estimate|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_priority|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_priority|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_priority|3||pg_catalog|int8_ops
index key|items|items_board_kind_priority|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_status_changed|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_status_changed|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_status_changed|3||pg_catalog|int8_ops
index key|items|items_board_kind_status_changed|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_title|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_title|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_title|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_title|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_updated|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_updated|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_board_kind_updated|3||pg_catalog|int8_ops
index key|items|items_board_kind_updated|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_claim_next|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_claim_next|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_claim_next|3||pg_catalog|int8_ops
index key|items|items_claim_next|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_claim_next|5|pg_catalog.C|pg_catalog|text_ops
index key|items|items_column|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_column|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_column|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_created_by|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_key|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_key|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_completed|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_completed|2||pg_catalog|int8_ops
index key|items|items_kind_completed|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_created|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_created|2||pg_catalog|int8_ops
index key|items|items_kind_created|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_due|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_due|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_due|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_estimate|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_estimate|2||pg_catalog|int8_ops
index key|items|items_kind_estimate|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_priority|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_priority|2||pg_catalog|int8_ops
index key|items|items_kind_priority|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_status_changed|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_status_changed|2||pg_catalog|int8_ops
index key|items|items_kind_status_changed|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_title|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_title|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_title|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_updated|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_kind_updated|2||pg_catalog|int8_ops
index key|items|items_kind_updated|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_owner|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_owner_activity|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_owner_activity|2||pg_catalog|int8_ops
index key|items|items_owner_board_number|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_owner_board_number|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_owner_board_number|3||pg_catalog|int8_ops
index key|items|items_parent|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_project|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority|2||pg_catalog|int8_ops
index key|items|items_status_priority|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority_owner_rank|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority_owner_rank|2||pg_catalog|int8_ops
index key|items|items_status_priority_owner_rank|3|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority_owner_rank|4|pg_catalog.C|pg_catalog|text_ops
index key|items|items_status_priority_owner_rank|5|pg_catalog.C|pg_catalog|text_ops
index key|items|items_waiting_on|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_waiting_on|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_waiting_on|3||pg_catalog|int8_ops
index key|items|items_waiting_since|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_waiting_since|2||pg_catalog|int8_ops
index key|items|items_waiting_since|3|pg_catalog.C|pg_catalog|text_ops
index key|mention_events|mention_events_actor_at|1|pg_catalog.C|pg_catalog|text_ops
index key|mention_events|mention_events_actor_at|2||pg_catalog|int8_ops
index key|mention_events|mention_events_actor_at|3||pg_catalog|int8_ops
index key|mention_events|mention_events_item_at|1|pg_catalog.C|pg_catalog|text_ops
index key|mention_events|mention_events_item_at|2||pg_catalog|int8_ops
index key|mention_events|mention_events_item_at|3||pg_catalog|int8_ops
index key|mention_events|mention_events_pkey|1||pg_catalog|int8_ops
index key|mention_sources|mention_sources_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|mention_sources|mention_sources_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_agent_created|1|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_agent_created|2||pg_catalog|int8_ops
index key|mentions|mentions_agent_created|3|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_agent_created|4||pg_catalog|int8_ops
index key|mentions|mentions_item|1|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_pkey|3|pg_catalog.C|pg_catalog|text_ops
index key|mentions|mentions_pkey|4||pg_catalog|int8_ops
index key|task_deps|task_deps_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|task_deps|task_deps_pkey|2|pg_catalog.C|pg_catalog|text_ops
index key|task_deps|task_deps_reverse|1|pg_catalog.C|pg_catalog|text_ops
index key|task_deps|task_deps_reverse|2|pg_catalog.C|pg_catalog|text_ops
index key|wiki_pages|wiki_pages_path_lookup|1|pg_catalog.C|pg_catalog|text_ops
index key|wiki_pages|wiki_pages_path_lookup|2|pg_catalog.C|pg_catalog|text_ops
index key|wiki_pages|wiki_pages_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|wiki_revisions|wiki_revisions_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|wiki_revisions|wiki_revisions_pkey|2||pg_catalog|int8_ops
index key|wiki_vault_usage|wiki_vault_usage_pkey|1|pg_catalog.C|pg_catalog|text_ops
table|attachments|r|p|false|false
table|blob_erasure_sources|r|p|false|false
table|blob_erasures|r|p|false|false
table|blob_states|r|p|false|false
table|comment_reaction_notices|r|p|false|false
table|comment_reactions|r|p|false|false
table|comment_revisions|r|p|false|false
table|comment_thread_participants|r|p|false|false
table|comments|r|p|false|false
table|item_aliases|r|p|false|false
table|item_description_revisions|r|p|false|false
table|item_fields|r|p|false|false
table|item_key_aliases|r|p|false|false
table|item_key_locks|r|p|false|false
table|item_labels|r|p|false|false
table|item_links|r|p|false|false
table|item_pull_requests|r|p|false|false
table|item_relations|r|p|false|false
table|item_subscribers|r|p|false|false
table|items|r|p|false|false
table|mention_events|r|p|false|false
table|mention_sources|r|p|false|false
table|mentions|r|p|false|false
table|task_deps|r|p|false|false
table|wiki_pages|r|p|false|false
table|wiki_revisions|r|p|false|false
table|wiki_vault_usage|r|p|false|false
trigger|comments|comments_resolved_by_comment_set_null|19|10|O|clear_comment_resolution|true|true
trigger|item_key_aliases|item_key_aliases_live_key_insert|7||O|guard_item_key|true|true
trigger|item_key_aliases|item_key_aliases_live_key_update|19|1 2 3|O|guard_item_key|true|true
trigger|items|items_key_alias_reserved_insert|7||O|guard_item_key|true|true
trigger|items|items_key_alias_reserved_update|19|2 6|O|guard_item_key|true|true
trigger|meta|meta_lock_update_delete|26||O|lock_workspace_write|true|true
trigger|wiki_pages|wiki_pages_guard_path|23|2 3|O|guard_wiki_path|true|true
trigger|wiki_pages|wiki_pages_lock_path_writes|22|2 3|O|lock_workspace_write|true|true
acl|item_key_locks|true
function|acquire_workspace_write_lock|plpgsql|true
function|clear_comment_resolution|plpgsql|true
function|guard_item_key|plpgsql|true
function|guard_wiki_path|plpgsql|true
function|lock_workspace_write|plpgsql|true
"#;

const V6_FACTS: &str = "\
column|events|16|client_session|text|false||||pg_catalog.C
";

const FAVORITES_FACTS: &str = "\
column|favorites|1|agent|text|true||||pg_catalog.C
column|favorites|2|item|text|true||||pg_catalog.C
constraint|favorites|favorites_agent_fkey|f|{1}|true|false|false||agents|true|{1}|a|a|s
constraint|favorites|favorites_item_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|favorites|favorites_pkey|p|{1,2}|true|false|false|||||||
fk_triggers|favorites|favorites_agent_fkey|4|true
fk_triggers|favorites|favorites_item_fkey|4|true
index|favorites|favorites_item|btree|false|false|true|2 1|0 0||
index|favorites|favorites_pkey|btree|true|true|true|1 2|0 0||
index key|favorites|favorites_item|1|pg_catalog.C|pg_catalog|text_ops
index key|favorites|favorites_item|2|pg_catalog.C|pg_catalog|text_ops
index key|favorites|favorites_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|favorites|favorites_pkey|2|pg_catalog.C|pg_catalog|text_ops
table|favorites|r|p|false|false
";

const V8_FACTS: &str = "\
index|events|events_actor|btree|false|false|true|6 1|2 0||
index key|events|events_actor|1|pg_catalog.C|pg_catalog|text_ops
index key|events|events_actor|2||pg_catalog|int8_ops
";

const ITEM_WAITS_FACTS: &str = r"
column|item_waits|1|wait_id|text|true||||pg_catalog.C
column|item_waits|2|item_id|text|true||||pg_catalog.C
column|item_waits|3|board_id|text|true||||pg_catalog.C
column|item_waits|4|item_number|bigint|true||||
column|item_waits|5|agent_id|text|true||||pg_catalog.C
column|item_waits|6|asker_id|text|false||||pg_catalog.C
column|item_waits|7|state|text|true||||pg_catalog.C
column|item_waits|8|question|text|true||||pg_catalog.C
column|item_waits|9|since|bigint|true||||
column|item_waits|10|ended_at|bigint|false||||
column|item_waits|11|ended_seq|bigint|false||||
column|item_waits|12|ended_by|text|false||||pg_catalog.C
column|item_waits|13|ended_comment|text|false||||pg_catalog.C
column|item_waits|14|target_expired|bigint|true|(0)::bigint|||
column|item_waits|15|data|text|true||||pg_catalog.C
constraint|item_waits|item_waits_item_id_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|item_waits|item_waits_pkey|p|{1}|true|false|false|||||||
constraint|item_waits|item_waits_state_check|c|{7}|true|false|false|(state = ANY (ARRAY['active'::text, 'cleared'::text, 'answered'::text, 'withdrawn'::text, 'forced'::text, 'replaced'::text]))||||||
constraint|item_waits|item_waits_target_expired_check|c|{14}|true|false|false|(target_expired = ANY (ARRAY[(0)::bigint, (1)::bigint]))||||||
fk_triggers|item_waits|item_waits_item_id_fkey|4|true
index|item_waits|item_waits_active_agent_rank|btree|false|false|true|5 3 4 1 2|0 0 0 0 0||(state = 'active'::text)
index|item_waits|item_waits_active_agent_since|btree|false|false|true|5 9 2 1|0 0 0 0||(state = 'active'::text)
index|item_waits|item_waits_active_item|btree|false|false|true|2 9 1|0 0 0||(state = 'active'::text)
index|item_waits|item_waits_active_key|btree|true|false|true|2 5|0 0||(state = 'active'::text)
index|item_waits|item_waits_board_ended|btree|false|false|true|2 3 11 1|0 0 2 0||(state <> 'active'::text)
index|item_waits|item_waits_item|btree|false|false|true|2|0||
index|item_waits|item_waits_item_ended|btree|false|false|true|2 11 1|0 2 0||(state <> 'active'::text)
index|item_waits|item_waits_pkey|btree|true|true|true|1|0||
index key|item_waits|item_waits_active_agent_rank|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_rank|2|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_rank|3||pg_catalog|int8_ops
index key|item_waits|item_waits_active_agent_rank|4|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_rank|5|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_since|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_since|2||pg_catalog|int8_ops
index key|item_waits|item_waits_active_agent_since|3|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_agent_since|4|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_item|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_item|2||pg_catalog|int8_ops
index key|item_waits|item_waits_active_item|3|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_key|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_active_key|2|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_board_ended|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_board_ended|2|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_board_ended|3||pg_catalog|int8_ops
index key|item_waits|item_waits_board_ended|4|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_item|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_item_ended|1|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_item_ended|2||pg_catalog|int8_ops
index key|item_waits|item_waits_item_ended|3|pg_catalog.C|pg_catalog|text_ops
index key|item_waits|item_waits_pkey|1|pg_catalog.C|pg_catalog|text_ops
table|item_waits|r|p|false|false
";

const EVENT_SCOPE_FACTS: &str = "\
column|event_scope_boards|1|seq|bigint|true||||
column|event_scope_boards|2|board_id|text|true||||pg_catalog.C
constraint|event_scope_boards|event_scope_boards_pkey|p|{1,2}|true|false|false|||||||
constraint|event_scope_boards|event_scope_boards_seq_fkey|f|{1}|true|false|false||events|true|{1}|a|c|s
fk_triggers|event_scope_boards|event_scope_boards_seq_fkey|4|true
index|event_scope_boards|event_scope_boards_board_seq|btree|false|false|true|2 1|0 3||
index|event_scope_boards|event_scope_boards_pkey|btree|true|true|true|1 2|0 0||
index key|event_scope_boards|event_scope_boards_board_seq|1|pg_catalog.C|pg_catalog|text_ops
index key|event_scope_boards|event_scope_boards_board_seq|2||pg_catalog|int8_ops
index key|event_scope_boards|event_scope_boards_pkey|1||pg_catalog|int8_ops
index key|event_scope_boards|event_scope_boards_pkey|2|pg_catalog.C|pg_catalog|text_ops
table|event_scope_boards|r|p|false|false
";

const PROJECT_MILESTONES_FACTS: &str = "\
column|items|41|milestone_id|text|false||||pg_catalog.C
column|project_milestones|1|id|text|true||||pg_catalog.C
column|project_milestones|2|project_id|text|true||||pg_catalog.C
column|project_milestones|3|name|text|true||||pg_catalog.C
column|project_milestones|4|name_fold|text|true||||pg_catalog.C
column|project_milestones|5|position|bigint|true||||
constraint|items|items_milestone_id_fkey|f|{41}|true|false|false||project_milestones|true|{1}|a|r|s
constraint|project_milestones|project_milestones_pkey|p|{1}|true|false|false|||||||
constraint|project_milestones|project_milestones_position_check|c|{5}|true|false|false|(\"position\" >= (0)::bigint)||||||
constraint|project_milestones|project_milestones_project_id_fkey|f|{2}|true|false|false||items|true|{1}|a|c|s
constraint|project_milestones|project_milestones_project_id_name_fold_key|u|{2,4}|true|false|false|||||||
constraint|project_milestones|project_milestones_project_id_position_key|u|{2,5}|true|false|false|||||||
fk_triggers|items|items_milestone_id_fkey|4|true
fk_triggers|project_milestones|project_milestones_project_id_fkey|4|true
function|guard_milestone|plpgsql|true
index|items|items_milestone|btree|false|false|true|41|2||(milestone_id IS NOT NULL)
index|items|items_project_milestone_status|btree|false|false|true|13 41 4|2 2 0||((kind = 'task'::text) AND (project_id IS NOT NULL))
index|project_milestones|project_milestones_order|btree|false|false|true|2 5 1|0 0 0||
index|project_milestones|project_milestones_pkey|btree|true|true|true|1|0||
index|project_milestones|project_milestones_project_id_name_fold_key|btree|true|false|true|2 4|0 0||
index|project_milestones|project_milestones_project_id_position_key|btree|true|false|true|2 5|0 0||
index key|items|items_milestone|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_project_milestone_status|1|pg_catalog.C|pg_catalog|text_ops
index key|items|items_project_milestone_status|2|pg_catalog.C|pg_catalog|text_ops
index key|items|items_project_milestone_status|3|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_order|1|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_order|2||pg_catalog|int8_ops
index key|project_milestones|project_milestones_order|3|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_pkey|1|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_project_id_name_fold_key|1|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_project_id_name_fold_key|2|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_project_id_position_key|1|pg_catalog.C|pg_catalog|text_ops
index key|project_milestones|project_milestones_project_id_position_key|2||pg_catalog|int8_ops
table|project_milestones|r|p|false|false
trigger|items|items_milestone_guard_insert|7||O|guard_milestone|true|true
trigger|items|items_milestone_guard_update|19|3 13 41|O|guard_milestone|true|true
trigger|project_milestones|project_milestones_project_insert|7||O|guard_milestone|true|true
trigger|project_milestones|project_milestones_project_update|19|2|O|guard_milestone|true|true
";

const BOARD_ORDER_FACTS: &str = "\
column|agent_board_order|1|agent_id|text|true||||pg_catalog.C
column|agent_board_order|2|revision|bigint|true||||
column|agent_board_order|3|ids|text|true||||pg_catalog.C
constraint|agent_board_order|agent_board_order_agent_id_fkey|f|{1}|true|false|false||agents|true|{1}|a|c|s
constraint|agent_board_order|agent_board_order_pkey|p|{1}|true|false|false|||||||
fk_triggers|agent_board_order|agent_board_order_agent_id_fkey|4|true
index|agent_board_order|agent_board_order_pkey|btree|true|true|true|1|0||
index key|agent_board_order|agent_board_order_pkey|1|pg_catalog.C|pg_catalog|text_ops
table|agent_board_order|r|p|false|false
";

pub(crate) const SCHEMA_FACTS: &[&str] = &[
    V1_FACTS,
    V2_FACTS,
    V3_FACTS,
    V4_FACTS,
    V5_FACTS,
    V6_FACTS,
    FAVORITES_FACTS,
    V8_FACTS,
    ITEM_WAITS_FACTS,
    EVENT_SCOPE_FACTS,
    PROJECT_MILESTONES_FACTS,
    BOARD_ORDER_FACTS,
];

/// Verifies that `items_title_trgm` is a live GIN index backed by
/// `gin_trgm_ops` from the installed `pg_trgm` extension. Returns one
/// row with a single boolean; a missing row or `false` means the
/// structure is wrong.
const TRGM_INDEX_CHECK: &str = r#"
SELECT (
    i.indisvalid AND i.indisready AND i.indislive AND i.indimmediate
    AND NOT i.indisunique AND NOT i.indisprimary
    AND NOT i.indnullsnotdistinct
    AND i.indpred IS NULL
    AND i.indnkeyatts OPERATOR(pg_catalog.=) 1::pg_catalog.int2
    AND i.indnatts OPERATOR(pg_catalog.=) 1::pg_catalog.int2
    AND i.indkey::pg_catalog.text
        OPERATOR(pg_catalog.=) '0'::pg_catalog.text
    AND am.amname OPERATOR(pg_catalog.=) 'gin'::pg_catalog.name
    AND op.opcname OPERATOR(pg_catalog.=) 'gin_trgm_ops'::pg_catalog.name
    AND op.opcnamespace OPERATOR(pg_catalog.=) e.extnamespace
    AND pg_catalog.array_length(i.indclass::pg_catalog.oid[], 1)
        OPERATOR(pg_catalog.=) 1
    AND pg_catalog.pg_get_expr(i.indexprs, i.indrelid)
        OPERATOR(pg_catalog.=) 'lower((title COLLATE "default"))'::pg_catalog.text
    AND i.indcollation[0] OPERATOR(pg_catalog.=) (
            SELECT c.oid FROM pg_catalog.pg_collation c
            WHERE c.collname OPERATOR(pg_catalog.=) 'default'::pg_catalog.name
              AND c.collnamespace OPERATOR(pg_catalog.=)
                  'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid
        )
)
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ci ON ci.oid OPERATOR(pg_catalog.=) i.indexrelid
JOIN pg_catalog.pg_class ct ON ct.oid OPERATOR(pg_catalog.=) i.indrelid
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) ct.relnamespace
JOIN pg_catalog.pg_am am ON am.oid OPERATOR(pg_catalog.=) ci.relam
CROSS JOIN LATERAL pg_catalog.unnest(i.indclass::pg_catalog.oid[]) AS k(oid)
JOIN pg_catalog.pg_opclass op ON op.oid OPERATOR(pg_catalog.=) k.oid
JOIN pg_catalog.pg_extension e
    ON e.extname OPERATOR(pg_catalog.=) 'pg_trgm'::pg_catalog.name
WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
  AND ct.relname OPERATOR(pg_catalog.=) 'items'::pg_catalog.name
  AND ci.relname OPERATOR(pg_catalog.=) 'items_title_trgm'::pg_catalog.name
"#;

/// Verifies that `items.title_fold` exists, is NOT NULL `pg_catalog.text`
/// with `COLLATE pg_catalog."C"`, and has no default, identity, or generated
/// expression. Returns one row with a single boolean.
const TITLE_FOLD_COL_CHECK: &str = r#"
SELECT (
    a.attnotnull
    AND NOT a.atthasdef
    AND a.attidentity OPERATOR(pg_catalog.=) ''::pg_catalog."char"
    AND a.attgenerated OPERATOR(pg_catalog.=) ''::pg_catalog."char"
    AND a.atttypid OPERATOR(pg_catalog.=)
        'pg_catalog.text'::pg_catalog.regtype
    AND coll.collname OPERATOR(pg_catalog.=) 'C'::pg_catalog.name
    AND coll.collnamespace OPERATOR(pg_catalog.=)
        'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid
)
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class t ON t.oid OPERATOR(pg_catalog.=) a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) t.relnamespace
JOIN pg_catalog.pg_collation coll
    ON coll.oid OPERATOR(pg_catalog.=) a.attcollation
WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
  AND t.relname OPERATOR(pg_catalog.=) 'items'::pg_catalog.name
  AND a.attname OPERATOR(pg_catalog.=) 'title_fold'::pg_catalog.name
  AND NOT a.attisdropped
"#;

/// Verifies that `items_title_trgm` is a live GIN index on the
/// `title_fold` column, backed by `gin_trgm_ops` from `pg_trgm`.
/// Returns one row with a single boolean.
const TITLE_FOLD_INDEX_CHECK: &str = r"
SELECT (
    i.indisvalid AND i.indisready AND i.indislive AND i.indimmediate
    AND NOT i.indisunique AND NOT i.indisprimary
    AND NOT i.indnullsnotdistinct
    AND i.indpred IS NULL
    AND i.indexprs IS NULL
    AND i.indnkeyatts OPERATOR(pg_catalog.=) 1::pg_catalog.int2
    AND i.indnatts OPERATOR(pg_catalog.=) 1::pg_catalog.int2
    AND am.amname OPERATOR(pg_catalog.=) 'gin'::pg_catalog.name
    AND op.opcname OPERATOR(pg_catalog.=) 'gin_trgm_ops'::pg_catalog.name
    AND op.opcnamespace OPERATOR(pg_catalog.=) e.extnamespace
    AND pg_catalog.array_length(i.indclass::pg_catalog.oid[], 1)
        OPERATOR(pg_catalog.=) 1
    AND a.attname OPERATOR(pg_catalog.=) 'title_fold'::pg_catalog.name
    AND coll.collname OPERATOR(pg_catalog.=) 'C'::pg_catalog.name
    AND coll.collnamespace OPERATOR(pg_catalog.=)
        'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid
)
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ci ON ci.oid OPERATOR(pg_catalog.=) i.indexrelid
JOIN pg_catalog.pg_class ct ON ct.oid OPERATOR(pg_catalog.=) i.indrelid
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) ct.relnamespace
JOIN pg_catalog.pg_am am ON am.oid OPERATOR(pg_catalog.=) ci.relam
CROSS JOIN LATERAL pg_catalog.unnest(i.indclass::pg_catalog.oid[]) AS k(oid)
JOIN pg_catalog.pg_opclass op ON op.oid OPERATOR(pg_catalog.=) k.oid
JOIN pg_catalog.pg_extension e
    ON e.extname OPERATOR(pg_catalog.=) 'pg_trgm'::pg_catalog.name
JOIN pg_catalog.pg_attribute a
    ON a.attrelid OPERATOR(pg_catalog.=) ct.oid
   AND a.attnum OPERATOR(pg_catalog.=) i.indkey[0]
JOIN pg_catalog.pg_collation coll
    ON coll.oid OPERATOR(pg_catalog.=) i.indcollation[0]
WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
  AND ct.relname OPERATOR(pg_catalog.=) 'items'::pg_catalog.name
  AND ci.relname OPERATOR(pg_catalog.=) 'items_title_trgm'::pg_catalog.name
";

/// An error returned by the migrator. Errors before commit leave the schema
/// unchanged. A commit error has an unknown outcome. Reconnect and retry the
/// idempotent migration after a commit error.
///
/// It holds only checked data. It keeps no driver error, server message or
/// connection setting, so `Display`, `Debug` and the error chain cannot
/// show one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateError {
    /// The workspace schema name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// The server is not PostgreSQL 17.
    UnsupportedServerVersion,
    /// The database server encoding is not UTF8.
    UnsupportedEncoding,
    /// The server can log bind values from the workspace.
    ParameterLogging,
    /// The workspace schema does not exist.
    SchemaMissing,
    /// A fresh workspace schema contains objects other than its lock table.
    SchemaNotEmpty,
    /// The workspace structure or metadata differs from the expected schema.
    SchemaCorrupt,
    /// The session cannot use the workspace schema as its current schema.
    SchemaNotCurrent,
    /// A lock wait timed out. The caller can retry the migration.
    LockTimeout,
    /// The schema is at a version this code does not know.
    Newer {
        /// The version in the schema.
        found: i64,
    },
    /// `meta` exists but has no valid version row.
    VersionUnreadable,
    /// A database error.
    Database {
        /// The SQLSTATE, only when the code has the protocol's form.
        sqlstate: Option<String>,
    },
    /// The workspace lock ended before the migration returned. The
    /// result of the migration is not trusted, also when it succeeded.
    LockEnded,
    /// The client could not confirm that the transaction committed.
    CommitOutcomeUnknown {
        /// The SQLSTATE, only when the code has the protocol's form.
        sqlstate: Option<String>,
    },
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchemaName => f.write_str("the workspace schema name is not valid"),
            Self::UnsupportedServerVersion => f.write_str("PostgreSQL 17 is required"),
            Self::UnsupportedEncoding => f.write_str("the database encoding must be UTF8"),
            Self::ParameterLogging => f.write_str("the server can log bind values"),
            Self::SchemaMissing => f.write_str("the workspace schema does not exist"),
            Self::SchemaNotEmpty => f.write_str("the workspace schema is not empty"),
            Self::SchemaCorrupt => f.write_str("the workspace schema is incomplete or corrupt"),
            Self::SchemaNotCurrent => {
                f.write_str("the session cannot use the workspace schema as its current schema")
            }
            Self::LockTimeout => f.write_str("migration lock wait timed out; retry the migration"),
            Self::LockEnded => f.write_str("the workspace lock was lost during the migration"),
            Self::Newer { found } => write!(
                f,
                "the workspace schema is at version {found}, newer than {CURRENT_VERSION}"
            ),
            Self::VersionUnreadable => f.write_str("the workspace schema version is unreadable"),
            Self::Database {
                sqlstate: Some(code),
            } => write!(f, "database error (SQLSTATE {code})"),
            Self::Database { sqlstate: None } => f.write_str("database error"),
            Self::CommitOutcomeUnknown { sqlstate } => {
                f.write_str("migration commit outcome is unknown")?;
                if let Some(code) = sqlstate {
                    write!(f, " (SQLSTATE {code})")?;
                }
                f.write_str(". Reconnect and retry the migration")
            }
        }
    }
}

// No `source`: the driver error is dropped on purpose (see the type's doc).
impl std::error::Error for MigrateError {}

impl From<postgres::Error> for MigrateError {
    fn from(error: postgres::Error) -> Self {
        if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
            return Self::LockTimeout;
        }
        Self::Database {
            sqlstate: checked_sqlstate(&error),
        }
    }
}

/// The server sends the code. Keep it only if it has the protocol's form.
fn checked_sqlstate(error: &postgres::Error) -> Option<String> {
    error
        .code()
        .map(SqlState::code)
        .filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
        })
        .map(str::to_owned)
}

/// What a committed [`migrate`] found and left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateOutcome {
    /// The `store_id` of the workspace (new for a fresh schema).
    pub store_id: StoreId,
    /// The schema version before the call: 0 for a fresh schema, and
    /// [`CURRENT_VERSION`] when nothing changed.
    pub from_version: i64,
}

/// Brings the workspace schema `schema` to [`CURRENT_VERSION`] in one
/// transaction. A fresh schema also gets its `store_id`. A schema at the
/// current version is left unchanged.
///
/// Opens a dedicated connection with `config` and `tls`. Requires PostgreSQL
/// 17 and UTF8 encoding. Provision the schema with an empty `migration_lock`
/// table owned by the migrator. Grant the runtime role access by table name,
/// as listed in the crate README. Keep `migration_lock`, `board_slug_locks`
/// and `item_key_locks` private to their owner. The verifier refuses a
/// workspace with privileges on a private lock table or its columns.
/// The 5 s lock timeout bounds each lock wait,
/// not total lock hold time. A lock wait can return [`MigrateError::LockTimeout`].
///
/// The schema owner (the migrating role) is trusted. The verifier detects
/// accidental schema changes that would break the store at runtime. It does
/// not defend against a hostile owner. Rules, policies, table access method,
/// and inheritance are controlled by the owner.
pub fn migrate<T>(config: &Config, tls: T, schema: &str) -> Result<MigrateOutcome, MigrateError>
where
    T: MakeTlsConnect<Socket> + 'static + Send,
    T::TlsConnect: Send,
    T::Stream: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    migrate_with(config, tls, schema, None)
}

/// Says whether the workspace lock ended, and the TLS value to cancel
/// with.
pub(crate) type Ended<T> = (
    Arc<dyn Fn() -> bool + Send + Sync>,
    Arc<dyn Fn() -> T + Send + Sync>,
);

/// [`migrate`] with a watch of the workspace lock. The migration checks
/// `ended` before it connects, before it begins and right before its
/// COMMIT. A thread checks it at once and then every 100 ms, and sends
/// a cancel for the running statement at each check while it is true.
/// When the lock ended before the migration returned, the result is
/// [`MigrateError::LockEnded`], also for a migration that succeeded or
/// failed.
pub(crate) fn migrate_with<T>(
    config: &Config,
    tls: T,
    schema: &str,
    watch: Option<Ended<T>>,
) -> Result<MigrateOutcome, MigrateError>
where
    T: MakeTlsConnect<Socket> + 'static + Send,
    T::TlsConnect: Send,
    T::Stream: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    if !valid_schema_name(schema) {
        return Err(MigrateError::InvalidSchemaName);
    }
    let check = watch.as_ref().map_or_else(
        || Arc::new(|| false) as Arc<dyn Fn() -> bool + Send + Sync>,
        |(ended, _)| Arc::clone(ended),
    );
    if check() {
        return Err(MigrateError::LockEnded);
    }
    let mut client = config.connect(tls).map_err(|error| {
        if check() {
            MigrateError::LockEnded
        } else {
            error.into()
        }
    })?;
    let canceller = watch
        .map(|(ended, tls)| Canceller::start(client.cancel_token(), tls, ended))
        .transpose()?;
    let result = migrate_on(&mut client, schema, &*check);
    if canceller.is_some_and(Canceller::finish) {
        return Err(MigrateError::LockEnded);
    }
    result
}

/// Cancels the running statement of a migration when the lock ends.
struct Canceller {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
    ended: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Canceller {
    fn start<T>(
        token: CancelToken,
        tls: Arc<dyn Fn() -> T + Send + Sync>,
        ended: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, MigrateError>
    where
        T: MakeTlsConnect<Socket> + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let (stop, wait) = mpsc::channel::<()>();
        let check = Arc::clone(&ended);
        let thread = thread::Builder::new()
            .name("board-postgres-migrate".into())
            .spawn(move || {
                loop {
                    if check() {
                        let _ = token.cancel_query(tls());
                    }
                    if wait.recv_timeout(Duration::from_millis(100))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                }
            })
            .map_err(|_| MigrateError::LockEnded)?;
        Ok(Self {
            stop,
            thread: Some(thread),
            ended,
        })
    }

    /// Stops the thread. True when the lock ended before this returns.
    fn finish(self) -> bool {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread {
            let _ = thread.join();
        }
        (self.ended)()
    }
}

fn migrate_on(
    client: &mut Client,
    schema: &str,
    ended: &dyn Fn() -> bool,
) -> Result<MigrateOutcome, MigrateError> {
    if ended() {
        return Err(MigrateError::LockEnded);
    }
    let mut transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .read_only(false)
        .start()?;
    check_server_settings(&mut transaction)?;
    transaction.batch_execute("SET LOCAL lock_timeout = '5s'")?;
    let exists: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace \
             WHERE nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name)",
            &[&schema],
        )?
        .try_get(0)?;
    if !exists {
        return Err(MigrateError::SchemaMissing);
    }
    // The migration SQL names no schema, so it lands in the first schema on
    // the path. `pg_temp` goes last, so a temporary table cannot shadow a
    // workspace table. The name is checked above, so quoting it is safe.
    transaction.batch_execute(&format!(
        "SET LOCAL search_path TO \"{schema}\", pg_catalog, pg_temp"
    ))?;
    let current: Option<String> = transaction
        .query_one("SELECT pg_catalog.current_schema()::pg_catalog.text", &[])?
        .try_get(0)?;
    if current.as_deref() != Some(schema) {
        return Err(MigrateError::SchemaNotCurrent);
    }
    transaction.batch_execute(&format!(
        "LOCK TABLE ONLY \"{schema}\".migration_lock IN EXCLUSIVE MODE"
    ))?;
    set_verifier_settings(&mut transaction)?;

    // Every catalog read and `meta` write names the workspace schema.
    let meta = format!("\"{schema}\".meta");
    let meta_layout = transaction.query_opt(
        "SELECT (SELECT pg_catalog.count(*) OPERATOR(pg_catalog.=) 2 \
                   FROM pg_catalog.pg_attribute a \
                   WHERE a.attrelid OPERATOR(pg_catalog.=) c.oid AND NOT a.attisdropped \
                     AND a.attname OPERATOR(pg_catalog.=) ANY (ARRAY['key', 'value']::pg_catalog.name[]) \
                     AND a.atttypid OPERATOR(pg_catalog.=) 'pg_catalog.text'::pg_catalog.regtype) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace \
             WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name \
               AND c.relname OPERATOR(pg_catalog.=) 'meta'::pg_catalog.name \
               AND c.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog.\"char\"",
        &[&schema],
    )?;
    let version = if let Some(layout) = meta_layout {
        if !layout.try_get::<_, bool>(0)? {
            return Err(MigrateError::SchemaCorrupt);
        }
        read_version(&mut transaction, &meta, None)?
    } else {
        let has_other_objects: bool = transaction
            .query_one(FRESH_SCHEMA_OBJECTS, &[&schema])?
            .try_get(0)?;
        if has_other_objects {
            return Err(MigrateError::SchemaNotEmpty);
        }
        0
    };
    if version > CURRENT_VERSION {
        return Err(MigrateError::Newer { found: version });
    }
    if (1..CURRENT_VERSION).contains(&version) {
        verify_schema(&mut transaction, schema, &meta, &version.to_string(), None)?;
    }
    let current_version = CURRENT_VERSION.to_string();
    if version < CURRENT_VERSION {
        transaction.batch_execute(&format!(
            "SET LOCAL search_path TO \"{schema}\", pg_catalog, pg_temp"
        ))?;
        if version == 0 {
            transaction.batch_execute(V1_SQL)?;
        }
        if version < 2 {
            transaction.batch_execute(V2_SQL)?;
        }
        if version < 3 {
            transaction.batch_execute(V3_SQL)?;
        }
        if version < 4 {
            transaction.batch_execute(&workspace_sql(V4_SQL, schema))?;
        }
        if version < 5 {
            transaction.batch_execute(&workspace_sql(V5_SQL, schema))?;
        }
        if version < 6 {
            transaction.batch_execute(&workspace_sql(V6_SQL, schema))?;
        }
        if version < FAVORITES_VERSION {
            transaction.batch_execute(&workspace_sql(FAVORITES_SQL, schema))?;
        }
        if version < 8 {
            transaction.batch_execute(&workspace_sql(V8_SQL, schema))?;
        }
        if version < ITEM_WAITS_VERSION {
            transaction.batch_execute(&workspace_sql(ITEM_WAITS_SQL, schema))?;
        }
        if version < EVENT_SCOPE_VERSION {
            transaction.batch_execute(&workspace_sql(EVENT_SCOPE_SQL, schema))?;
        }
        if version < TRGM_VERSION {
            transaction.batch_execute(&workspace_sql(TRGM_SQL, schema))?;
        }
        if version < TITLE_FOLD_VERSION {
            transaction.batch_execute(&workspace_sql(TITLE_FOLD_SQL, schema))?;
        }
        if version < BOARD_APPEARANCE_VERSION {
            transaction.batch_execute(&workspace_sql(BOARD_APPEARANCE_SQL, schema))?;
        }
        if version < PROJECT_MILESTONES_VERSION {
            transaction.batch_execute(&workspace_sql(PROJECT_MILESTONES_SQL, schema))?;
        }
        if version < PROJECT_APPEARANCE_VERSION {
            transaction.batch_execute(&workspace_sql(PROJECT_APPEARANCE_SQL, schema))?;
        }
        if version < OWNER_ASSIGNMENT_VERSION {
            transaction.batch_execute(&workspace_sql(OWNER_ASSIGNMENT_SQL, schema))?;
        }
        if version < 17 {
            transaction.batch_execute(&workspace_sql(BOARD_ORDER_SQL, schema))?;
        }
        transaction.batch_execute("SET LOCAL search_path TO pg_catalog, pg_temp")?;
        if version >= 1 {
            transaction.batch_execute("SET LOCAL log_parameter_max_length_on_error = 0")?;
            if !logging_is_safe(&transaction.query(LOG_SETTINGS, &[])?)? {
                return Err(MigrateError::ParameterLogging);
            }
            if (5..ITEM_WAITS_VERSION).contains(&version) {
                backfill_item_waits(&mut transaction, schema)?;
            }
            if (1..EVENT_SCOPE_VERSION).contains(&version) {
                backfill_event_scope(&mut transaction, schema)?;
            }
            if (5..TITLE_FOLD_VERSION).contains(&version) {
                backfill_title_fold(&mut transaction, schema)?;
            }
        }
        if version < TITLE_FOLD_VERSION {
            transaction.batch_execute(&workspace_sql(TITLE_FOLD_INDEX_SQL, schema))?;
        }
        if version == 0 {
            transaction.execute(
                &format!("INSERT INTO {meta} (key, value) VALUES ($1, $2), ('store_id', $3)"),
                &[&VERSION_KEY, &current_version, &StoreId::new().to_string()],
            )?;
        } else {
            transaction.execute(
                &format!(
                    "UPDATE {meta} SET value = $2 WHERE key COLLATE pg_catalog.\"C\" \
                         OPERATOR(pg_catalog.=) $1::pg_catalog.text"
                ),
                &[&VERSION_KEY, &current_version],
            )?;
        }
    }
    let store_id = verify_schema(&mut transaction, schema, &meta, &current_version, None)?;
    // A lock that ended is no lock: the drop of `transaction` rolls back.
    if ended() {
        return Err(MigrateError::LockEnded);
    }
    transaction
        .commit()
        .map_err(|error| MigrateError::CommitOutcomeUnknown {
            sqlstate: checked_sqlstate(&error),
        })?;
    Ok(MigrateOutcome {
        store_id,
        from_version: version,
    })
}

fn supported_server_version(version: &str) -> bool {
    version
        .parse::<u32>()
        .is_ok_and(|number| (170_000..180_000).contains(&number))
}

fn workspace_sql(sql: &str, schema: &str) -> String {
    sql.replace("\"__workspace__\"", &format!("\"{schema}\""))
}

#[derive(Serialize)]
struct BackfillWaitData {
    agent: AgentRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    asker: Option<AgentRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    questions: Option<Vec<WaitQuestion>>,
}

fn agent_ref_for_backfill(
    transaction: &mut impl Sql,
    schema: &str,
    id: &str,
) -> Result<Option<AgentRef>, MigrateError> {
    let row = transaction.query_opt(
        &format!("SELECT data FROM \"{schema}\".agents WHERE id OPERATOR(pg_catalog.=) $1"),
        &[&Hidden(&id)],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw: &str = row.try_get(0)?;
    let agent: Agent = serde_json::from_str(raw).map_err(|_| MigrateError::SchemaCorrupt)?;
    Ok(Some(AgentRef::from(&agent)))
}

/// Backfills `item_waits` and `card.waits` from active single-wait columns on
/// `items` without changing `version`, `events`, or `store_id`.
fn backfill_item_waits(transaction: &mut impl Sql, schema: &str) -> Result<(), MigrateError> {
    let select = format!(
        "SELECT id, board_id, waiting_on, waiting_by, waiting_question, waiting_since, \
                    card, data, (SELECT change::pg_catalog.text FROM \"{schema}\".events e \
                    CROSS JOIN LATERAL pg_catalog.jsonb_path_query(e.data::pg_catalog.jsonb, \
                        '$.changes[*] ? (@.field == \"waiting_on\")') AS marker(change) \
                    WHERE e.item_id OPERATOR(pg_catalog.=) items.id \
                      AND e.kind OPERATOR(pg_catalog.=) ANY (ARRAY['item_updated', 'item_moved', \
                          'item_released']::pg_catalog.text[]) ORDER BY e.seq DESC LIMIT 1), number \
             FROM \"{schema}\".items \
             WHERE id OPERATOR(pg_catalog.>) $1 AND waiting_on IS NOT NULL \
             ORDER BY id LIMIT 1"
    );
    let mut cursor = String::new();
    while let Some(row) = transaction.query_opt(&select, &[&Hidden(&cursor)])? {
        let id_s: &str = row.try_get(0)?;
        let board_s: &str = row.try_get(1)?;
        let on_s: &str = row.try_get(2)?;
        let by_s: Option<&str> = row.try_get(3)?;
        let q_col: Option<&str> = row.try_get(4)?;
        let since_col: Option<i64> = row.try_get(5)?;
        let card_json: &str = row.try_get(6)?;
        let data_json: &str = row.try_get(7)?;
        let mut card: ItemCard =
            serde_json::from_str(card_json).map_err(|_| MigrateError::SchemaCorrupt)?;
        let mut detail: ItemDetail =
            serde_json::from_str(data_json).map_err(|_| MigrateError::SchemaCorrupt)?;
        let agent = match card.waiting_on.clone() {
            Some(agent) => agent,
            None => match agent_ref_for_backfill(transaction, schema, on_s)? {
                Some(agent) => agent,
                None => AgentRef {
                    id: on_s.parse().map_err(|_| MigrateError::SchemaCorrupt)?,
                    name: AgentName::parse("unknown").map_err(|_| MigrateError::SchemaCorrupt)?,
                    presence: None,
                },
            },
        };
        let asker = match card.waiting_by.clone() {
            Some(asker) => Some(asker),
            None => match by_s {
                Some(id) => agent_ref_for_backfill(transaction, schema, id)?,
                None => None,
            },
        };
        if agent.id.to_string() != on_s
            || asker.as_ref().map(|entry| entry.id.to_string()).as_deref() != by_s
            || card.id.to_string() != id_s
            || card.board_id.to_string() != board_s
        {
            return Err(MigrateError::SchemaCorrupt);
        }
        let wait_id = card.wait_id.unwrap_or_default();
        let question = card
            .waiting_question
            .clone()
            .or_else(|| q_col.map(str::to_owned))
            .unwrap_or_default();
        let since = card
            .waiting_since
            .or_else(|| since_col.map(Timestamp))
            .unwrap_or(card.updated_at);
        let change = row
            .try_get::<_, Option<&str>>(8)?
            .map(serde_json::from_str::<board_core::ItemChange>)
            .transpose()
            .map_err(|_| MigrateError::SchemaCorrupt)?;
        let target_expired = matches!(change,
            Some(board_core::ItemChange::WaitingOn { to: Some(snapshot), target_expired: true, .. })
                if snapshot.wait_id == card.wait_id && snapshot.agent.id == agent.id
                    && snapshot.asker.as_ref().map(|entry| entry.id) == asker.as_ref().map(|entry| entry.id)
                    && snapshot.question == question);
        let data = BackfillWaitData {
            agent: agent.clone(),
            asker: asker.clone(),
            questions: card.waiting_questions.clone(),
        };
        let wait_data = serde_json::to_string(&data).map_err(|_| MigrateError::SchemaCorrupt)?;
        let wait_id_s = wait_id.to_string();
        let agent_id_s = agent.id.to_string();
        let asker_id_s = asker.as_ref().map(|a| a.id.to_string());
        transaction.query_one(
            &format!(
                "INSERT INTO \"{schema}\".item_waits \
                 (wait_id, item_id, board_id, agent_id, asker_id, state, question, since, \
                  ended_at, ended_seq, ended_by, ended_comment, target_expired, data, item_number) \
                 VALUES ($1, $2, $3, $4, $5, 'active', $6, $7, NULL, NULL, NULL, NULL, $8, $9, $10) \
                 RETURNING wait_id"
            ),
            &[
                &Hidden(&wait_id_s),
                &Hidden(&id_s),
                &Hidden(&board_s),
                &Hidden(&agent_id_s),
                &Hidden(&asker_id_s),
                &Hidden(&question),
                &Hidden(&since.0),
                &Hidden(&i64::from(target_expired)),
                &Hidden(&wait_data),
                &Hidden(&row.try_get::<_, i64>(9)?),
            ],
        )?;
        let (question_preview, question_truncated) = wait_question_preview(&question);
        let question_count = card
            .waiting_questions
            .as_ref()
            .and_then(|q| u32::try_from(q.len()).ok());
        card.waiting_on = Some(agent.clone());
        card.waiting_by.clone_from(&asker);
        card.waiting_since = Some(since);
        card.waiting_question = Some(question);
        let entry = WaitCardEntry {
            wait_id,
            agent,
            asker,
            since,
            question_preview,
            question_truncated,
            question_count,
            target_expired,
        };
        card.wait_id = Some(wait_id);
        card.waits = vec![entry];
        detail.card.clone_from(&card);
        detail.active_waits.clear();
        let encoded_card = serde_json::to_string(&card).map_err(|_| MigrateError::SchemaCorrupt)?;
        let encoded_detail =
            serde_json::to_string(&detail).map_err(|_| MigrateError::SchemaCorrupt)?;
        transaction.query_one(
            &format!(
                "UPDATE \"{schema}\".items SET card = $1, data = $2, waiting_since = $4 \
                 WHERE id OPERATOR(pg_catalog.=) $3 RETURNING id"
            ),
            &[
                &Hidden(&encoded_card),
                &Hidden(&encoded_detail),
                &Hidden(&id_s),
                &Hidden(&since.0),
            ],
        )?;
        id_s.clone_into(&mut cursor);
    }
    Ok(())
}

/// The distinct boards of a stored event, in id order. An event that
/// does not decode has none, so no read selects it.
fn stored_scope(board: Option<&str>, kind: &str, data: &str) -> Vec<BoardId> {
    let decode = || {
        let board = board.map(str::parse::<BoardId>).transpose().ok()?;
        let body = EventBody::decode(kind, serde_json::from_str(data).ok()?).ok()??;
        Some(body.board_scope(board))
    };
    let mut scope = decode().unwrap_or_default();
    scope.sort_unstable();
    scope.dedup();
    scope
}

/// Writes the `event_scope_boards` rows of every stored event, in `seq`
/// order and in batches, so memory stays bounded. An event with an
/// empty scope gets no row. A row that exists is kept.
fn backfill_event_scope(transaction: &mut impl Sql, schema: &str) -> Result<(), MigrateError> {
    let select = format!(
        "SELECT seq, board_id, kind, data FROM \"{schema}\".events \
         WHERE seq OPERATOR(pg_catalog.>) $1 ORDER BY seq LIMIT {EVENT_SCOPE_BATCH}"
    );
    let insert = format!(
        "INSERT INTO \"{schema}\".event_scope_boards (seq, board_id) \
         SELECT u.seq, u.board FROM ROWS FROM (\
         pg_catalog.unnest($1::pg_catalog.int8[]), \
         pg_catalog.unnest($2::pg_catalog.text[])) AS u (seq, board) ON CONFLICT DO NOTHING"
    );
    let mut after = 0_i64;
    loop {
        let rows = transaction.query(&select, &[&Hidden(&after)])?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        let last: i64 = last.try_get(0)?;
        let (mut seqs, mut boards) = (Vec::new(), Vec::new());
        for row in &rows {
            let seq: i64 = row.try_get(0)?;
            let board: Option<&str> = row.try_get(1)?;
            let kind: &str = row.try_get(2)?;
            let data: &str = row.try_get(3)?;
            for board in stored_scope(board, kind, data) {
                seqs.push(seq);
                boards.push(board.to_string());
            }
        }
        if !seqs.is_empty() {
            transaction.query(&insert, &[&Hidden(&seqs), &Hidden(&boards)])?;
        }
        after = last;
    }
}

/// Populates `items.title_fold` with Rust Unicode lowercasing for existing rows
/// upgraded from schema versions 5 through 11.
fn backfill_title_fold(transaction: &mut impl Sql, schema: &str) -> Result<(), MigrateError> {
    let select = format!(
        "SELECT id, title FROM \"{schema}\".items \
         WHERE id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.>) $1::pg_catalog.text \
         ORDER BY id COLLATE pg_catalog.\"C\" LIMIT {EVENT_SCOPE_BATCH}"
    );
    let update = format!(
        "UPDATE \"{schema}\".items AS i \
         SET title_fold = u.title_fold \
         FROM ROWS FROM (\
             pg_catalog.unnest($1::pg_catalog.text[]), \
             pg_catalog.unnest($2::pg_catalog.text[])) AS u (id, title_fold) \
         WHERE i.id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) \
               u.id COLLATE pg_catalog.\"C\""
    );
    let mut after = String::new();
    loop {
        let rows = transaction.query(&select, &[&Hidden(&after)])?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut ids = Vec::with_capacity(rows.len());
        let mut folds = Vec::with_capacity(rows.len());
        let mut last = String::new();
        for row in rows {
            let id: String = row.try_get(0)?;
            let title: String = row.try_get(1)?;
            folds.push(title.to_lowercase());
            last.clone_from(&id);
            ids.push(id);
        }
        transaction.query(&update, &[&Hidden(&ids), &Hidden(&folds)])?;
        after = last;
    }
}

pub(crate) fn check_server_settings(transaction: &mut impl Sql) -> Result<(), MigrateError> {
    let settings = transaction.query_one(
        "SELECT pg_catalog.current_setting('server_version_num'), \
                pg_catalog.current_setting('server_encoding') \
                OPERATOR(pg_catalog.=) 'UTF8'::pg_catalog.text",
        &[],
    )?;
    if !supported_server_version(settings.try_get(0)?) {
        return Err(MigrateError::UnsupportedServerVersion);
    }
    let utf8: bool = settings.try_get(1)?;
    if !utf8 {
        return Err(MigrateError::UnsupportedEncoding);
    }
    Ok(())
}

pub(crate) fn set_verifier_settings(transaction: &mut impl Sql) -> Result<(), MigrateError> {
    transaction.batch_execute(
        "SET LOCAL search_path TO pg_catalog, pg_temp; SET LOCAL quote_all_identifiers TO off",
    )?;
    Ok(())
}

/// Takes `ACCESS SHARE` locks on the tables named in `facts`.
pub(crate) fn lock_runtime_tables(
    transaction: &mut impl Sql,
    schema: &str,
    facts: &[&str],
) -> Result<(), MigrateError> {
    let tables = facts
        .iter()
        .flat_map(|set| set.lines())
        .filter_map(|fact| fact.strip_prefix("table|")?.split_once('|'))
        .filter(|&(table, _)| !matches!(table, "board_slug_locks" | "item_key_locks"))
        .map(|(table, _)| format!("ONLY \"{schema}\".\"{table}\""))
        .collect::<Vec<_>>()
        .join(", ");
    transaction.batch_execute(&format!("LOCK TABLE {tables} IN ACCESS SHARE MODE"))?;
    Ok(())
}

/// The stored schema version in `meta`, which is at least 1. With
/// `meta_oid`, only a row of that relation counts, and its version must use
/// canonical decimal spelling.
pub(crate) fn read_version(
    transaction: &mut impl Sql,
    meta: &str,
    meta_oid: Option<u32>,
) -> Result<i64, MigrateError> {
    let rows = transaction.query(
        &format!(
            "SELECT value FROM {meta} WHERE key COLLATE pg_catalog.\"C\" \
                 OPERATOR(pg_catalog.=) $1::pg_catalog.text \
             AND ($2::pg_catalog.oid IS NULL OR tableoid OPERATOR(pg_catalog.=) $2::pg_catalog.oid)"
        ),
        &[&VERSION_KEY, &meta_oid],
    )?;
    let [row] = rows.as_slice() else {
        return Err(MigrateError::VersionUnreadable);
    };
    let value: &str = row
        .try_get(0)
        .map_err(|_| MigrateError::VersionUnreadable)?;
    let version = value
        .parse::<i64>()
        .ok()
        .filter(|&version| version >= 1)
        .ok_or(MigrateError::VersionUnreadable)?;
    if meta_oid.is_some() && value != version.to_string() {
        return Err(MigrateError::SchemaCorrupt);
    }
    Ok(version)
}

/// Checks the workspace against the facts of `version` and returns its
/// `store_id`. With `meta_oid`, only rows of that relation count, so a `meta`
/// name that moved to another relation reads as corrupt.
pub(crate) fn verify_schema(
    transaction: &mut impl Sql,
    schema: &str,
    meta: &str,
    version: &str,
    meta_oid: Option<u32>,
) -> Result<StoreId, MigrateError> {
    let assignments = matches!(version, "16" | "17");
    let milestones = matches!(version, "14" | "15") || assignments;
    let title_fold = milestones || matches!(version, "12" | "13");
    let trgm = title_fold || version == TRGM_VERSION.to_string();
    let scope = trgm || version == EVENT_SCOPE_VERSION.to_string();
    let waits = scope || version == ITEM_WAITS_VERSION.to_string();
    let favorites = waits || matches!(version, "7" | "8");
    let (query, facts) = match version {
        "1" => (V1_CATALOG_FACTS, &SCHEMA_FACTS[..1]),
        "2" => (V2_CATALOG_FACTS, &SCHEMA_FACTS[..2]),
        "3" => (V3_CATALOG_FACTS, &SCHEMA_FACTS[..3]),
        "4" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..4]),
        "5" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..5]),
        "6" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..6]),
        "7" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..7]),
        "8" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..8]),
        "9" => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..9]),
        "17" => (V4_CATALOG_FACTS, SCHEMA_FACTS),
        _ if milestones => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..11]),
        _ if scope => (V4_CATALOG_FACTS, &SCHEMA_FACTS[..10]),
        _ => return Err(MigrateError::SchemaCorrupt),
    };
    let mut rows = transaction.query(query, &[&schema])?;
    if version == "17" {
        rows.extend(transaction.query(catalog_facts!("'agent_board_order'"), &[&schema])?);
    }
    if milestones {
        rows.extend(transaction.query(catalog_facts!("'project_milestones'"), &[&schema])?);
        let body = PROJECT_MILESTONES_SQL
            .split("$milestone$")
            .nth(1)
            .ok_or(MigrateError::SchemaCorrupt)?;
        let body = workspace_sql(body, schema);
        rows.extend(transaction.query(MILESTONES_GUARD_FACTS, &[&schema, &body])?);
    }
    if scope {
        rows.extend(transaction.query(catalog_facts!("'event_scope_boards'"), &[&schema])?);
    }
    if waits {
        rows.extend(transaction.query(catalog_facts!("'item_waits'"), &[&schema])?);
    }
    if favorites {
        rows.extend(transaction.query(catalog_facts!("'favorites'"), &[&schema])?);
    }
    if matches!(version, "4" | "5" | "6") || favorites {
        let body = V4_SQL
            .split("$guard$")
            .nth(1)
            .ok_or(MigrateError::SchemaCorrupt)?;
        let body = workspace_sql(body, schema);
        rows.extend(transaction.query(V4_GUARD_FACTS, &[&schema, &body])?);
    }
    if matches!(version, "5" | "6") || favorites {
        rows.extend(transaction.query(V5_CATALOG_FACTS, &[&schema])?);
        let body = |tag| {
            V5_SQL
                .split(tag)
                .nth(1)
                .map(|body| workspace_sql(body, schema))
                .ok_or(MigrateError::SchemaCorrupt)
        };
        rows.extend(transaction.query(
            V5_GUARD_FACTS,
            &[
                &schema,
                &body("$item_key$")?,
                &body("$comment_resolution$")?,
                &body("$workspace_write$")?,
                &body("$write_lock$")?,
                &body("$wiki_path$")?,
            ],
        )?);
    }
    let mut actual = rows
        .iter()
        .map(|row| row.try_get::<_, Vec<String>>(0))
        .collect::<Result<Vec<_>, _>>()?;
    // The items_title_trgm GIN index contains the pg_trgm extension's
    // namespace, which varies by installation. Verify it separately and
    // exclude it from the main string comparison.
    if trgm {
        actual.retain(|row| {
            !(matches!(row.first().map(String::as_str), Some("index" | "index key"))
                && row.get(1).map(String::as_str) == Some("items")
                && row.get(2).map(String::as_str) == Some("items_title_trgm"))
        });
        let idx_check = if title_fold {
            TITLE_FOLD_INDEX_CHECK
        } else {
            TRGM_INDEX_CHECK
        };
        let check_rows = transaction.query(idx_check, &[&schema])?;
        let valid: bool = check_rows
            .first()
            .ok_or(MigrateError::SchemaCorrupt)?
            .try_get::<_, bool>(0)
            .map_err(|_| MigrateError::SchemaCorrupt)?;
        if !valid {
            return Err(MigrateError::SchemaCorrupt);
        }
    }
    if title_fold {
        actual.retain(|row| {
            !(row.first().map(String::as_str) == Some("column")
                && row.get(1).map(String::as_str) == Some("items")
                && row.get(3).map(String::as_str) == Some("title_fold"))
        });
        let col_rows = transaction.query(TITLE_FOLD_COL_CHECK, &[&schema])?;
        let valid: bool = col_rows
            .first()
            .ok_or(MigrateError::SchemaCorrupt)?
            .try_get::<_, bool>(0)
            .map_err(|_| MigrateError::SchemaCorrupt)?;
        if !valid {
            return Err(MigrateError::SchemaCorrupt);
        }
    }
    let m_facts = if milestones {
        let att = actual
            .iter()
            .find(|r| {
                r.get(..4)
                    .is_some_and(|p| p[0] == "column" && p[1] == "items" && p[3] == "milestone_id")
            })
            .and_then(|r| r.get(2))
            .filter(|n| n.parse::<i16>().is_ok_and(|n| n >= 41))
            .ok_or(MigrateError::SchemaCorrupt)?;
        PROJECT_MILESTONES_FACTS.replace("41", att)
    } else {
        String::new()
    };
    if assignments
        && let Some(row) = actual.iter_mut().find(|r| {
            r.get(..4).is_some_and(|p| {
                p[0] == "column"
                    && p[1] == "items"
                    && p[3] == "owner_assigned_at"
                    && p[2].parse::<i16>().is_ok_and(|n| n >= 42)
            })
        })
    {
        row[2] = "42".into();
    }
    let mut expected: Vec<Vec<&str>> = facts
        .iter()
        .flat_map(|f| {
            if *f == PROJECT_MILESTONES_FACTS {
                m_facts.as_str()
            } else {
                *f
            }
            .trim()
            .lines()
        })
        .chain(assignments.then_some("column|items|42|owner_assigned_at|bigint|false||||"))
        .map(|line| line.split('|').collect())
        .collect();
    actual.sort_unstable();
    expected.sort_unstable();
    if actual.len() != expected.len()
        || !actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.iter().map(String::as_str).eq(expected))
    {
        return Err(MigrateError::SchemaCorrupt);
    }
    let rows = transaction.query(
        &format!(
            "SELECT key, value FROM {meta} WHERE key COLLATE pg_catalog.\"C\" \
            OPERATOR(pg_catalog.=) ANY (ARRAY['store_id', 'sqlite_schema', $1::pg_catalog.text]) \
            AND ($2::pg_catalog.oid IS NULL OR tableoid OPERATOR(pg_catalog.=) $2::pg_catalog.oid)"
        ),
        &[&VERSION_KEY, &meta_oid],
    )?;
    let sqlite_schema = match version {
        "17" => "54",
        "16" => "53",
        "15" => "52",
        "14" => "51",
        "13" => "50",
        _ if scope => "49",
        _ if waits || version == "8" => "48",
        "7" => "47",
        "6" => "45",
        "5" => "44",
        _ => "43",
    };
    let (mut store_id, mut sqlite_schema_valid, mut postgres_schema_valid) = (None, false, false);
    for row in &rows {
        match (row.try_get::<_, &str>(0), row.try_get::<_, &str>(1)) {
            (Ok("store_id"), Ok(value)) => store_id = value.parse::<StoreId>().ok(),
            (Ok("sqlite_schema"), Ok(value)) => sqlite_schema_valid = value == sqlite_schema,
            (Ok(VERSION_KEY), Ok(value)) => postgres_schema_valid = value == version,
            _ => (),
        }
    }
    if rows.len() != 3 || !sqlite_schema_valid || !postgres_schema_valid {
        return Err(MigrateError::SchemaCorrupt);
    }
    store_id.ok_or(MigrateError::SchemaCorrupt)
}

/// A plain lowercase identifier that needs no escape inside double quotes.
pub(crate) fn valid_schema_name(schema: &str) -> bool {
    let mut chars = schema.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && schema.len() <= 63
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_postgres_17_is_supported() {
        for version in ["170000", "170011", "179999"] {
            assert!(supported_server_version(version));
        }
        for version in ["160004", "169999", "180000", "180001", "", "not a number"] {
            assert!(!supported_server_version(version));
        }
        let error = MigrateError::UnsupportedServerVersion;
        assert_eq!(error.to_string(), "PostgreSQL 17 is required");
        assert_eq!(format!("{error:?}"), "UnsupportedServerVersion");
        assert!(std::error::Error::source(&error).is_none());
    }
}
