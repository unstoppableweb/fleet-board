//! Agent tokens in stored text (ARCHITECTURE §9): every TEXT column of the
//! schema with what the token pass does with it, and a read-only count of
//! the agent tokens in a database copy. The count reports numbers only:
//! never text, an id or a token.

use std::path::Path;

use board_core::{StoreId, secret::holds_token};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::Value;

use crate::{Result, db};
use Handling::{Json, Special, SpecialJson, Text};

/// What the token pass does with one TEXT column. The number is the place
/// in the pass's plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    /// Caller text, or a copy of it: rewritten in place.
    Text(u8),
    /// JSON: every string value and object key is read and rewritten.
    Json(u8),
    /// Text with a handler of its own (a key, a unique name, an agent name
    /// or its copy, a caller's session): counted, changed only as its place
    /// says.
    Special(u8),
    /// JSON with a handler of its own.
    SpecialJson(u8),
    /// Never read, for the reason given: it holds no caller text, or the
    /// pass leaves it out by design.
    Skip(&'static str),
}

impl Handling {
    /// The place number, or `None` for a skipped column.
    pub fn place(self) -> Option<u8> {
        match self {
            Self::Text(place)
            | Self::Json(place)
            | Self::Special(place)
            | Self::SpecialJson(place) => Some(place),
            Self::Skip(_) => None,
        }
    }

    fn json(self) -> bool {
        matches!(self, Self::Json(_) | Self::SpecialJson(_))
    }
}

const ID: Handling = Handling::Skip("an id or a list of ids");
const ENUM: Handling = Handling::Skip("one of a fixed set of values");
const HASH: Handling = Handling::Skip("a hash, a digest or a generated key");
const SLUG: Handling = Handling::Skip("a slug: a-z, 0-9 and '-' only");
const RANK: Handling = Handling::Skip("a rank: 0-9, A-Z and a-z only");
const DATE: Handling = Handling::Skip("a date");
const CURSOR: Handling = Handling::Skip("a store cursor");
const META: Handling = Handling::Skip("store metadata, not caller text");
// Place 26: only the local administrator sets channel specs, and an exec
// channel can pass a credential to a local harness on purpose.
const CHANNEL: Handling = Handling::Skip("a delivery channel spec (place 26, by design)");

/// Every column of the schema that is not INTEGER, by table and column.
/// [`schema_drift`] names each column that this list does not name, so a
/// new table or column must be placed, skipped or marked special here. It
/// also registers every table by name (model rule M2): [`count`] refuses a
/// table that it does not name, whatever its column types, so a new table
/// with only INTEGER columns gets one of them here as a skip.
pub const COLUMNS: &[(&str, &str, Handling)] = &[
    ("agent_board_order", "agent_id", ID),
    ("agent_board_order", "ids", ID),
    ("agents", "id", ID),
    ("agents", "name", Special(18)),
    ("agents", "token_sha256", HASH),
    ("agents", "kind", ENUM),
    ("agents", "display_name", Text(17)),
    ("agents", "harness", ENUM),
    ("agents", "harness_ref", Text(17)),
    ("agents", "state", ENUM),
    // Without the keys of `AGENT_DATA_SKIPS`.
    ("agents", "data", Json(17)),
    ("agents", "parent", ID),
    ("attachments", "id", ID),
    ("attachments", "board_id", ID),
    ("attachments", "item_id", ID),
    ("attachments", "comment_id", ID),
    ("attachments", "blob_key", HASH),
    ("attachments", "name", Text(16)),
    ("attachments", "content_type", Text(16)),
    ("attachments", "sha256", HASH),
    ("attachments", "uploader", ID),
    ("attachments", "uploader_name", Special(18)),
    ("blob_erasure_sources", "key", HASH),
    ("blob_erasure_sources", "comment_id", ID),
    ("blob_erasures", "key", HASH),
    ("board_aliases", "slug", SLUG),
    ("board_aliases", "board_id", ID),
    ("board_members", "board_id", ID),
    ("board_members", "agent_id", ID),
    ("board_members", "role", ENUM),
    ("board_watches", "board_id", ID),
    ("board_watches", "agent_id", ID),
    ("board_watches", "level", ENUM),
    ("boards", "id", ID),
    ("boards", "slug", SLUG),
    ("boards", "name", Text(14)),
    ("boards", "description", Text(14)),
    ("boards", "instructions", Text(14)),
    ("boards", "created_by", ID),
    ("boards", "data", Json(14)),
    ("comment_reaction_notices", "comment_id", ID),
    ("comment_reaction_notices", "agent", ID),
    ("comment_reaction_notices", "name", ENUM),
    ("comment_reactions", "item", ID),
    ("comment_reactions", "comment_id", ID),
    ("comment_reactions", "agent", ID),
    ("comment_reactions", "name", ENUM),
    ("comment_revisions", "comment_id", ID),
    ("comment_revisions", "body", Text(10)),
    ("comment_revisions", "mentions", Json(10)),
    ("comment_revisions", "editor", ID),
    ("comment_thread_participants", "root_id", ID),
    ("comment_thread_participants", "agent_id", ID),
    ("comments", "id", ID),
    ("comments", "item_id", ID),
    ("comments", "author", ID),
    ("comments", "author_name", Special(18)),
    // Without the name of each agent reference (`AGENT_REF_NAMES`).
    ("comments", "data", Json(9)),
    ("comments", "reply_to", ID),
    ("comments", "resolved_by", ID),
    ("comments", "resolved_by_comment", ID),
    ("comments", "edited_by", ID),
    ("comments", "deleted_by", ID),
    ("deliveries", "channel_id", ID),
    ("deliveries", "message_id", ID),
    ("deliveries", "state", ENUM),
    ("deliveries", "lane", ENUM),
    ("deliveries", "batch_key", HASH),
    ("deliveries", "batch_data", Json(21)),
    ("delivery_channels", "id", ID),
    ("delivery_channels", "agent", ID),
    ("delivery_channels", "state", ENUM),
    ("delivery_channels", "data", CHANNEL),
    ("delivery_channels", "pending_session", CHANNEL),
    ("delivery_channels", "repoint_refused", CHANNEL),
    ("events", "board_id", ID),
    ("events", "item_id", ID),
    ("events", "actor", ID),
    ("events", "actor_name", Special(18)),
    ("events", "kind", ENUM),
    ("events", "data", Json(24)),
    ("events", "project_id", ID),
    ("events", "from_project_id", ID),
    ("events", "actor_parent", ID),
    ("events", "via", ENUM),
    ("events", "surface", ENUM),
    ("events", "client_session", Special(25)),
    ("event_scope_boards", "board_id", ID),
    ("hook_cursors", "agent", ID),
    ("hook_cursors", "session", Special(25)),
    ("idempotency", "agent", ID),
    ("idempotency", "key", Special(23)),
    ("idempotency", "method", ENUM),
    ("idempotency", "fingerprint", HASH),
    ("idempotency", "result", Json(22)),
    ("idempotency", "cursor", CURSOR),
    ("idempotency", "inbox_cursor", CURSOR),
    ("inbox_events", "recipient", ID),
    ("inbox_events", "kind", ENUM),
    ("inbox_events", "data", Json(20)),
    ("inbox_overflow_items", "recipient", ID),
    ("inbox_overflow_items", "item", ID),
    ("inbox_overflow_items", "board_slug", SLUG),
    ("inbox_overflow_topics", "recipient", ID),
    ("inbox_overflow_topics", "topic", ENUM),
    ("instruction_revisions", "board", ID),
    ("instruction_revisions", "text", Text(15)),
    ("instruction_revisions", "created_by", ID),
    ("item_aliases", "board_id", ID),
    ("item_aliases", "item_id", ID),
    ("item_description_revisions", "item", ID),
    ("item_description_revisions", "text", Text(4)),
    ("item_description_revisions", "author", ID),
    ("item_fields", "item", ID),
    ("item_fields", "key", Special(5)),
    ("item_fields", "value", Special(5)),
    ("item_key_aliases", "board_id", ID),
    ("item_key_aliases", "key", Special(3)),
    ("item_key_aliases", "item_id", ID),
    ("item_labels", "item_id", ID),
    ("item_labels", "label_id", ID),
    ("item_links", "item_id", ID),
    ("item_links", "data", Json(6)),
    ("item_links", "kind", ENUM),
    ("item_links", "target", Text(6)),
    ("item_pull_requests", "item", ID),
    ("item_pull_requests", "owner", Special(7)),
    ("item_pull_requests", "repo", Special(7)),
    ("item_relations", "kind", ENUM),
    ("item_relations", "a", ID),
    ("item_relations", "b", ID),
    ("item_relations", "data", Json(8)),
    ("item_relations", "created_by", ID),
    ("favorites", "agent", ID),
    ("favorites", "item", ID),
    ("item_subscribers", "item", ID),
    ("item_subscribers", "agent", ID),
    ("item_subscribers", "level", ENUM),
    ("item_waits", "wait_id", ID),
    ("item_waits", "item_id", ID),
    ("item_waits", "board_id", ID),
    ("item_waits", "agent_id", ID),
    ("item_waits", "asker_id", ID),
    ("item_waits", "state", ENUM),
    ("item_waits", "question", Text(1)),
    ("item_waits", "ended_by", ID),
    ("item_waits", "ended_comment", ID),
    ("item_waits", "data", Json(2)),
    ("items", "id", ID),
    ("items", "board_id", ID),
    ("items", "kind", ENUM),
    ("items", "status_id", ID),
    ("items", "key", Special(3)),
    ("items", "key_fingerprint", Special(3)),
    ("items", "title", Text(1)),
    ("items", "description", Text(1)),
    ("items", "owner", ID),
    ("items", "rank", RANK),
    ("items", "project_id", ID),
    ("items", "milestone_id", ID),
    ("items", "parent_id", ID),
    ("items", "created_by", ID),
    ("items", "created_by_name", Special(18)),
    // Both without the name of each agent reference (`AGENT_REF_NAMES`).
    ("items", "card", Json(2)),
    ("items", "data", Json(2)),
    ("items", "waiting_on", ID),
    ("items", "waiting_by", ID),
    ("items", "waiting_question", Text(1)),
    ("items", "due", DATE),
    ("labels", "id", ID),
    ("labels", "board_id", ID),
    ("labels", "name", Special(12)),
    ("labels", "name_fold", Special(12)),
    ("labels", "color", ENUM),
    ("labels", "description", Special(12)),
    ("labels", "group_id", ID),
    ("labels", "applies_to", ENUM),
    ("labels", "created_by", ID),
    ("labels", "data", SpecialJson(12)),
    ("mention_events", "item", ID),
    ("mention_events", "actor", ID),
    ("mention_events", "notice_agents", ID),
    ("mention_sources", "item", ID),
    ("mention_sources", "source_kind", ENUM),
    ("mention_sources", "saved_by", ID),
    ("mentions", "item", ID),
    ("mentions", "source_kind", ENUM),
    ("mentions", "source_id", ID),
    ("mentions", "agent", ID),
    ("messages", "id", ID),
    ("messages", "recipient", ID),
    ("messages", "sender", ID),
    ("messages", "thread", ID),
    ("messages", "subject", Text(19)),
    ("messages", "body", Text(19)),
    ("messages", "comment", ID),
    ("messages", "kind", ENUM),
    ("messages", "topic", ENUM),
    ("messages", "board", ID),
    ("messages", "item", ID),
    ("messages", "data", Json(19)),
    ("meta", "key", META),
    ("meta", "value", META),
    ("project_milestones", "id", ID),
    ("project_milestones", "project_id", ID),
    ("project_milestones", "name", Special(28)),
    ("project_milestones", "name_fold", Special(28)),
    ("settings", "key", META),
    // The inbox settings: `escalate_to` names an agent (place 18).
    ("settings", "value", SpecialJson(18)),
    ("statuses", "id", ID),
    ("statuses", "board_id", ID),
    ("statuses", "kind", ENUM),
    ("statuses", "name", Special(13)),
    ("statuses", "category", ENUM),
    ("statuses", "color", ENUM),
    ("statuses", "data", SpecialJson(13)),
    ("statuses", "role", ENUM),
    ("task_deps", "task", ID),
    ("task_deps", "depends_on", ID),
    ("wiki_pages", "id", ID),
    ("wiki_pages", "board_id", ID),
    ("wiki_pages", "path", Special(27)),
    ("wiki_pages", "markdown", Text(27)),
    ("wiki_revisions", "page_id", ID),
    ("wiki_revisions", "markdown", Text(27)),
    ("wiki_vault_usage", "board_id", ID),
];

/// The keys of `agents.data` (the stored agent record) that the place-17
/// walk leaves out, each with what holds it instead.
pub const AGENT_DATA_SKIPS: &[(&str, Handling)] = &[
    // The agent's name: counted as `agents.name`.
    ("name", Special(18)),
    // The parent's id and name.
    ("parent", Special(18)),
    // A copy of the delivery channel specs, as `delivery_channels.data`.
    ("delivery_channels", CHANNEL),
];

/// The JSON columns whose agent references (an object with an agent id
/// and its name, such as `created_by` or `author`) have the agent's name
/// left out of the walk: a copy of the agent name (place 18), counted as
/// `items.created_by_name` and `comments.author_name`.
pub const AGENT_REF_NAMES: &[(&str, &str)] =
    &[("items", "card"), ("items", "data"), ("comments", "data")];

/// How the schema of a database differs from [`COLUMNS`], as
/// `table.column` names.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drift {
    /// Columns that are not INTEGER and that [`COLUMNS`] does not name.
    pub unnamed: Vec<String>,
    /// Columns that [`COLUMNS`] names and the database does not have (an
    /// older schema).
    pub absent: Vec<String>,
}

/// Compares the schema of `conn` with [`COLUMNS`]. SQLite's own tables
/// (`sqlite_*`) are left out.
pub fn schema_drift(conn: &Connection) -> Result<Drift> {
    let mut statement = conn
        .prepare(
            // `table_xinfo` also lists generated columns, which `table_info` leaves out.
            "SELECT m.name, p.name, p.type FROM sqlite_master m, pragma_table_xinfo(m.name) p \
             WHERE m.type='table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )
        .map_err(db::error)?;
    let present = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(db::error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db::error)?;
    let named =
        |table: &str, column: &str| COLUMNS.iter().any(|&(t, c, _)| t == table && c == column);
    let unnamed = present
        .iter()
        .filter(|(table, column, kind)| {
            !kind.eq_ignore_ascii_case("INTEGER") && !named(table, column)
        })
        .map(|(table, column, _)| format!("{table}.{column}"))
        .collect();
    let absent = COLUMNS
        .iter()
        .filter(|&&(table, column, _)| !present.iter().any(|(t, c, _)| t == table && c == column))
        .map(|(table, column, _)| format!("{table}.{column}"))
        .collect();
    Ok(Drift { unnamed, absent })
}

/// The count for one column: numbers only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnCount {
    pub table: &'static str,
    pub column: &'static str,
    pub handling: Handling,
    /// Rows with a value in the column.
    pub scanned: u64,
    /// Rows whose value holds an agent token.
    pub matching: u64,
    /// The total bytes of the matching values.
    pub bytes: u64,
}

/// Why [`count`] refused a file. Its text is fixed: it never holds a path,
/// a table or column name, or SQLite's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The path is not a regular file (a named pipe, a device or a
    /// folder): refused before any read, so no read blocks.
    NotAFile,
    /// A `-wal`, `-journal` or `-shm` file is next to the copy: SQLite
    /// would read it (a `-journal` can be a hot rollback journal), and the
    /// immutable read skips it, so the count could miss stored text (model
    /// rule M1).
    Sidecar,
    /// Checking for a sidecar file gave an error other than "not found",
    /// so the copy cannot be shown to be self-contained (model rule M1).
    SidecarUnchecked,
    /// The opened file is not the file (device and inode) that the caller
    /// checked: the path changed after the check (model rule M3).
    Changed,
    /// No board `meta` row with a `store_id`, a schema version that this
    /// tool does not know, or a table of [`COLUMNS`] that is missing.
    NotABoardDatabase,
    /// The schema has a table that [`COLUMNS`] does not name (model rule
    /// M2).
    UnnamedTables,
    /// The schema has a column that [`COLUMNS`] does not name.
    UnnamedColumns,
    /// SQLite or the file system could not read the copy.
    Unreadable,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAFile => "refused: the database copy is not a regular file",
            Self::Sidecar => {
                "refused: the copy has a -wal, -journal or -shm file next to it; take the copy \
                 with the SQLite online backup (.backup), which leaves none"
            }
            Self::SidecarUnchecked => {
                "refused: cannot check for a -wal, -journal or -shm file next to the copy"
            }
            Self::Changed => {
                "refused: the database copy changed after it was checked; count it again"
            }
            Self::NotABoardDatabase => {
                "refused: the file is not a board database of a schema version this tool knows"
            }
            Self::UnnamedTables => {
                "refused: the database has tables this tool does not know; update the tool"
            }
            Self::UnnamedColumns => {
                "refused: the database has columns this tool does not know; update the tool"
            }
            Self::Unreadable => "the database copy cannot be read",
        })
    }
}

impl std::error::Error for Refused {}

/// Any read error as [`Refused::Unreadable`]: its text can hold a path or
/// a name.
fn unreadable<E>(_: E) -> Refused {
    Refused::Unreadable
}

/// The result of [`count`]: numbers only, never text, an id or a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    /// The database's schema version (`user_version`).
    pub schema_version: u32,
    /// Each column of [`COLUMNS`] that is read and that the database has.
    pub columns: Vec<ColumnCount>,
    /// The columns of [`COLUMNS`] that the database does not have.
    pub absent: Vec<String>,
    /// File scan: runs of text bytes in the database file that hold an
    /// agent token.
    pub file_runs: u64,
}

/// Counts the agent tokens in the database at `path`, which must be a copy:
/// it opens the file read-only, and never runs a migration or the writer.
/// `approved` is the metadata of the file that the caller checked: the
/// opened file must have its device and inode (model rule M3). The file
/// scan runs first, through that opened file, before SQLite opens the
/// path. Refuses a path that is not a regular file, a copy with a `-wal`,
/// `-journal` or `-shm` file or whose sidecar files cannot be checked, an
/// opened file that is not the approved file, a file that is not a board
/// database of a known schema version or without a table that [`COLUMNS`]
/// names, and a database with a table or column that [`COLUMNS`] does
/// not name.
pub fn count(path: &Path, approved: &std::fs::Metadata) -> std::result::Result<Count, Refused> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    if !std::fs::metadata(path).map_err(unreadable)?.is_file() {
        return Err(Refused::NotAFile);
    }
    // Model rule M1: only "not found" shows that a sidecar is absent.
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => return Err(Refused::Sidecar),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Refused::SidecarUnchecked),
        }
    }
    // Non-blocking: a named pipe put in its place cannot block the open.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(path)
        .map_err(unreadable)?;
    let opened = file.metadata().map_err(unreadable)?;
    if !opened.is_file() {
        return Err(Refused::NotAFile);
    }
    // Model rule M3: before any byte is read.
    if (opened.dev(), opened.ino()) != (approved.dev(), approved.ino()) {
        return Err(Refused::Changed);
    }
    let file_runs = file_runs(file).map_err(unreadable)?;
    // Immutable: no lock, and SQLite makes no -wal or -shm file, also for a
    // copy whose header is in WAL mode. Safe: no sidecar file (refused
    // above), so no WAL or journal content is skipped. SQLite opens the
    // path again: a path changed between the two opens is out of scope
    // (an adversarial local file system, ARCHITECTURE §9).
    let conn = Connection::open_with_flags(
        immutable_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(unreadable)?;
    let schema_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(unreadable)?;
    let store_id = conn
        .query_row("SELECT value FROM meta WHERE key='store_id'", [], |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .and_then(|id| id.parse::<StoreId>().ok());
    if store_id.is_none() || !(1..=db::CURRENT_SCHEMA_VERSION).contains(&schema_version) {
        return Err(Refused::NotABoardDatabase);
    }
    // Metadata alone is not a board database: require the named tables for this schema.
    let mut tables = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .map_err(unreadable)?
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(unreadable)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(unreadable)?;
    tables.sort();
    if !COLUMNS.iter().all(|(table, ..)| {
        tables
            .binary_search_by(|name| name.as_str().cmp(table))
            .is_ok()
            || (schema_version < db::WIKI_SCHEMA_VERSION
                && matches!(*table, "wiki_pages" | "wiki_revisions" | "wiki_vault_usage"))
            || (schema_version < db::ITEM_WAITS_SCHEMA_VERSION && *table == "item_waits")
            || (schema_version < db::FAVORITES_SCHEMA_VERSION && *table == "favorites")
            || (schema_version < db::BOARD_ORDER_SCHEMA_VERSION && *table == "agent_board_order")
            || (schema_version < db::EVENT_SCOPE_BOARDS_SCHEMA_VERSION
                && *table == "event_scope_boards")
            || (schema_version < db::PROJECT_MILESTONES_SCHEMA_VERSION
                && *table == "project_milestones")
    }) {
        return Err(Refused::NotABoardDatabase);
    }
    // Model rule M2: every table by name, whatever its column types.
    if tables.iter().any(|name| {
        !name
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("sqlite_"))
            && !COLUMNS.iter().any(|&(table, ..)| table == name)
    }) {
        return Err(Refused::UnnamedTables);
    }
    let drift = schema_drift(&conn).map_err(unreadable)?;
    if !drift.unnamed.is_empty() {
        return Err(Refused::UnnamedColumns);
    }
    let mut columns = Vec::new();
    for &(table, column, handling) in COLUMNS {
        let name = format!("{table}.{column}");
        if handling.place().is_none() || drift.absent.contains(&name) {
            continue;
        }
        let mut statement = conn
            .prepare(&format!(
                "SELECT \"{column}\" FROM \"{table}\" WHERE \"{column}\" IS NOT NULL"
            ))
            .map_err(unreadable)?;
        let mut rows = statement.query([]).map_err(unreadable)?;
        let mut counted = ColumnCount {
            table,
            column,
            handling,
            scanned: 0,
            matching: 0,
            bytes: 0,
        };
        while let Some(row) = rows.next().map_err(unreadable)? {
            let (ValueRef::Text(bytes) | ValueRef::Blob(bytes)) =
                row.get_ref(0).map_err(unreadable)?
            else {
                continue;
            };
            counted.scanned += 1;
            if value_holds_token(
                &String::from_utf8_lossy(bytes),
                handling.json(),
                (table, column),
            ) {
                counted.matching += 1;
                counted.bytes += bytes.len() as u64;
            }
        }
        columns.push(counted);
    }
    Ok(Count {
        schema_version,
        columns,
        absent: drift.absent,
        file_runs,
    })
}

/// `path` as an SQLite URI that opens it immutable. Each byte other than
/// `[A-Za-z0-9/._~-]` is percent-encoded, so `?`, `#` and `%` in a folder
/// name stay part of the path.
fn immutable_uri(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/._~-".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Whether a stored value holds an agent token. JSON is parsed and each
/// string value and object key is read on its own: the raw JSON writes a
/// line break as two characters, so a token split by one is not found
/// there. A value that does not parse is read as text. In `agents.data`,
/// the keys of [`AGENT_DATA_SKIPS`] are left out, and in the columns of
/// [`AGENT_REF_NAMES`] the name of each agent reference.
fn value_holds_token(text: &str, json: bool, place: (&str, &str)) -> bool {
    if json && let Ok(mut value) = serde_json::from_str::<Value>(text) {
        if place == ("agents", "data")
            && let Value::Object(map) = &mut value
        {
            for (key, _) in AGENT_DATA_SKIPS {
                map.remove(*key);
            }
        }
        if AGENT_REF_NAMES.contains(&place) {
            board_core::visit_agent_refs_mut(&mut value, |agent| {
                agent.remove("name");
            });
        }
        return json_holds_token(&value);
    }
    holds_token(text)
}

pub(crate) fn json_holds_token(value: &Value) -> bool {
    match value {
        // A string that is itself JSON (a stored payload) is read both ways.
        Value::String(text) => {
            holds_token(text)
                || (text.starts_with(['{', '['])
                    && serde_json::from_str::<Value>(text).is_ok_and(|v| json_holds_token(&v)))
        }
        Value::Array(values) => values.iter().any(json_holds_token),
        Value::Object(map) => map
            .iter()
            .any(|(key, value)| holds_token(key) || json_holds_token(value)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// The runs of text bytes in `file` (cut at control bytes other
/// than tabs, line and page breaks) that hold an agent token. A token that
/// SQLite splits across an overflow page is not found here: the table walk
/// reads it.
fn file_runs(mut file: std::fs::File) -> std::io::Result<u64> {
    use std::io::Read as _;
    // shortcut: reads the whole file into memory; stream it if a copy grows past a few GB.
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let cut = |byte: &u8| {
        (*byte < 0x20 && !matches!(*byte, b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)) || *byte == 0x7F
    };
    Ok(bytes
        .split(cut)
        .filter(|run| holds_token(&String::from_utf8_lossy(run)))
        .count() as u64)
}
