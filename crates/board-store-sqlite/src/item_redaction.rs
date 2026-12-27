//! Item and board deletes redact the text that they remove.
//!
//! `delete_item` (with the post-order delete of its descendants) and
//! `delete_board` remove the rows of the deleted items, and with them their
//! comments, revisions, fields and links. The store never deletes events, so
//! without this step every stored copy of that text would stay: event
//! payloads, keyed results, notices and their copies. A [`Removal`] collects
//! what a delete removes before the cascade, and clears the stored copies at
//! the end of the same transaction, with the comment-delete rules of the comment edit and delete work:
//! seq, kind and order of every event stay; a rewritten event gets the
//! `redacted` marker; the `item_deleted` and `board_deleted` events are the
//! audit record and hold no text (ARCHITECTURE §5, "What an item or board
//! delete clears").
//!
//! The work is bounded. It reads the events of the deleted items (the
//! `events_item` index), of the items that are linked to them or that their
//! own events name, of each board that they were on (`events_board`), of
//! the items whose events on those boards name a deleted item, and the
//! events that this transaction wrote. It reads each keyed result, notice, private
//! inbox event and frozen delivery batch at most once, keeps only the rows
//! that name a removed or linked id, and parses only those.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use board_core::{
    BoardId, DELETED_COMMENT_TEXT, DeliverySummary, EventBody, InboxEvent, ItemId, Message,
    inbox::{DELETED_BOARD_TEXT, DELETED_ITEM_TEXT},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use crate::{
    Result, attachments,
    db::{self, Mutation},
};

/// The title that a deleted item's stored copies show.
pub(crate) const DELETED_ITEM_TITLE: &str = "(deleted item)";
/// The name that a deleted board's stored copies show.
pub(crate) const DELETED_BOARD_NAME: &str = "(deleted board)";
/// The name that a deleted project's milestone copies show.
pub(crate) const DELETED_MILESTONE_NAME: &str = "(deleted milestone)";
/// Fields next to a deleted item or comment that come from its text: the
/// mention outcome of a keyed add or edit result.
const TEXT_SIBLINGS: &[&str] = &[
    "mentioned",
    "unresolved_mentions",
    "unresolved_omitted",
    "not_subscribed",
    "mention_notices",
];

/// What an item or board delete removes, collected before the cascade.
pub(crate) struct Removal {
    items: HashSet<String>,
    comments: HashSet<String>,
    boards: HashSet<String>,
    /// Boards whose events can hold a copy of a deleted item: every board
    /// that a deleted item had an event on, and a deleted board.
    scan_boards: BTreeSet<String>,
    /// Items that stay and were linked to a deleted item (dependencies,
    /// relations, parent, project and tasks), read before the cascade. Their
    /// events and notices can quote a deleted item.
    linked: HashSet<String>,
    /// The blob keys of the deleted items' attachments.
    blob_keys: BTreeSet<String>,
    /// Where each deleted item was, from its own events in seq order: a
    /// notice about another item finds its quote of a deleted title by
    /// these ids at the notice's source seq, never by a slug.
    held: HashMap<String, Vec<Held>>,
    /// The newest event before this delete wrote its own.
    start_seq: i64,
    /// The id that owns the blob erasure records (the deleted item or board).
    source: String,
}

/// A deleted item's board, number, key and title after one of its own
/// events.
struct Held {
    seq: i64,
    board: String,
    number: u64,
    key: Option<String>,
    title: String,
}

impl Held {
    /// Whether `reference` (`slug#number` or `slug/key`, with any slug) is
    /// this item's number or key. A slug holds no `/` or `#` and a key can
    /// hold `/`, so the first separator ends the slug (R4-D01).
    fn is_reference(&self, reference: &str) -> bool {
        let number = reference
            .split_once('#')
            .is_some_and(|(slug, number)| is_slug(slug) && number == self.number.to_string());
        let key = reference
            .split_once('/')
            .is_some_and(|(slug, key)| is_slug(slug) && self.key.as_deref() == Some(key));
        number || key
    }
}

/// Whether `text` is a board slug (it can be one that the board no longer
/// has).
fn is_slug(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// A stored event that the delete rewrites: a deleted item's own event, or
/// one that names a removed id.
struct Found {
    own: bool,
    item: Option<String>,
    data: String,
}

/// What a delete reads before it writes anything: the newest event (the
/// events after it are the delete's own) and the items that stay linked to
/// the deleted ones although the delete unlinks them first (a project's
/// detached tasks).
pub(crate) struct Start {
    seq: i64,
    linked: Vec<String>,
}

impl Start {
    pub(crate) fn read(conn: &Connection) -> Result<Self> {
        let seq = conn
            .query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |row| {
                row.get(0)
            })
            .map_err(db::error)?;
        Ok(Self {
            seq,
            linked: Vec::new(),
        })
    }

    pub(crate) fn with_linked(mut self, linked: Vec<String>) -> Self {
        self.linked = linked;
        self
    }
}

/// How many rows each step rewrote (for the scratch timings).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Redacted {
    pub(crate) events: usize,
    pub(crate) keyed_results: usize,
    pub(crate) notices: usize,
    pub(crate) inbox_events: usize,
    pub(crate) deliveries: usize,
    pub(crate) relations: usize,
    pub(crate) item_rows: usize,
}

/// Reads one column of strings for one bound value.
fn strings(conn: &Connection, sql: &str, value: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare_cached(sql).map_err(db::error)?;
    statement
        .query_map([value], |row| row.get::<_, Option<String>>(0))
        .map_err(db::error)?
        .filter_map(std::result::Result::transpose)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db::error)
}

/// A JSON array of ids, for a `json_each` bound parameter.
fn id_array<'a>(ids: impl IntoIterator<Item = &'a String>) -> String {
    Value::Array(ids.into_iter().cloned().map(Value::String).collect()).to_string()
}

/// Each id-shaped token in `text` (three lowercase letters, `_`, and 26
/// lowercase base32hex characters): one linear pass.
fn id_tokens(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'_')
        .filter_map(move |(at, _)| {
            let begin = at.checked_sub(3)?;
            let end = at.checked_add(27)?;
            (end <= bytes.len()
                && bytes[begin..at].iter().all(u8::is_ascii_lowercase)
                && bytes[at + 1..end]
                    .iter()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()))
            .then(|| text.get(begin..end))
            .flatten()
        })
}

impl Removal {
    /// Collects what deleting `items` (and `board`, for a board delete)
    /// removes. Call it before any row is deleted.
    pub(crate) fn collect(
        conn: &Connection,
        items: &[ItemId],
        board: Option<BoardId>,
        source: String,
        start: Start,
    ) -> Result<Self> {
        let item_ids = items
            .iter()
            .map(ToString::to_string)
            .collect::<HashSet<_>>();
        let mut removal = Self {
            items: HashSet::new(),
            comments: HashSet::new(),
            boards: board.iter().map(ToString::to_string).collect(),
            scan_boards: board.iter().map(ToString::to_string).collect(),
            linked: HashSet::new(),
            blob_keys: BTreeSet::new(),
            held: HashMap::new(),
            start_seq: start.seq,
            source,
        };
        for item in &item_ids {
            removal.comments.extend(strings(
                conn,
                "SELECT id FROM comments WHERE item_id=?",
                item,
            )?);
            removal.scan_boards.extend(strings(
                conn,
                "SELECT DISTINCT board_id FROM events WHERE item_id=?",
                item,
            )?);
            removal.scan_boards.extend(strings(
                conn,
                "SELECT board_id FROM items WHERE id=?",
                item,
            )?);
            removal.blob_keys.extend(strings(
                conn,
                "SELECT DISTINCT blob_key FROM attachments WHERE item_id=?",
                item,
            )?);
            for sql in [
                "SELECT depends_on FROM task_deps WHERE task=?",
                "SELECT task FROM task_deps WHERE depends_on=?",
                "SELECT b FROM item_relations WHERE a=?",
                "SELECT a FROM item_relations WHERE b=?",
                "SELECT parent_id FROM items WHERE id=?",
                "SELECT project_id FROM items WHERE id=?",
                "SELECT id FROM items WHERE project_id=?",
            ] {
                removal.linked.extend(strings(conn, sql, item)?);
            }
        }
        removal.linked.extend(start.linked);
        removal.linked.retain(|id| !item_ids.contains(id));
        removal.items = item_ids;
        Ok(removal)
    }

    /// Clears every stored copy of the removed text. Call it after the rows
    /// are deleted and after the delete emitted its own events, in the same
    /// transaction. The events that this transaction wrote are written with
    /// no text (and no marker), in the store and in the outcome that the
    /// writer publishes.
    pub(crate) fn apply(mut self, m: &mut Mutation<'_>) -> Result<Redacted> {
        let mut done = Redacted::default();
        let rewritten = self.redact_events(m.conn)?;
        done.events = rewritten.len();
        refresh_outcome_events(m, &rewritten)?;
        let deletion = Deletion {
            at: serde_json::to_value(m.ctx.now).map_err(db::json_error)?,
            by: m
                .ctx
                .actor
                .as_agent()
                .map(serde_json::to_value)
                .transpose()
                .map_err(db::json_error)?,
        };
        done.keyed_results = self.redact_keyed_results(m.conn, &deletion)?;
        done.notices = self.redact_messages(m.conn)?;
        done.inbox_events = self.redact_inbox_events(m)?;
        done.deliveries = self.redact_deliveries(m.conn)?;
        done.relations = self.redact_relations(m.conn)?;
        done.item_rows = self.redact_item_rows(m.conn)?;
        for board in &self.boards {
            m.conn
                .execute("DELETE FROM instruction_revisions WHERE board=?", [board])
                .map_err(db::error)?;
        }
        self.record_blob_erasures(m)?;
        // A delete removes text: the writer raises the redaction generation
        // around its commit and truncates the WAL after it.
        m.checkpoint = true;
        Ok(done)
    }

    /// Whether `text` names a removed item, comment or board.
    fn names_removed(&self, text: &str) -> bool {
        id_tokens(text).any(|token| {
            self.items.contains(token)
                || self.comments.contains(token)
                || self.boards.contains(token)
        })
    }

    /// Whether `text` can quote a deleted item's title: it names a linked
    /// item (a duplicate notice), or it is a member-removed notice (its body
    /// lists titles).
    fn may_quote(&self, text: &str) -> bool {
        !self.items.is_empty()
            && (text.contains("member_removed")
                || id_tokens(text).any(|token| self.linked.contains(token)))
    }

    fn is_item(&self, value: Option<&Value>) -> bool {
        value
            .and_then(Value::as_str)
            .is_some_and(|id| self.items.contains(id))
    }

    fn is_comment(&self, value: Option<&Value>) -> bool {
        value
            .and_then(Value::as_str)
            .is_some_and(|id| self.comments.contains(id))
    }

    fn is_board(&self, value: Option<&Value>) -> bool {
        value
            .and_then(Value::as_str)
            .is_some_and(|id| self.boards.contains(id))
    }

    /// Whether `value` is a copy of a deleted item (an object with its id
    /// and a title).
    fn is_removed_item(&self, value: &Value) -> bool {
        self.is_item(value.get("id")) && value.get("title").is_some_and(Value::is_string)
    }

    /// Whether `value` is a copy of a comment of a deleted item (its id and
    /// a body).
    fn is_removed_comment(&self, value: &Value) -> bool {
        self.is_comment(value.get("id")) && value.get("body").is_some_and(Value::is_string)
    }

    /// Redacts one stored JSON value in place. `own`: the value is a deleted
    /// item's own event, so its top-level change entries and move message go
    /// too. Returns whether it changed anything.
    pub(crate) fn scrub(&self, value: &mut Value, own: bool) -> bool {
        let mut changed = self.scrub_value(value);
        if own && let Value::Object(map) = value {
            changed |= scrub_item_siblings(map);
        }
        changed
    }

    fn scrub_value(&self, value: &mut Value) -> bool {
        match value {
            Value::Object(map) => {
                let mut changed = false;
                // A comment of a deleted item, as in a comment delete.
                if self.is_comment(map.get("id")) && map.get("body").is_some_and(Value::is_string) {
                    let done = map.get("redacted").and_then(Value::as_bool) == Some(true)
                        && map.get("body").and_then(Value::as_str) == Some(DELETED_COMMENT_TEXT);
                    if !done {
                        map.insert(
                            "body".into(),
                            Value::String(DELETED_COMMENT_TEXT.to_owned()),
                        );
                        for key in ["mentions", "structured", "attachments"] {
                            map.remove(key);
                        }
                        map.insert("redacted".into(), Value::Bool(true));
                        changed = true;
                    }
                }
                // A deleted item: a card, a detail, a snapshot, a related
                // item or a dependency reference (each has an id and a title).
                if self.is_item(map.get("id")) && map.get("title").is_some_and(Value::is_string) {
                    changed |= scrub_item_object(map);
                }
                // A milestone or projected task card milestone of a deleted project.
                if self.is_item(map.get("project_id")) {
                    if map
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with(board_core::MilestoneId::PREFIX))
                        && map.get("name").is_some_and(Value::is_string)
                    {
                        changed |= set_string(map, "name", DELETED_MILESTONE_NAME);
                    }
                    if let Some(Value::Object(ms)) = map.get_mut("milestone") {
                        changed |= set_string(ms, "name", DELETED_MILESTONE_NAME);
                    }
                }
                // A deleted board: a board or its summary.
                if self.is_board(map.get("id")) && map.contains_key("slug") {
                    changed |= set_string(map, "name", DELETED_BOARD_NAME);
                    changed |= clear_string(map, "description");
                    changed |= clear_string(map, "instructions");
                    changed |= map.remove("icon").is_some();
                    changed |= map.remove("color").is_some();
                }
                if self.is_board(map.get("board").and_then(|board| board.get("id")))
                    && let Some(Value::Array(changes)) = map.get_mut("changes")
                {
                    let before = changes.len();
                    changes.retain(|change| {
                        !matches!(change["field"].as_str(), Some("icon" | "color"))
                    });
                    changed |= changes.len() != before;
                }
                // An attachment of a deleted item or comment.
                if map.contains_key("sha256")
                    && (self.is_item(map.get("item_id")) || self.is_comment(map.get("comment_id")))
                {
                    changed |= map.remove("path").is_some();
                    for (key, safe) in [
                        ("name", attachments::DELETED_ATTACHMENT_NAME),
                        ("content_type", attachments::DELETED_ATTACHMENT_TYPE),
                        ("sha256", attachments::DELETED_ATTACHMENT_SHA256),
                    ] {
                        changed |= set_string(map, key, safe);
                    }
                }
                // A waiting-on change that a deleted comment answered.
                if self.is_comment(map.get("comment"))
                    && crate::comment_edits::clear_event_answers(map)
                {
                    changed = true;
                }
                // A notice about a deleted item, comment or board, or its
                // copy (a message, its summary, a delivery message).
                if let Some(reference) = map.get("ref").filter(|value| value.is_object()) {
                    let text = if self.is_item(reference.get("item"))
                        || self.is_comment(reference.get("comment"))
                    {
                        Some(DELETED_ITEM_TEXT)
                    } else if self.is_board(reference.get("board")) {
                        Some(DELETED_BOARD_TEXT)
                    } else {
                        None
                    };
                    if let Some(text) = text {
                        if is_direct_message(map) {
                            // An agent's message about the item: its subject
                            // and body are the sender's text and stay; the
                            // item title that a delivery copied goes.
                            changed |= set_string(map, "item_title", DELETED_ITEM_TITLE);
                        } else {
                            changed |= scrub_notice_object(map, text);
                        }
                    }
                }
                let (mut removed_item, mut removed_comment) = (false, false);
                let field_change = is_field_change(map);
                for (_, child) in map
                    .iter_mut()
                    .filter(|(key, child)| !is_user_map(field_change, key, child))
                {
                    removed_item |= self.is_removed_item(child);
                    removed_comment |= self.is_removed_comment(child);
                    changed |= self.scrub_value(child);
                }
                // The text-derived siblings of a deleted item or comment:
                // the mention outcome of a keyed result, and the change
                // entries and move message of a result or event about it.
                // Next to a comment, every change entry goes (its mention
                // changes), as in a comment delete.
                if removed_item || removed_comment {
                    for key in TEXT_SIBLINGS {
                        changed |= map.remove(*key).is_some();
                    }
                }
                if removed_comment {
                    changed |= map.remove("changes").is_some();
                }
                if removed_item {
                    changed |= scrub_item_siblings(map);
                }
                changed
            }
            Value::Array(values) => values
                .iter_mut()
                .fold(false, |changed, child| self.scrub_value(child) | changed),
            _ => false,
        }
    }

    /// Replaces each quote of a deleted item's title in the body of each
    /// board notice in `value` (a notice about another item, or its copy).
    ///
    /// Only two notices quote an item other than their own `ref.item`: a
    /// member-removed notice lists claims, and a duplicate notice names the
    /// other item of the pair. Each quote is found by ids that the store
    /// recorded: the notice's `ref.board` and `ref.seq`, the event at that
    /// seq, and the deleted item's own events up to it. A slug is never
    /// resolved again, so a rename, a released or reused slug or a deleted
    /// board cannot hide a quote or point one at another board's item.
    /// The subject only
    /// quotes the notice's own item and stays, so it cannot grow past its
    /// 200-character limit (R3-D03); a body grows by at most 14 bytes for
    /// each of its quotes, far below its limit. An agent's message, a
    /// summary (built again from its notice) and the text of an item that
    /// stays keep their text (R2-D02, R2-D03).
    fn rewrite_quotes(&self, conn: &Connection, value: &mut Value) -> Result<bool> {
        match value {
            Value::Array(values) => values.iter_mut().try_fold(false, |changed, child| {
                Ok(self.rewrite_quotes(conn, child)? | changed)
            }),
            Value::Object(map) => {
                let mut changed = false;
                if map.get("kind").and_then(Value::as_str) == Some("notification")
                    && let Some(body) = self.notice_body(conn, map)?
                {
                    map.insert("body".into(), Value::String(body));
                    changed = true;
                }
                let field_change = is_field_change(map);
                map.iter_mut()
                    .filter(|(key, child)| !is_user_map(field_change, key, child))
                    .try_fold(changed, |changed, (_, child)| {
                        Ok(self.rewrite_quotes(conn, child)? | changed)
                    })
            }
            _ => Ok(false),
        }
    }

    /// The body of the notice `map` with each quote of a deleted title
    /// replaced, or `None` when it quotes none.
    fn notice_body(&self, conn: &Connection, map: &Map<String, Value>) -> Result<Option<String>> {
        let reference = map.get("ref");
        let (Some(body), Some(seq)) = (
            map.get("body").and_then(Value::as_str),
            reference
                .and_then(|reference| reference.get("seq"))
                .and_then(Value::as_i64),
        ) else {
            return Ok(None);
        };
        match map.get("topic").and_then(Value::as_str) {
            Some("member_removed") => Ok(reference
                .and_then(|reference| reference.get("board"))
                .and_then(Value::as_str)
                .and_then(|board| self.claims_without_deleted(body, board, seq))),
            Some("duplicate") => self.duplicate_without_deleted(conn, body, seq),
            _ => Ok(None),
        }
    }

    /// Each deleted item as it was after its newest own event at or before
    /// `seq`.
    fn held_at(&self, seq: i64) -> impl Iterator<Item = (&str, &Held)> {
        self.held.iter().filter_map(move |(item, states)| {
            states
                .iter()
                .rev()
                .find(|held| held.seq <= seq)
                .map(|held| (item.as_str(), held))
        })
    }

    /// A member-removed notice lists one claim on each line, `- web#7
    /// Title` or `- web/key Title`, with the slug that its board had then.
    /// A line is a deleted item's when that item was on the notice's board
    /// at the notice's seq with that number or key and that title: at one
    /// time, one item has a number or key on a board.
    fn claims_without_deleted(&self, body: &str, board: &str, seq: i64) -> Option<String> {
        let held = self
            .held_at(seq)
            .filter(|(_, held)| held.board == board)
            .map(|(_, held)| held)
            .collect::<Vec<_>>();
        if held.is_empty() {
            return None;
        }
        let mut changed = false;
        let lines = body
            .split('\n')
            .map(|line| {
                match line
                    .strip_prefix("- ")
                    .and_then(|claim| claim.split_once(' '))
                {
                    Some((reference, title))
                        if held
                            .iter()
                            .any(|held| held.title == title && held.is_reference(reference)) =>
                    {
                        changed = true;
                        format!("- {reference} {DELETED_ITEM_TITLE}")
                    }
                    _ => line.to_owned(),
                }
            })
            .collect::<Vec<_>>();
        changed.then(|| lines.join("\n"))
    }

    /// A duplicate notice quotes the other item of the pair after its own:
    /// `A was marked as a duplicate of B.` (the canonical last) or `A is now
    /// a duplicate of your B.` (the duplicate first). The event at the
    /// notice's seq says whether a deleted item was the canonical or the
    /// duplicate of that pair; its number and title at that seq must fill
    /// the quote's place exactly.
    fn duplicate_without_deleted(
        &self,
        conn: &Connection,
        body: &str,
        seq: i64,
    ) -> Result<Option<String>> {
        for (held, canonical) in self.duplicate_pair(conn, seq)? {
            let number = held.number;
            let rewritten = if canonical {
                body.strip_suffix(&format!("#{number} {}.", held.title))
                    .and_then(|head| head.rsplit_once(' '))
                    .filter(|(before, slug)| {
                        is_slug(slug) && before.ends_with(" was marked as a duplicate of")
                    })
                    .map(|(before, slug)| format!("{before} {slug}#{number} {DELETED_ITEM_TITLE}."))
            } else {
                body.split_once('#')
                    .filter(|(slug, _)| is_slug(slug))
                    .and_then(|(slug, rest)| {
                        rest.strip_prefix(&format!(
                            "{number} {} is now a duplicate of your ",
                            held.title
                        ))
                        .map(|tail| {
                            format!(
                                "{slug}#{number} {DELETED_ITEM_TITLE} is now a duplicate of your {tail}"
                            )
                        })
                    })
            };
            if rewritten.is_some() {
                return Ok(rewritten);
            }
        }
        Ok(None)
    }

    /// Each deleted item that the event at `seq` makes the canonical
    /// (`true`) or the duplicate (`false`) of a duplicate pair, as it was at
    /// that seq: the current `duplicate_of` or the relation that the event
    /// added, never a removed one (R4-D06).
    fn duplicate_pair(&self, conn: &Connection, seq: i64) -> Result<Vec<(&Held, bool)>> {
        let Some(data) = conn
            .prepare_cached("SELECT data FROM events WHERE seq=?")
            .map_err(db::error)?
            .query_row([seq], |row| row.get::<_, String>(0))
            .optional()
            .map_err(db::error)?
        else {
            return Ok(Vec::new());
        };
        // The redacted event: ids, kinds and numbers stay.
        let event: Value = db::decode(&data)?;
        Ok(self
            .held_at(seq)
            .filter_map(|(item, held)| {
                let canonical = event
                    .pointer("/item/duplicate_of/id")
                    .and_then(Value::as_str)
                    == Some(item)
                    || added_relation(&event, "duplicates", item);
                let duplicate = event.pointer("/item/id").and_then(Value::as_str) == Some(item)
                    && event.pointer("/item/duplicate_of").is_some()
                    || added_relation(&event, "duplicated_by", item);
                (canonical || duplicate).then_some((held, canonical))
            })
            .collect())
    }

    /// Whether a frozen copy of a notice (a delivery message: its `ref` and
    /// `topic`, no body) shows by ids that the notice was about this delete:
    /// its item, comment or board is removed, or it is a member-removed
    /// notice on a board that a deleted item was on at its seq, or a
    /// duplicate notice whose event makes a deleted item one of the pair
    /// (R4-D04).
    fn names_deletion(&self, conn: &Connection, copy: &Value) -> Result<bool> {
        if self.is_item(copy.pointer("/ref/item"))
            || self.is_comment(copy.pointer("/ref/comment"))
            || self.is_board(copy.pointer("/ref/board"))
        {
            return Ok(true);
        }
        let Some(seq) = copy.pointer("/ref/seq").and_then(Value::as_i64) else {
            return Ok(false);
        };
        Ok(match copy.get("topic").and_then(Value::as_str) {
            Some("member_removed") => copy
                .pointer("/ref/board")
                .and_then(Value::as_str)
                .is_some_and(|board| self.held_at(seq).any(|(_, held)| held.board == board)),
            Some("duplicate") => !self.duplicate_pair(conn, seq)?.is_empty(),
            _ => false,
        })
    }

    /// Marks each keyed copy of a removed item or comment as a tombstone
    /// (R2-D04): a card or a detail of a deleted item gets `deleted: true`,
    /// and a comment of a deleted item gets the `deleted_at` (and
    /// `deleted_by`) of a comment delete's tombstone, unless an earlier
    /// comment delete set them.
    fn mark_tombstones(&self, value: &mut Value, deletion: &Deletion) -> bool {
        match value {
            Value::Object(map) => {
                let mut changed = false;
                if self.is_item(map.get("id"))
                    && map.contains_key("status_id")
                    && map.get("deleted") != Some(&Value::Bool(true))
                {
                    map.insert("deleted".into(), Value::Bool(true));
                    changed = true;
                }
                // A deleted board (the full board, never its summary: only
                // the board holds `instructions`), as an item card (R4-D05).
                if self.is_board(map.get("id"))
                    && map.contains_key("instructions")
                    && map.get("deleted") != Some(&Value::Bool(true))
                {
                    map.insert("deleted".into(), Value::Bool(true));
                    changed = true;
                }
                if self.is_comment(map.get("id"))
                    && map.get("body").is_some_and(Value::is_string)
                    && map.get("deleted_at").is_none_or(Value::is_null)
                {
                    map.insert("deleted_at".into(), deletion.at.clone());
                    if let Some(by) = &deletion.by {
                        map.insert("deleted_by".into(), by.clone());
                    }
                    changed = true;
                }
                let field_change = is_field_change(map);
                map.iter_mut()
                    .filter(|(key, child)| !is_user_map(field_change, key, child))
                    .fold(changed, |changed, (_, child)| {
                        self.mark_tombstones(child, deletion) | changed
                    })
            }
            Value::Array(values) => values.iter_mut().fold(false, |changed, child| {
                self.mark_tombstones(child, deletion) | changed
            }),
            _ => false,
        }
    }

    /// Redacts a stored copy that can hold a notice (a keyed inbox read, an
    /// inbox event, a delivery batch): the removed objects and notices, and
    /// the quotes of a deleted title in a notice about another item.
    fn scrub_copy(&self, conn: &Connection, value: &mut Value) -> Result<bool> {
        let changed = self.scrub_value(value);
        Ok(self.rewrite_quotes(conn, value)? | changed)
    }

    /// Records where a deleted item was after its own event `seq` (the card
    /// in the event, before the redaction): its board, number, key and title.
    fn learn_position(&mut self, seq: i64, value: &Value) {
        let Some(card) = value.get("item") else {
            return;
        };
        let (Some(item), Some(board), Some(number), Some(title)) = (
            card.get("id")
                .and_then(Value::as_str)
                .filter(|id| self.items.contains(*id)),
            card.get("board_id").and_then(Value::as_str),
            card.get("number").and_then(Value::as_u64),
            card.get("title").and_then(Value::as_str),
        ) else {
            return;
        };
        let held = Held {
            seq,
            board: board.to_owned(),
            number,
            key: card.get("key").and_then(Value::as_str).map(str::to_owned),
            title: title.to_owned(),
        };
        self.held.entry(item.to_owned()).or_default().push(held);
    }

    /// Rewrites each stored event that holds removed text. Returns the
    /// rewritten seqs. An event from before this delete gets the marker; an
    /// event that this delete wrote is written with no text and no marker.
    fn redact_events(&mut self, conn: &Connection) -> Result<Vec<i64>> {
        // Only the rows to rewrite are kept: a deleted item's own events and
        // the events that name a removed id.
        let mut found = BTreeMap::<i64, Found>::new();
        for item in &self.items {
            self.visit_events(conn, &mut found, "item_id=?", item)?;
        }
        // The items that a deleted item's own events name (a dependent, a
        // relation, a project's task): they can copy its title in their own
        // events, also after the link was removed and on another board.
        let named = found
            .values()
            .flat_map(|row| id_tokens(&row.data))
            .filter(|token| {
                (token.starts_with(board_core::TaskId::PREFIX)
                    || token.starts_with(board_core::ProjectId::PREFIX))
                    && !self.items.contains(*token)
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        self.linked.extend(named);
        for item in &self.linked {
            self.visit_events(conn, &mut found, "item_id=?", item)?;
        }
        for board in &self.scan_boards {
            self.visit_events(conn, &mut found, "board_id=?", board)?;
        }
        // An item whose event on one of these boards names a deleted item
        // can name it on another board too (a sub-task or a project's task
        // that moved away: its arrival row copies the earlier parent or
        // project). Its own events are read once more, by item.
        let naming = found
            .values()
            .filter_map(|row| row.item.as_ref())
            .filter(|item| !self.items.contains(*item) && !self.linked.contains(*item))
            .cloned()
            .collect::<BTreeSet<_>>();
        for item in &naming {
            self.visit_events(conn, &mut found, "item_id=?", item)?;
        }
        self.linked.extend(naming);
        self.visit_events(conn, &mut found, "seq>?", &self.start_seq)?;
        let mut rewritten = Vec::new();
        for (seq, Found { own, data, .. }) in found {
            let mut value: Value = db::decode(&data)?;
            // `found` is in seq order, so each item's positions are too.
            if own {
                self.learn_position(seq, &value);
            }
            if !self.scrub(&mut value, own) {
                continue;
            }
            let sql = if seq > self.start_seq {
                "UPDATE events SET data=? WHERE seq=?"
            } else {
                "UPDATE events SET data=?,redacted=1 WHERE seq=?"
            };
            conn.prepare_cached(sql)
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, seq])
                .map_err(db::error)?;
            rewritten.push(seq);
        }
        Ok(rewritten)
    }

    /// Reads the events that match `filter` (one bound value) and keeps the
    /// rows to rewrite: a deleted item's own event (`true`), or an event
    /// that names a removed id.
    fn visit_events(
        &self,
        conn: &Connection,
        found: &mut BTreeMap<i64, Found>,
        filter: &str,
        key: &dyn rusqlite::ToSql,
    ) -> Result<()> {
        let sql = format!("SELECT seq,item_id,data FROM events WHERE {filter}");
        let mut statement = conn.prepare_cached(&sql).map_err(db::error)?;
        let mut rows = statement.query([key]).map_err(db::error)?;
        while let Some(row) = rows.next().map_err(db::error)? {
            let seq: i64 = row.get(0).map_err(db::error)?;
            if found.contains_key(&seq) {
                continue;
            }
            let item = row
                .get_ref(1)
                .map_err(db::error)?
                .as_str_or_null()
                .map_err(db::invalid)?;
            let own = item.is_some_and(|item| self.items.contains(item));
            let data = row.get_ref(2).map_err(db::error)?;
            let data = data.as_str().map_err(db::invalid)?;
            if own || self.names_removed(data) {
                found.insert(
                    seq,
                    Found {
                        own,
                        item: item.map(str::to_owned),
                        data: data.to_owned(),
                    },
                );
            }
        }
        Ok(())
    }

    /// Rewrites every keyed result (7 days of keys) that names a removed id,
    /// or that copies a notice quoting a deleted title: a replay answers the
    /// tombstone of a removed item or comment, or the redacted board.
    fn redact_keyed_results(&self, conn: &Connection, deletion: &Deletion) -> Result<usize> {
        let mut found = Vec::new();
        {
            let mut statement = conn
                .prepare_cached("SELECT agent,key,result FROM idempotency")
                .map_err(db::error)?;
            let mut rows = statement.query([]).map_err(db::error)?;
            while let Some(row) = rows.next().map_err(db::error)? {
                let result = row.get_ref(2).map_err(db::error)?;
                let result = result.as_str().map_err(db::invalid)?;
                if self.names_removed(result) || self.may_quote(result) {
                    found.push((
                        row.get::<_, String>(0).map_err(db::error)?,
                        row.get::<_, String>(1).map_err(db::error)?,
                        result.to_owned(),
                    ));
                }
            }
        }
        let mut changed = 0;
        for (agent, key, result) in found {
            let mut value: Value = db::decode(&result)?;
            let payload = crate::hosted::payload(&mut value);
            let scrubbed = self.scrub_copy(conn, payload)?;
            if self.mark_tombstones(payload, deletion) | scrubbed {
                conn.prepare_cached("UPDATE idempotency SET result=? WHERE agent=? AND key=?")
                    .map_err(db::error)?
                    .execute(params![db::encode(&value)?, agent, key])
                    .map_err(db::error)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Rewrites the live notices about a removed item, comment or board,
    /// read ones too: subject and body become the placeholder, and copied
    /// answers and instructions go. A notice about a linked item, and a
    /// member-removed notice on a board of a deleted item, lose their quotes
    /// of a deleted title.
    fn redact_messages(&self, conn: &Connection) -> Result<usize> {
        let rows = {
            let mut statement = conn
                .prepare_cached(
                    "SELECT id,data FROM messages \
                     WHERE item IN (SELECT value FROM json_each(?1)) \
                     OR board IN (SELECT value FROM json_each(?2)) \
                     OR comment IN (SELECT value FROM json_each(?3)) \
                     OR item IN (SELECT value FROM json_each(?4)) \
                     OR (topic='member_removed' AND board IN (SELECT value FROM json_each(?5)))",
                )
                .map_err(db::error)?;
            statement
                .query_map(
                    params![
                        id_array(&self.items),
                        id_array(&self.boards),
                        id_array(&self.comments),
                        id_array(&self.linked),
                        id_array(&self.scan_boards),
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)?
        };
        let mut changed = 0;
        for (id, data) in rows {
            let mut value: Value = db::decode(&data)?;
            if !self.scrub_copy(conn, &mut value)? {
                continue;
            }
            let subject = value
                .get("subject")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let body = value
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or(DELETED_ITEM_TEXT)
                .to_owned();
            conn.prepare_cached("UPDATE messages SET subject=?,body=?,data=? WHERE id=?")
                .map_err(db::error)?
                .execute(params![subject, body, db::encode(&value)?, id])
                .map_err(db::error)?;
            changed += 1;
        }
        Ok(changed)
    }

    /// Rewrites the private inbox events (30 days) that copy a removed
    /// notice or a quote of a deleted title. The notices of an item (deleted
    /// or linked) are found through the `ref.item` index; a board delete
    /// also needs every notice that names the board, with or without an item
    /// (a task that moved away keeps its notices from the board, R2-D01), and
    /// an item delete the member-removed notices on its boards. A rewritten
    /// event from before this delete gets the marker.
    fn redact_inbox_events(&self, m: &mut Mutation<'_>) -> Result<usize> {
        let conn = m.conn;
        let mut rows = BTreeMap::<(String, i64), String>::new();
        {
            let mut statement = conn
                .prepare_cached(
                    "SELECT recipient,seq,data FROM inbox_events WHERE kind='message_received' \
                     AND json_extract(data,'$.data.message.ref.item')=?",
                )
                .map_err(db::error)?;
            for item in self.items.iter().chain(&self.linked) {
                let found = statement
                    .query_map([item], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get(2)?))
                    })
                    .map_err(db::error)?
                    .collect::<std::result::Result<Vec<(String, i64, String)>, _>>()
                    .map_err(db::error)?;
                for (recipient, seq, data) in found {
                    rows.insert((recipient, seq), data);
                }
            }
        }
        // The notices that name a board: every notice of a deleted board,
        // and a member-removed notice that lists titles on a board of a
        // deleted item, for an item delete and a board delete alike (R3-D02).
        if !self.scan_boards.is_empty() {
            let mut statement = conn
                .prepare_cached(
                    "SELECT recipient,seq,data FROM inbox_events WHERE kind='message_received' \
                     AND (json_extract(data,'$.data.message.ref.board') \
                     IN (SELECT value FROM json_each(?1)) \
                     OR json_extract(data,'$.data.message.topic')='member_removed' \
                     AND json_extract(data,'$.data.message.ref.board') \
                     IN (SELECT value FROM json_each(?2)))",
                )
                .map_err(db::error)?;
            let found = statement
                .query_map(
                    params![id_array(&self.boards), id_array(&self.scan_boards)],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get(2)?)),
                )
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<(String, i64, String)>, _>>()
                .map_err(db::error)?;
            for (recipient, seq, data) in found {
                rows.insert((recipient, seq), data);
            }
        }
        let new = m
            .inbox_events
            .iter()
            .map(|event| (event.recipient.to_string(), event.seq.0))
            .collect::<HashSet<_>>();
        let mut changed = 0;
        let mut refreshed = Vec::new();
        for ((recipient, seq), data) in rows {
            let mut value: Value = db::decode(&data)?;
            if !self.scrub_copy(conn, &mut value)? {
                continue;
            }
            let written_now =
                new.contains(&(recipient.clone(), u64::try_from(seq).map_err(db::invalid)?));
            // The typed marker of a rewritten private event; an
            // event of this transaction never held the text.
            if !written_now && let Value::Object(event) = &mut value {
                event.insert("redacted".into(), Value::Bool(true));
            }
            let encoded = db::encode(&value)?;
            conn.prepare_cached("UPDATE inbox_events SET data=? WHERE recipient=? AND seq=?")
                .map_err(db::error)?
                .execute(params![encoded, recipient, seq])
                .map_err(db::error)?;
            if written_now {
                refreshed.push(Arc::new(db::decode::<InboxEvent>(&encoded)?));
            }
            changed += 1;
        }
        for fresh in refreshed {
            for event in &mut m.inbox_events {
                if event.recipient == fresh.recipient && event.seq == fresh.seq {
                    *event = Arc::clone(&fresh);
                }
            }
        }
        Ok(changed)
    }

    /// Rewrites the frozen delivery batches that copy a removed notice or a
    /// quote of a deleted title: the messages' titles, and the summary of
    /// the newest notice, built again from its redacted message.
    fn redact_deliveries(&self, conn: &Connection) -> Result<usize> {
        let mut found = Vec::new();
        {
            let mut statement = conn
                .prepare_cached(
                    "SELECT seq,batch_data FROM deliveries WHERE batch_data IS NOT NULL",
                )
                .map_err(db::error)?;
            let mut rows = statement.query([]).map_err(db::error)?;
            while let Some(row) = rows.next().map_err(db::error)? {
                let data = row.get_ref(1).map_err(db::error)?;
                let data = data.as_str().map_err(db::invalid)?;
                if self.names_removed(data) || self.may_quote(data) {
                    found.push((row.get::<_, i64>(0).map_err(db::error)?, data.to_owned()));
                }
            }
        }
        let mut changed = 0;
        for (seq, data) in found {
            let mut value: Value = db::decode(&data)?;
            // The summary is the newest message's subject and a clip of its
            // body, which can end inside a deleted title, so no quote
            // matches it. The newest message's kind decides first: the
            // summary of a notice is built again from the stored message,
            // which the notice pass already redacted; the summary of an
            // agent's message is the sender's text and stays byte for byte
            // (R2-D02). No quote pass touches a summary.
            let newest = value
                .pointer("/payload/messages")
                .and_then(Value::as_array)
                .and_then(|messages| messages.last())
                .filter(|message| {
                    message
                        .as_object()
                        .is_none_or(|map| !is_direct_message(map))
                })
                .cloned();
            let mut rewrote = self.scrub_copy(conn, &mut value)?;
            if let Some(newest) = newest {
                let rebuilt = stored_message(conn, newest.get("id"))?
                    .map(|message| serde_json::to_value(DeliverySummary::of(&message)))
                    .transpose()
                    .map_err(db::json_error)?;
                let deleted_board = newest
                    .get("ref")
                    .is_some_and(|reference| self.is_board(reference.get("board")))
                    && !self.is_item(newest.pointer("/ref/item"));
                match (value.pointer_mut("/payload/summary"), rebuilt) {
                    (Some(current), Some(summary)) if *current != summary => {
                        *current = summary;
                        rewrote = true;
                    }
                    // The notice is gone (read and purged): its summary can
                    // no longer be checked, so it holds no text, when the
                    // batch's copy shows that it was about this delete.
                    // Another batch keeps its summary (R4-D04).
                    (Some(Value::Object(summary)), None)
                        if self.names_deletion(conn, &newest)? =>
                    {
                        let text = if deleted_board {
                            DELETED_BOARD_TEXT
                        } else {
                            DELETED_ITEM_TEXT
                        };
                        rewrote |= set_string(summary, "body_excerpt", text);
                        rewrote |= set_string(summary, "subject", text);
                    }
                    _ => {}
                }
            }
            if rewrote {
                conn.prepare_cached("UPDATE deliveries SET batch_data=? WHERE seq=?")
                    .map_err(db::error)?
                    .execute(params![db::encode(&value)?, seq])
                    .map_err(db::error)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Rewrites each duplicate relation's transfer record that copies a
    /// deleted item (a repointed dependent, or the canonical that its edge
    /// moved to). The record stays a true history: each transfer keeps its
    /// ids and numbers, and a deleted item's title becomes the placeholder,
    /// as in the events. A later clear of the relation writes the record
    /// into a new event.
    fn redact_relations(&self, conn: &Connection) -> Result<usize> {
        let mut found = Vec::new();
        {
            let mut statement = conn
                .prepare_cached("SELECT a,b,data FROM item_relations WHERE kind='duplicates'")
                .map_err(db::error)?;
            let mut rows = statement.query([]).map_err(db::error)?;
            while let Some(row) = rows.next().map_err(db::error)? {
                let data = row.get_ref(2).map_err(db::error)?;
                let data = data.as_str().map_err(db::invalid)?;
                if self.names_removed(data) {
                    found.push((
                        row.get::<_, String>(0).map_err(db::error)?,
                        row.get::<_, String>(1).map_err(db::error)?,
                        data.to_owned(),
                    ));
                }
            }
        }
        let mut changed = 0;
        for (a, b, data) in found {
            let mut value: Value = db::decode(&data)?;
            if self.scrub_value(&mut value) {
                conn.prepare_cached(
                    "UPDATE item_relations SET data=? WHERE kind='duplicates' AND a=? AND b=?",
                )
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, a, b])
                .map_err(db::error)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Rewrites the stored detail of each item that stays linked to a
    /// deleted item. `items.data` keeps the relations and dependencies that
    /// were projected when the row was last saved (a read projects them
    /// again from their rows), so a canonical keeps a copy of its deleted
    /// duplicate with its title.
    /// The copy keeps its id and number; its title becomes the placeholder.
    fn redact_item_rows(&self, conn: &Connection) -> Result<usize> {
        let mut changed = 0;
        for item in &self.linked {
            let Some(data) = conn
                .prepare_cached("SELECT data FROM items WHERE id=?")
                .map_err(db::error)?
                .query_row([item], |row| row.get::<_, String>(0))
                .optional()
                .map_err(db::error)?
            else {
                continue;
            };
            if !self.names_removed(&data) {
                continue;
            }
            let mut value: Value = db::decode(&data)?;
            if self.scrub_value(&mut value) {
                conn.prepare_cached("UPDATE items SET data=? WHERE id=?")
                    .map_err(db::error)?
                    .execute(params![db::encode(&value)?, item])
                    .map_err(db::error)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Records each blob file that no remaining attachment uses, for the
    /// daemon to erase (as a comment delete does), owned by this delete.
    /// The delete also owns pending erasures for attachments, comments and
    /// items it removes. It does not take records from other items or boards.
    fn record_blob_erasures(&self, m: &Mutation<'_>) -> Result<()> {
        let keys = self.blob_keys.iter().cloned().collect::<Vec<_>>();
        // Use the deleted item or board id as the source.
        attachments::record_unused_erasures(m, &keys, &[self.source.as_str()])?;
        m.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO blob_erasure_sources(key,comment_id) \
                 SELECT key,?1 FROM blob_erasure_sources \
                 WHERE comment_id IN (SELECT value FROM json_each(?2))",
            )
            .map_err(db::error)?
            .execute(params![
                self.source,
                id_array(self.items.iter().chain(&self.comments))
            ])
            .map_err(db::error)?;
        Ok(())
    }
}

/// The delete's time and actor, for the comment tombstones in keyed results.
struct Deletion {
    at: Value,
    by: Option<Value>,
}

/// The writer publishes the events of this transaction from the outcome
/// after the commit: they get the stored, redacted payloads.
fn refresh_outcome_events(m: &mut Mutation<'_>, rewritten: &[i64]) -> Result<()> {
    let rewritten = rewritten.iter().copied().collect::<HashSet<_>>();
    for event in &mut m.events {
        let seq = db::integer(event.seq.0)?;
        if !rewritten.contains(&seq) {
            continue;
        }
        let data: String = m
            .conn
            .query_row("SELECT data FROM events WHERE seq=?", [seq], |row| {
                row.get(0)
            })
            .map_err(db::error)?;
        let body = EventBody::decode(event.body.kind().as_str(), db::decode(&data)?)
            .map_err(db::json_error)?
            .ok_or_else(|| board_store::StoreError::Internal("unknown redacted event".into()))?;
        Arc::make_mut(event).body = body;
    }
    Ok(())
}

/// The stored (and by now redacted) message with the id `id`.
fn stored_message(conn: &Connection, id: Option<&Value>) -> Result<Option<Message>> {
    let Some(id) = id.and_then(Value::as_str) else {
        return Ok(None);
    };
    conn.prepare_cached("SELECT data FROM messages WHERE id=?")
        .map_err(db::error)?
        .query_row([id], |row| row.get::<_, String>(0))
        .optional()
        .map_err(db::error)?
        .map(|data| db::decode(&data))
        .transpose()
}

/// Sets `key` to `text` when it holds another string.
fn set_string(map: &mut Map<String, Value>, key: &str, text: &str) -> bool {
    match map.get(key) {
        Some(Value::String(current)) if current != text => {
            map.insert(key.into(), Value::String(text.to_owned()));
            true
        }
        _ => false,
    }
}

/// Empties `key` when it holds a non-empty string.
fn clear_string(map: &mut Map<String, Value>, key: &str) -> bool {
    set_string(map, key, "")
}

/// Whether `map` is a change entry of free-form fields (its `set` and
/// `unset` are keyed by field names).
fn is_field_change(map: &Map<String, Value>) -> bool {
    map.get("field").and_then(Value::as_str) == Some("fields")
}

/// Whether the child `key` of a map is keyed by names that a user chose: an
/// item's free-form `fields`, or the `set` and `unset` of a field change
/// (`field_change`). The passes never read a record shape into it, so a
/// kept item's field named `id` or `title` stays as it is (R4-D02). A
/// deleted item's fields go whole (`scrub_item_object`, `scrub_change`).
fn is_user_map(field_change: bool, key: &str, child: &Value) -> bool {
    child.is_object() && (key == "fields" || field_change && matches!(key, "set" | "unset"))
}

/// Clears a deleted item's text in one of its copies: the title, the
/// description, the field keys and values, the link titles, the wait
/// question and its questions, and the mentions that its text made.
fn scrub_item_object(map: &mut Map<String, Value>) -> bool {
    let mut changed = set_string(map, "title", DELETED_ITEM_TITLE);
    changed |= map.remove("icon").is_some();
    changed |= map.remove("color").is_some();
    changed |= clear_string(map, "description");
    if map
        .get("fields")
        .and_then(Value::as_object)
        .is_some_and(|fields| !fields.is_empty())
    {
        map.insert("fields".into(), Value::Object(Map::new()));
        changed = true;
    }
    if let Some(Value::Array(links)) = map.get_mut("links") {
        for link in links.iter_mut().filter_map(Value::as_object_mut) {
            changed |= link.remove("title").is_some();
        }
    }
    for key in [
        "waiting_question",
        "waiting_questions",
        "replaced_wait",
        "waits",
        "active_waits",
        "mentions",
    ] {
        changed |= map.remove(key).is_some();
    }
    changed
}

/// Whether `event` adds a relation of `kind` to `item`: in its own `added`
/// (a relation change) or in the `added` of one of its change entries (an
/// update's or a move's relation change). A notice names the pair that its
/// event added, so a removed relation (an earlier canonical) and a nested
/// copy never match (R4-D06).
fn added_relation(event: &Value, kind: &str, item: &str) -> bool {
    let changes = event
        .get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    std::iter::once(event)
        .chain(changes)
        .filter_map(|entry| entry.get("added").and_then(Value::as_array))
        .flatten()
        .any(|relation| {
            relation.get("kind").and_then(Value::as_str) == Some(kind)
                && relation.pointer("/item/id").and_then(Value::as_str) == Some(item)
        })
}

/// Whether `map` is a message that an agent sent (a direct message, its
/// summary or its delivery copy), not a notice that the board wrote.
fn is_direct_message(map: &Map<String, Value>) -> bool {
    map.get("kind").and_then(Value::as_str) == Some("direct") && map.contains_key("id")
}

/// Clears a notice's text: its subject, body, the copied answers and
/// instructions, and a delivery message's item title and wait answerer.
fn scrub_notice_object(map: &mut Map<String, Value>, text: &str) -> bool {
    let mut changed = set_string(map, "subject", text);
    changed |= set_string(map, "body", text);
    changed |= set_string(map, "item_title", DELETED_ITEM_TITLE);
    for key in ["answers", "instructions", "wait_target"] {
        changed |= map.remove(key).is_some();
    }
    changed
}

/// Clears the fields of an event or keyed result about a deleted item that
/// hold its text next to its copy: the move message, and the change entries
/// with no item id (a title change, field keys and values, link changes, a
/// wait question and its answers).
fn scrub_item_siblings(map: &mut Map<String, Value>) -> bool {
    let mut changed = set_string(map, "message", DELETED_ITEM_TEXT);
    if let Some(Value::Array(changes)) = map.get_mut("changes") {
        // The mention changes of its title and description come from that
        // text (`mentions` of a comment go with the comment).
        let before = changes.len();
        changes.retain(|change| change.get("field").and_then(Value::as_str) != Some("mentions"));
        changed |= changes.len() != before;
        for change in changes.iter_mut().filter_map(Value::as_object_mut) {
            changed |= scrub_change(change);
        }
    }
    changed
}

/// Clears one change entry of a deleted item that holds its text.
fn scrub_change(map: &mut Map<String, Value>) -> bool {
    let Some(field) = map.get("field").and_then(Value::as_str) else {
        return false;
    };
    let mut changed = false;
    match field {
        "title" => {
            changed |= set_string(map, "from", DELETED_ITEM_TITLE);
            changed |= set_string(map, "to", DELETED_ITEM_TITLE);
        }
        "icon" | "color" => {
            changed |= map.remove("from").is_some();
            changed |= map.remove("to").is_some();
        }
        "fields" => {
            for key in ["set", "unset"] {
                changed |= map.remove(key).is_some();
            }
        }
        "links" => {
            for key in ["added", "removed"] {
                if map
                    .get(key)
                    .and_then(Value::as_array)
                    .is_some_and(|links| !links.is_empty())
                {
                    map.insert(key.into(), Value::Array(Vec::new()));
                    changed = true;
                }
            }
        }
        "waiting_on" => {
            changed |= map.remove("answers").is_some();
            if map.contains_key("reason") {
                changed |= set_string(map, "reason", DELETED_ITEM_TEXT);
            }
            for key in ["from", "to"] {
                if let Some(Value::Object(waiting)) = map.get_mut(key) {
                    changed |= set_string(waiting, "question", DELETED_ITEM_TEXT);
                    changed |= waiting.remove("questions").is_some();
                }
            }
        }
        _ => {}
    }
    changed
}
