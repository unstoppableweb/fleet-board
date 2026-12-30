//! Item and board deletes redact the text that they remove.
//!
//! `delete_item` (with the post-order delete of its descendants) and
//! `delete_board` remove the rows of the deleted items and with them
//! their comments, revisions, fields and links. Without this step
//! every stored copy of that text would stay: event payloads, keyed
//! results, notices and their copies. A [`Removal`] collects what a
//! delete removes before the cascade, and clears the stored copies at
//! the end of the same transaction. The seq, kind and order of every
//! event stay; a rewritten event gets the `redacted` marker; the
//! `item_deleted` and `board_deleted` events are the audit record and
//! hold no text (ARCHITECTURE §5, "What an item or board delete
//! clears").

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use board_core::{
    BoardId, DELETED_COMMENT_TEXT, DeliverySummary, EventBody, InboxEvent, ItemId, Message,
    inbox::{DELETED_BOARD_TEXT, DELETED_ITEM_TEXT},
};
use postgres::Row;
use serde_json::{Map, Value};

use super::comment_edits::{clear_event_answers, redact_attachment, redact_comment};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, decode, encode, integer, invalid, json_error},
    hosted,
};

/// The title that a deleted item's stored copies show.
const DELETED_ITEM_TITLE: &str = "(deleted item)";
/// The name that a deleted board's stored copies show.
const DELETED_BOARD_NAME: &str = "(deleted board)";
const DELETED_MILESTONE_NAME: &str = "(deleted milestone)";
const TEXT_SIBLINGS: &[&str] = &[
    "mentioned",
    "unresolved_mentions",
    "unresolved_omitted",
    "not_subscribed",
    "mention_notices",
];

/// What an item or board delete removes, collected before the cascade.
pub(super) struct Removal {
    items: HashSet<String>,
    comments: HashSet<String>,
    boards: HashSet<String>,
    scan_boards: BTreeSet<String>,
    linked: HashSet<String>,
    blob_keys: Vec<String>,
    held: HashMap<String, Vec<Held>>,
    start_seq: i64,
    source: String,
}

struct Held {
    seq: i64,
    board: String,
    number: u64,
    key: Option<String>,
    title: String,
}

impl Held {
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

fn is_slug(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

const BATCH: i64 = if cfg!(feature = "pg-tests") { 4 } else { 128 };
const UPDATE_BATCH: usize = if cfg!(feature = "pg-tests") { 4 } else { 128 };

/// Each query returns at most `BATCH` rows in unique key order. The key
/// must not change during redaction. Its default precedes the first row.
fn batched<Key: Default>(
    fetch: impl Fn(&mut Conn<'_, '_>, &Key) -> Result<Vec<Row>>,
    key: impl Fn(&Row) -> Result<Key>,
) -> impl FnMut(&mut Conn<'_, '_>) -> Result<Option<Row>> {
    let mut after = Some(Key::default());
    let mut rows = Vec::new().into_iter();
    move |conn| {
        if rows.len() == 0
            && let Some(cursor) = after.take()
        {
            let page = fetch(conn, &cursor)?;
            if i64::try_from(page.len()).map_err(invalid)? == BATCH {
                after = page.last().map(&key).transpose()?;
            }
            rows = page.into_iter();
        }
        Ok(rows.next())
    }
}

/// What a delete reads before it writes anything: the newest event
/// and the items that stay linked to the deleted ones.
pub(super) struct Start {
    seq: i64,
    linked: Vec<String>,
}

impl Start {
    pub(super) fn read(c: &mut Conn<'_, '_>) -> Result<Self> {
        let row = c.row("SELECT COALESCE(MAX(seq),0) FROM @.events", &[])?;
        Ok(Self {
            seq: col(&row, 0)?,
            linked: Vec::new(),
        })
    }

    pub(super) fn with_linked(mut self, linked: Vec<String>) -> Self {
        self.linked = linked;
        self
    }
}

struct Deletion {
    at: Value,
    by: Option<Value>,
}

fn strings(c: &mut Conn<'_, '_>, sql: &str, value: &[String]) -> Result<Vec<String>> {
    c.rows(sql, &[&value])?
        .iter()
        .map(|row| col::<Option<&str>>(row, 0).map(|v| v.map(str::to_owned)))
        .filter_map(Result::transpose)
        .collect()
}

/// Each id-shaped token in `text`.
fn id_tokens(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'_')
        .filter_map(move |(at, _)| {
            let begin = at.checked_sub(3)?;
            let end = at.checked_add(27)?;
            (end <= bytes.len()
                && bytes[begin..at].iter().all(u8::is_ascii_lowercase)
                && bytes[at + 1..end]
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
            .then(|| text.get(begin..end))
            .flatten()
        })
}

impl Removal {
    pub(super) fn collect(
        c: &mut Conn<'_, '_>,
        items: &[ItemId],
        board: Option<BoardId>,
        source: String,
        start: Start,
    ) -> Result<Self> {
        let ids: Vec<_> = items.iter().map(ToString::to_string).collect();
        let mut removal = Self {
            items: ids.iter().cloned().collect(),
            comments: strings(c, "SELECT id FROM @.comments WHERE item_id=ANY($1)", &ids)?
                .into_iter()
                .collect(),
            boards: board.iter().map(ToString::to_string).collect(),
            scan_boards: board.iter().map(ToString::to_string).collect(),
            linked: start.linked.into_iter().collect(),
            blob_keys: strings(
                c,
                "SELECT DISTINCT blob_key FROM @.attachments WHERE item_id=ANY($1)",
                &ids,
            )?,
            held: HashMap::new(),
            start_seq: start.seq,
            source,
        };
        removal.scan_boards.extend(strings(
            c,
            "SELECT board_id FROM @.events WHERE item_id=ANY($1) \
             UNION SELECT board_id FROM @.items WHERE id=ANY($1)",
            &ids,
        )?);
        for sql in [
            "SELECT depends_on FROM @.task_deps WHERE task=ANY($1)",
            "SELECT task FROM @.task_deps WHERE depends_on=ANY($1)",
            "SELECT b FROM @.item_relations WHERE a=ANY($1)",
            "SELECT a FROM @.item_relations WHERE b=ANY($1)",
            "SELECT parent_id FROM @.items WHERE id=ANY($1)",
            "SELECT project_id FROM @.items WHERE id=ANY($1)",
            "SELECT id FROM @.items WHERE project_id=ANY($1)",
        ] {
            removal.linked.extend(strings(c, sql, &ids)?);
        }
        removal.linked.retain(|id| !removal.items.contains(id));
        Ok(removal)
    }

    pub(super) fn apply(mut self, m: &mut Mutation<'_, '_>) -> Result<()> {
        let rewritten = self.redact_events(&mut m.c)?;
        refresh_outcome_events(m, &rewritten)?;
        let deletion = Deletion {
            at: serde_json::to_value(m.ctx.now).map_err(json_error)?,
            by: m
                .ctx
                .actor
                .as_agent()
                .map(serde_json::to_value)
                .transpose()
                .map_err(json_error)?,
        };
        self.redact_keyed_results(&mut m.c, &deletion)?;
        self.redact_messages(&mut m.c)?;
        self.redact_inbox_events(m)?;
        self.redact_deliveries(&mut m.c)?;
        self.redact_relations(&mut m.c)?;
        self.redact_item_rows(&mut m.c)?;
        for board in &self.boards {
            m.c.exec(
                "DELETE FROM @.instruction_revisions WHERE board=$1",
                &[board],
            )?;
        }
        self.record_blob_erasures(m)?;
        m.checkpoint = true;
        Ok(())
    }

    fn names_removed(&self, text: &str) -> bool {
        id_tokens(text).any(|token| {
            self.items.contains(token)
                || self.comments.contains(token)
                || self.boards.contains(token)
        })
    }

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

    fn is_removed_item(&self, value: &Value) -> bool {
        self.is_item(value.get("id")) && value.get("title").is_some_and(Value::is_string)
    }

    fn is_removed_comment(&self, value: &Value) -> bool {
        self.is_comment(value.get("id")) && value.get("body").is_some_and(Value::is_string)
    }

    fn scrub(&self, value: &mut Value, own: bool) -> bool {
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
                if self.is_comment(map.get("id")) && map.get("body").is_some_and(Value::is_string) {
                    changed |= redact_comment(map, DELETED_COMMENT_TEXT, true);
                }
                if self.is_item(map.get("id")) && map.get("title").is_some_and(Value::is_string) {
                    changed |= scrub_item_object(map);
                }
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
                if map.contains_key("sha256")
                    && (self.is_item(map.get("item_id")) || self.is_comment(map.get("comment_id")))
                {
                    changed |= redact_attachment(map);
                }
                if self.is_comment(map.get("comment")) && clear_event_answers(map) {
                    changed = true;
                }
                if let Some(reference) = map.get("ref").filter(|v| v.is_object()) {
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

    fn rewrite_quotes(&self, c: &mut Conn<'_, '_>, value: &mut Value) -> Result<bool> {
        match value {
            Value::Array(values) => values.iter_mut().try_fold(false, |changed, child| {
                Ok(self.rewrite_quotes(c, child)? | changed)
            }),
            Value::Object(map) => {
                let mut changed = false;
                if map.get("kind").and_then(Value::as_str) == Some("notification")
                    && let Some(body) = self.notice_body(c, map)?
                {
                    map.insert("body".into(), Value::String(body));
                    changed = true;
                }
                let field_change = is_field_change(map);
                map.iter_mut()
                    .filter(|(key, child)| !is_user_map(field_change, key, child))
                    .try_fold(changed, |changed, (_, child)| {
                        Ok(self.rewrite_quotes(c, child)? | changed)
                    })
            }
            _ => Ok(false),
        }
    }

    fn notice_body(
        &self,
        c: &mut Conn<'_, '_>,
        map: &Map<String, Value>,
    ) -> Result<Option<String>> {
        let reference = map.get("ref");
        let (Some(body), Some(seq)) = (
            map.get("body").and_then(Value::as_str),
            reference.and_then(|r| r.get("seq")).and_then(Value::as_i64),
        ) else {
            return Ok(None);
        };
        match map.get("topic").and_then(Value::as_str) {
            Some("member_removed") => Ok(reference
                .and_then(|r| r.get("board"))
                .and_then(Value::as_str)
                .and_then(|board| self.claims_without_deleted(body, board, seq))),
            Some("duplicate") => self.duplicate_without_deleted(c, body, seq),
            _ => Ok(None),
        }
    }

    fn held_at(&self, seq: i64) -> impl Iterator<Item = (&str, &Held)> {
        self.held.iter().filter_map(move |(item, states)| {
            states
                .iter()
                .rev()
                .find(|held| held.seq <= seq)
                .map(|held| (item.as_str(), held))
        })
    }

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

    fn duplicate_without_deleted(
        &self,
        c: &mut Conn<'_, '_>,
        body: &str,
        seq: i64,
    ) -> Result<Option<String>> {
        for (held, canonical) in self.duplicate_pair(c, seq)? {
            let number = held.number;
            let rewritten = if canonical {
                body.strip_suffix(&format!("#{number} {}.", held.title))
                    .and_then(|head| head.rsplit_once(' '))
                    .filter(|(before, slug)| {
                        is_slug(slug) && before.ends_with(" was marked as a duplicate of")
                    })
                    .map(|(before, slug)| {
                        format!(
                            "{before} {slug}#{number} \
                         {DELETED_ITEM_TITLE}."
                        )
                    })
            } else {
                body.split_once('#')
                    .filter(|(slug, _)| is_slug(slug))
                    .and_then(|(slug, rest)| {
                        rest.strip_prefix(&format!(
                            "{number} {} is now a duplicate of \
                             your ",
                            held.title
                        ))
                        .map(|tail| {
                            format!(
                                "{slug}#{number} \
                                 {DELETED_ITEM_TITLE} is now a \
                                 duplicate of your {tail}"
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

    fn duplicate_pair(&self, c: &mut Conn<'_, '_>, seq: i64) -> Result<Vec<(&Held, bool)>> {
        let Some(row) = c.opt("SELECT data FROM @.events WHERE seq=$1", &[&seq])? else {
            return Ok(Vec::new());
        };
        let data: &str = col(&row, 0)?;
        let event: Value = decode(data)?;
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

    fn names_deletion(&self, c: &mut Conn<'_, '_>, copy: &Value) -> Result<bool> {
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
            Some("duplicate") => !self.duplicate_pair(c, seq)?.is_empty(),
            _ => false,
        })
    }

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

    fn scrub_copy(&self, c: &mut Conn<'_, '_>, value: &mut Value) -> Result<bool> {
        let changed = self.scrub_value(value);
        Ok(self.rewrite_quotes(c, value)? | changed)
    }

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
        let states = self.held.entry(item.to_owned()).or_default();
        if states.last().is_none_or(|last| {
            last.board != held.board
                || last.number != held.number
                || last.key != held.key
                || last.title != held.title
        }) {
            states.push(held);
        }
    }

    fn redact_events(&mut self, c: &mut Conn<'_, '_>) -> Result<HashSet<i64>> {
        let items = self.items.iter().cloned().collect::<Vec<_>>();
        let boards = self.scan_boards.iter().cloned().collect::<Vec<_>>();
        let start = self.start_seq;
        let mut next = batched(
            |conn, after| {
                conn.rows(
                    "SELECT seq,item_id,data,board_id FROM @.events WHERE seq>$1 \
                     AND (item_id=ANY($2) OR board_id=ANY($3) OR seq>$4) ORDER BY seq LIMIT $5",
                    &[after, &items, &boards, &start, &BATCH],
                )
            },
            |row| col::<i64>(row, 0),
        );
        let mut rewritten = HashSet::new();
        let mut updates = EventUpdates::default();
        while let Some(row) = next(c)? {
            let seq = col(&row, 0)?;
            let item = col::<Option<&str>>(&row, 1)?;
            let data: &str = col(&row, 2)?;
            let own = item.is_some_and(|id| self.items.contains(id));
            if own {
                self.linked.extend(
                    id_tokens(data)
                        .filter(|token| {
                            (token.starts_with(board_core::TaskId::PREFIX)
                                || token.starts_with(board_core::ProjectId::PREFIX))
                                && !self.items.contains(*token)
                        })
                        .map(str::to_owned),
                );
            } else if !self.names_removed(data) {
                continue;
            } else if let Some(id) = item
                && col::<Option<&str>>(&row, 3)?
                    .is_some_and(|board| self.scan_boards.contains(board))
            {
                self.linked.insert(id.to_owned());
            }
            let mut value: Value = decode(data)?;
            if own {
                self.learn_position(seq, &value);
            }
            if self.scrub(&mut value, own) {
                updates.push(c, start, seq, &value)?;
                if seq > start {
                    rewritten.insert(seq);
                }
            }
        }
        updates.flush(c, start)?;

        if self.linked.is_empty() {
            return Ok(rewritten);
        }
        let linked = self.linked.iter().collect::<Vec<_>>();
        let mut next = batched(
            |conn, after| {
                conn.rows(
                    "SELECT seq,data FROM @.events WHERE seq>$1 AND seq<=$2 AND item_id=ANY($3) \
                     AND (board_id=ANY($4)) IS NOT TRUE ORDER BY seq LIMIT $5",
                    &[after, &start, &linked, &boards, &BATCH],
                )
            },
            |row| col::<i64>(row, 0),
        );
        while let Some(row) = next(c)? {
            let data: &str = col(&row, 1)?;
            if !self.names_removed(data) {
                continue;
            }
            let mut value: Value = decode(data)?;
            if self.scrub(&mut value, false) {
                updates.push(c, start, col(&row, 0)?, &value)?;
            }
        }
        updates.flush(c, start)?;
        Ok(rewritten)
    }

    fn redact_keyed_results(&self, c: &mut Conn<'_, '_>, deletion: &Deletion) -> Result<()> {
        // SQL matches the 26 characters after the ID separator. The checks
        // below use the full ID. A member notice can quote a task by number.
        let suffixes = self
            .items
            .iter()
            .chain(&self.comments)
            .chain(&self.boards)
            .chain(&self.linked)
            .filter_map(|id| id.split_once('_').map(|(_, suffix)| suffix))
            .collect::<Vec<_>>();
        let has_items = !self.items.is_empty();
        let mut next = batched(
            |conn, (agent, key)| {
                conn.rows(
                    "SELECT agent,key,result FROM @.idempotency WHERE (agent,key)>($1,$2) \
                     AND (($3 AND strpos(result,'member_removed')>0) OR \
                         CASE WHEN cardinality($4::text[])<=8 THEN EXISTS (\
                             SELECT 1 FROM unnest($4) AS suffix WHERE strpos(result,suffix)>0\
                         ) ELSE EXISTS (\
                             SELECT 1 FROM regexp_matches(result COLLATE \"C\", '_([a-z0-9]{26})', 'g') AS token \
                             WHERE token[1]=ANY($4)\
                         ) END) ORDER BY agent,key LIMIT $5",
                    &[agent, key, &has_items, &suffixes, &BATCH],
                )
            },
            text_pair,
        );
        let mut agents = Vec::new();
        let mut keys = Vec::new();
        let mut results = Vec::new();
        while let Some(row) = next(c)? {
            let result: &str = col(&row, 2)?;
            if !self.names_removed(result) && !self.may_quote(result) {
                continue;
            }
            let updated = hosted::redact_result(result, |payload| {
                let scrubbed = self.scrub_copy(c, payload)?;
                Ok(self.mark_tombstones(payload, deletion) | scrubbed)
            })?;
            if let Some(encoded) = updated {
                agents.push(col::<String>(&row, 0)?);
                keys.push(col::<String>(&row, 1)?);
                results.push(encoded);
                if results.len() == UPDATE_BATCH {
                    update_keyed_results(c, &agents, &keys, &results)?;
                    agents.clear();
                    keys.clear();
                    results.clear();
                }
            }
        }
        if !results.is_empty() {
            update_keyed_results(c, &agents, &keys, &results)?;
        }
        Ok(())
    }

    fn redact_messages(&self, c: &mut Conn<'_, '_>) -> Result<()> {
        if self.items.is_empty() && self.boards.is_empty() && self.comments.is_empty() {
            return Ok(());
        }
        let items = self.items.iter().chain(&self.linked).collect::<Vec<_>>();
        let boards = self.boards.iter().collect::<Vec<_>>();
        let comments = self.comments.iter().collect::<Vec<_>>();
        let scan_boards = self.scan_boards.iter().collect::<Vec<_>>();
        let mut next = batched(
            |conn, after| {
                conn.rows(
                    "SELECT id,data,seq FROM @.messages WHERE seq>$1 \
                     AND (item=ANY($2) OR board=ANY($3) OR comment=ANY($4) \
                         OR (topic='member_removed' AND board=ANY($5))) ORDER BY seq LIMIT $6",
                    &[after, &items, &boards, &comments, &scan_boards, &BATCH],
                )
            },
            |row| col::<i64>(row, 2),
        );
        while let Some(row) = next(c)? {
            let id: &str = col(&row, 0)?;
            let mut value: Value = decode(col(&row, 1)?)?;
            if !self.scrub_copy(c, &mut value)? {
                continue;
            }
            let subject = value.get("subject").and_then(Value::as_str);
            let body = value
                .get("body")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("missing message body"))?;
            let encoded = encode(&value)?;
            c.exec(
                "UPDATE @.messages SET subject=$1,body=$2,data=$3 \
                 WHERE id=$4",
                &[&subject, &body, &encoded, &id],
            )?;
        }
        Ok(())
    }

    fn redact_inbox_events(&self, m: &mut Mutation<'_, '_>) -> Result<()> {
        const BY_ITEM: &str = "SELECT recipient,seq,data FROM @.inbox_events \
             WHERE kind='message_received' AND (recipient,seq)>($1,$2) \
             AND (data::jsonb #>> '{data,message,ref,item}') COLLATE \"C\" = ANY($3) \
             ORDER BY recipient,seq LIMIT $4";
        const BY_BOARD: &str = "SELECT recipient,seq,data FROM @.inbox_events \
             WHERE kind='message_received' AND (recipient,seq)>($1,$2) \
             AND (cardinality($4::text[])>0 OR strpos(data,'member_removed')>0) \
             AND ((data::jsonb #>> '{data,message,ref,item}') COLLATE \"C\" = ANY($3)) IS NOT TRUE \
             AND (data::jsonb #>> '{data,message,ref,board}' = ANY($4) \
                 OR (data::jsonb #>> '{data,message,topic}' = 'member_removed' \
                     AND data::jsonb #>> '{data,message,ref,board}' = ANY($5))) \
             ORDER BY recipient,seq LIMIT $6";
        let mut pending = HashMap::new();
        for event in &mut m.inbox_events {
            pending.insert((event.recipient.to_string(), integer(event.seq.0)?), event);
        }
        let items = self.items.iter().chain(&self.linked).collect::<Vec<_>>();
        let boards = self.boards.iter().collect::<Vec<_>>();
        let scan_boards = self.scan_boards.iter().collect::<Vec<_>>();
        for by_item in [true, false] {
            let mut next = batched(
                |conn, (recipient, seq)| {
                    if by_item {
                        conn.rows(BY_ITEM, &[recipient, seq, &items, &BATCH])
                    } else {
                        conn.rows(
                            BY_BOARD,
                            &[recipient, seq, &items, &boards, &scan_boards, &BATCH],
                        )
                    }
                },
                |row| Ok((col::<String>(row, 0)?, col::<i64>(row, 1)?)),
            );
            while let Some(row) = next(&mut m.c)? {
                let data: &str = col(&row, 2)?;
                if !self.names_removed(data) && !self.may_quote(data) {
                    continue;
                }
                let mut value: Value = decode(data)?;
                if !self.scrub_copy(&mut m.c, &mut value)? {
                    continue;
                }
                let recipient: String = col(&row, 0)?;
                let seq: i64 = col(&row, 1)?;
                if let Some(event) = pending.remove(&(recipient.clone(), seq)) {
                    *event = Arc::new(
                        serde_json::from_value::<InboxEvent>(value.clone()).map_err(json_error)?,
                    );
                } else {
                    value["redacted"] = Value::Bool(true);
                }
                m.c.exec(
                    "UPDATE @.inbox_events SET data=$1 WHERE recipient=$2 AND seq=$3",
                    &[&encode(&value)?, &recipient, &seq],
                )?;
            }
        }
        Ok(())
    }

    fn redact_deliveries(&self, c: &mut Conn<'_, '_>) -> Result<()> {
        let mut next = batched(
            |conn, after| {
                conn.rows(
                    "SELECT seq,batch_data FROM @.deliveries \
                     WHERE batch_data IS NOT NULL AND seq>$1 ORDER BY seq LIMIT $2",
                    &[after, &BATCH],
                )
            },
            |row| col::<i64>(row, 0),
        );
        while let Some(row) = next(c)? {
            let seq: i64 = col(&row, 0)?;
            let data: &str = col(&row, 1)?;
            if !self.names_removed(data) && !self.may_quote(data) {
                continue;
            }

            let mut value: Value = decode(data)?;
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
            let mut rewrote = self.scrub_copy(c, &mut value)?;
            if let Some(newest) = newest {
                let rebuilt = stored_message(c, newest.get("id"))?
                    .map(|message| serde_json::to_value(DeliverySummary::of(&message)))
                    .transpose()
                    .map_err(json_error)?;
                let deleted_board = newest
                    .get("ref")
                    .is_some_and(|r| self.is_board(r.get("board")))
                    && !self.is_item(newest.pointer("/ref/item"));
                match (value.pointer_mut("/payload/summary"), rebuilt) {
                    (Some(current), Some(summary)) if *current != summary => {
                        *current = summary;
                        rewrote = true;
                    }
                    (Some(Value::Object(summary)), None) if self.names_deletion(c, &newest)? => {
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
                c.exec(
                    "UPDATE @.deliveries SET batch_data=$1 \
                     WHERE seq=$2",
                    &[&encode(&value)?, &seq],
                )?;
            }
        }
        Ok(())
    }

    fn redact_relations(&self, c: &mut Conn<'_, '_>) -> Result<()> {
        let mut next = batched(
            |conn, (left, right)| {
                conn.rows(
                    "SELECT a,b,data FROM @.item_relations \
                     WHERE kind='duplicates' AND (a,b)>($1,$2) ORDER BY a,b LIMIT $3",
                    &[left, right, &BATCH],
                )
            },
            text_pair,
        );
        while let Some(row) = next(c)? {
            let data: &str = col(&row, 2)?;
            if !self.names_removed(data) {
                continue;
            }
            let left: &str = col(&row, 0)?;
            let right: &str = col(&row, 1)?;
            let mut value: Value = decode(data)?;
            if self.scrub_value(&mut value) {
                c.exec(
                    "UPDATE @.item_relations SET data=$1 WHERE kind='duplicates' AND a=$2 AND b=$3",
                    &[&encode(&value)?, &left, &right],
                )?;
            }
        }
        Ok(())
    }

    fn redact_item_rows(&self, c: &mut Conn<'_, '_>) -> Result<()> {
        for item in &self.linked {
            let Some(row) = c.opt("SELECT data FROM @.items WHERE id=$1", &[&item.as_str()])?
            else {
                continue;
            };
            let data: &str = col(&row, 0)?;
            if !self.names_removed(data) {
                continue;
            }
            let mut value: Value = decode(data)?;
            if self.scrub_value(&mut value) {
                c.exec(
                    "UPDATE @.items SET data=$1 WHERE id=$2",
                    &[&encode(&value)?, &item.as_str()],
                )?;
            }
        }
        Ok(())
    }

    fn record_blob_erasures(&self, m: &mut Mutation<'_, '_>) -> Result<()> {
        super::attachments::record_unused(m, &self.blob_keys, std::slice::from_ref(&self.source))?;
        let all_ids: Vec<&str> = self
            .items
            .iter()
            .chain(&self.comments)
            .map(String::as_str)
            .collect();
        if !all_ids.is_empty() {
            m.c.exec(
                "INSERT INTO @.blob_erasure_sources(key,comment_id) \
                 SELECT key,$1 FROM @.blob_erasure_sources \
                 WHERE comment_id = ANY($2::text[]) \
                 ON CONFLICT DO NOTHING",
                &[&self.source.as_str(), &all_ids],
            )?;
        }
        Ok(())
    }
}

fn text_pair(row: &Row) -> Result<(String, String)> {
    Ok((col(row, 0)?, col(row, 1)?))
}

#[derive(Default)]
struct EventUpdates {
    seqs: Vec<i64>,
    data: Vec<String>,
}

impl EventUpdates {
    fn push(&mut self, c: &mut Conn<'_, '_>, start: i64, seq: i64, value: &Value) -> Result<()> {
        self.data.push(encode(value)?);
        self.seqs.push(seq);
        if self.seqs.len() == UPDATE_BATCH {
            self.flush(c, start)?;
        }
        Ok(())
    }

    fn flush(&mut self, c: &mut Conn<'_, '_>, start: i64) -> Result<()> {
        if self.seqs.is_empty() {
            return Ok(());
        }
        c.exec(
            "UPDATE @.events e SET data=u.data, \
             redacted=CASE WHEN e.seq<=$3 THEN 1 ELSE e.redacted END \
             FROM unnest($1::bigint[],$2::text[]) AS u(seq,data) WHERE e.seq=u.seq",
            &[&self.seqs, &self.data, &start],
        )?;
        self.seqs.clear();
        self.data.clear();
        Ok(())
    }
}

fn update_keyed_results(
    c: &mut Conn<'_, '_>,
    agents: &[String],
    keys: &[String],
    results: &[String],
) -> Result<()> {
    c.exec(
        "UPDATE @.idempotency i SET result=u.result \
         FROM unnest($1::text[],$2::text[],$3::text[]) AS u(agent,key,result) \
         WHERE i.agent=u.agent AND i.key=u.key",
        &[&agents, &keys, &results],
    )?;
    Ok(())
}

fn refresh_outcome_events(m: &mut Mutation<'_, '_>, rewritten: &HashSet<i64>) -> Result<()> {
    for event in &mut m.events {
        let seq = integer(event.seq.0)?;
        if !rewritten.contains(&seq) {
            continue;
        }
        let row = m.c.row("SELECT data FROM @.events WHERE seq=$1", &[&seq])?;
        let data: &str = col(&row, 0)?;
        let body = EventBody::decode(event.body.kind().as_str(), decode(data)?)
            .map_err(json_error)?
            .ok_or_else(|| invalid("unknown event kind after redaction"))?;
        Arc::make_mut(event).body = body;
    }
    Ok(())
}

fn stored_message(c: &mut Conn<'_, '_>, id: Option<&Value>) -> Result<Option<Message>> {
    let Some(id) = id.and_then(Value::as_str) else {
        return Ok(None);
    };
    c.opt("SELECT data FROM @.messages WHERE id=$1", &[&id])?
        .map(|row| decode(col(&row, 0)?))
        .transpose()
}

fn set_string(map: &mut Map<String, Value>, key: &str, text: &str) -> bool {
    match map.get(key) {
        Some(Value::String(current)) if current != text => {
            map.insert(key.into(), Value::String(text.to_owned()));
            true
        }
        _ => false,
    }
}

fn clear_string(map: &mut Map<String, Value>, key: &str) -> bool {
    set_string(map, key, "")
}

fn is_field_change(map: &Map<String, Value>) -> bool {
    map.get("field").and_then(Value::as_str) == Some("fields")
}

fn is_user_map(field_change: bool, key: &str, child: &Value) -> bool {
    child.is_object() && (key == "fields" || field_change && matches!(key, "set" | "unset"))
}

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

fn is_direct_message(map: &Map<String, Value>) -> bool {
    map.get("kind").and_then(Value::as_str) == Some("direct") && map.contains_key("id")
}

fn scrub_notice_object(map: &mut Map<String, Value>, text: &str) -> bool {
    let mut changed = set_string(map, "subject", text);
    changed |= set_string(map, "body", text);
    changed |= set_string(map, "item_title", DELETED_ITEM_TITLE);
    for key in ["answers", "instructions", "wait_target"] {
        changed |= map.remove(key).is_some();
    }
    changed
}

fn scrub_item_siblings(map: &mut Map<String, Value>) -> bool {
    let mut changed = set_string(map, "message", DELETED_ITEM_TEXT);
    if let Some(Value::Array(changes)) = map.get_mut("changes") {
        let before = changes.len();
        changes.retain(|change| change.get("field").and_then(Value::as_str) != Some("mentions"));
        changed |= changes.len() != before;
        for change in changes.iter_mut().filter_map(Value::as_object_mut) {
            changed |= scrub_change(change);
        }
    }
    changed
}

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
