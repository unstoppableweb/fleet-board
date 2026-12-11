//! The PostgreSQL schema migrations of one workspace schema.
//!
//! The migrator role runs them. It owns the workspace schema. The runtime
//! role has no DDL privilege, so it cannot migrate. PostgreSQL migrations
//! have their own numbers, separate from SQLite's, in merge order.

use std::fmt;

use board_core::StoreId;
use postgres::{
    Config, IsolationLevel, Socket, Transaction,
    error::SqlState,
    tls::{MakeTlsConnect, TlsConnect},
};

const V1_SQL: &str = include_str!("../migrations/0001_replica_inputs.sql");

/// The schema version this code writes and reads.
pub const CURRENT_VERSION: i64 = 1;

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

const V1_CATALOG_FACTS: &str = r#"
WITH ported AS (
    SELECT c.oid, c.relname::pg_catalog.text AS name, c.relkind, c.relpersistence, c.relnamespace,
           c.relrowsecurity, c.relforcerowsecurity
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
    WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name
      AND c.relname OPERATOR(pg_catalog.=) ANY (ARRAY['meta', 'agents', 'events', 'messages', 'inbox_events']::pg_catalog.name[])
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
            Self::SchemaMissing => f.write_str("the workspace schema does not exist"),
            Self::SchemaNotEmpty => f.write_str("the workspace schema is not empty"),
            Self::SchemaCorrupt => f.write_str("the workspace schema is incomplete or corrupt"),
            Self::SchemaNotCurrent => {
                f.write_str("the session cannot use the workspace schema as its current schema")
            }
            Self::LockTimeout => f.write_str("migration lock wait timed out; retry the migration"),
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

/// Brings the workspace schema `schema` to [`CURRENT_VERSION`] in one
/// transaction. A fresh schema also gets its `store_id`. A schema at the
/// current version is left unchanged.
///
/// Opens a dedicated connection with `config` and `tls`. Requires PostgreSQL
/// 17 and UTF8 encoding. Provision the schema with an empty `migration_lock`
/// table owned by the migrator. Do not grant any privileges on that table to
/// runtime roles or `PUBLIC`. The 5 s lock timeout bounds each lock wait,
/// not total lock hold time. A lock wait can return [`MigrateError::LockTimeout`].
///
/// The schema owner (the migrating role) is trusted. The v1 verifier detects
/// accidental schema changes that would break the store at runtime. It does
/// not defend against a hostile owner. Rules, policies, table access method,
/// and inheritance are controlled by the owner.
pub fn migrate<T>(config: &Config, tls: T, schema: &str) -> Result<(), MigrateError>
where
    T: MakeTlsConnect<Socket> + 'static + Send,
    T::TlsConnect: Send,
    T::Stream: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    if !valid_schema_name(schema) {
        return Err(MigrateError::InvalidSchemaName);
    }
    let mut client = config.connect(tls)?;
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
        let rows = transaction.query(
            &format!(
                "SELECT value FROM {meta} WHERE key COLLATE pg_catalog.\"C\" \
                     OPERATOR(pg_catalog.=) $1::pg_catalog.text"
            ),
            &[&VERSION_KEY],
        )?;
        let [row] = rows.as_slice() else {
            return Err(MigrateError::VersionUnreadable);
        };
        row.try_get::<_, &str>(0)
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|&version| version >= 1)
            .ok_or(MigrateError::VersionUnreadable)?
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
    if version == 0 {
        transaction.batch_execute(&format!(
            "SET LOCAL search_path TO \"{schema}\", pg_catalog, pg_temp"
        ))?;
        transaction.batch_execute(V1_SQL)?;
        transaction.batch_execute("SET LOCAL search_path TO pg_catalog, pg_temp")?;
        transaction.execute(
            &format!("INSERT INTO {meta} (key, value) VALUES ($1, $2), ('store_id', $3)"),
            &[
                &VERSION_KEY,
                &CURRENT_VERSION.to_string(),
                &StoreId::new().to_string(),
            ],
        )?;
    }
    verify_v1_schema(&mut transaction, schema, &meta)?;
    transaction
        .commit()
        .map_err(|error| MigrateError::CommitOutcomeUnknown {
            sqlstate: checked_sqlstate(&error),
        })
}

fn supported_server_version(version: &str) -> bool {
    version
        .parse::<u32>()
        .is_ok_and(|number| (170_000..180_000).contains(&number))
}

pub(crate) fn check_server_settings(transaction: &mut Transaction<'_>) -> Result<(), MigrateError> {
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

pub(crate) fn set_verifier_settings(transaction: &mut Transaction<'_>) -> Result<(), MigrateError> {
    transaction.batch_execute(
        "SET LOCAL search_path TO pg_catalog, pg_temp; SET LOCAL quote_all_identifiers TO off",
    )?;
    Ok(())
}

pub(crate) fn verify_v1_schema(
    transaction: &mut Transaction<'_>,
    schema: &str,
    meta: &str,
) -> Result<StoreId, MigrateError> {
    let rows = transaction.query(V1_CATALOG_FACTS, &[&schema])?;
    let mut actual = rows
        .iter()
        .map(|row| row.try_get::<_, Vec<String>>(0))
        .collect::<Result<Vec<_>, _>>()?;
    let mut expected: Vec<Vec<&str>> = V1_FACTS
        .trim()
        .lines()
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
            OPERATOR(pg_catalog.=) ANY (ARRAY['store_id', 'sqlite_schema', $1::pg_catalog.text])"
        ),
        &[&VERSION_KEY],
    )?;
    let current_version = CURRENT_VERSION.to_string();
    let (mut store_id, mut sqlite_schema_valid, mut postgres_schema_valid) = (None, false, false);
    for row in &rows {
        match (row.try_get::<_, &str>(0), row.try_get::<_, &str>(1)) {
            (Ok("store_id"), Ok(value)) => store_id = value.parse::<StoreId>().ok(),
            (Ok("sqlite_schema"), Ok("43")) => sqlite_schema_valid = true,
            (Ok(VERSION_KEY), Ok(value)) => postgres_schema_valid = value == current_version,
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
