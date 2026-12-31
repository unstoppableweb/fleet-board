//! Comment edits, revisions, deletes and reactions.
//!
//! Every write runs on the writer connection inside the job's savepoint, so
//! the comment row is the serialization point: an edit, a reply, a delete
//! and a reaction on one comment apply one after another, in `seq` order.

use std::collections::{BTreeMap, HashMap};

use board_core::{
    ActorRef, Agent, AgentRef, Comment, CommentBody, CommentId, CommentRevision, ConflictReason,
    DELETED_COMMENT_TEXT, DeliverySummary, EventBody, ItemDetail, MentionOccurrence,
    MentionOutcome, Message, ReactionName, ReactionSummary, StoreId, Topic,
    comment::REMOVED_REVISION_TEXT, limits,
};
use board_store::{
    CommentDeleted, CommentEdited, DeliveryBatch, ForbiddenReason, ReactionTarget, Snapshot,
    StoreError,
};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::{
    Result, attachments,
    db::{self, Mutation},
    operations,
};

/// Replaces a comment's text: author only (agents and humans alike).
pub(crate) fn edit(
    m: &mut Mutation<'_>,
    id: CommentId,
    body: CommentBody,
    if_revision: Option<u64>,
) -> Result<CommentEdited> {
    let mut comment: Comment = db::one(m.conn, "comments", id, "comment")?;
    let mut item: ItemDetail = db::one(m.conn, "items", comment.item_id, "item")?;
    // Nobody edits words in another author's name: a board admin and the
    // local administrator (also on behalf of the author) are refused.
    let author = match &m.ctx.actor {
        ActorRef::Agent { agent, .. } if agent.id == comment.author.id => agent.clone(),
        _ => return Err(StoreError::Forbidden(ForbiddenReason::AuthorRequired)),
    };
    db::member(m.conn, m.ctx, item.card.board_id)?;
    if comment.is_deleted() {
        return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
    }
    if comment.structured.is_some() {
        return Err(StoreError::Forbidden(ForbiddenReason::StructuredAnswer));
    }
    if let Some(expected) = if_revision
        && expected != comment.revision
    {
        return Err(StoreError::Conflict(ConflictReason::RevisionMismatch {
            current_revision: comment.revision,
        }));
    }
    if comment.body == body {
        // The same text again changes nothing and writes no event.
        attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut comment))?;
        return Ok(CommentEdited {
            comment,
            mentions: MentionOutcome::default(),
        });
    }
    item.mentions = db::item_mentions(m.conn, item.card.id)?;
    item.subscribers = db::item_subscribers(m.conn, item.card.id)?;
    let before = item.clone();
    let revision = comment
        .revision
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("comment revision overflow".into()))?;
    m.truncate_wal_deferred |= save_revision(m.conn, &comment, revision)?;
    let mut reconciled = operations::reconcile_mentions(m, body.as_str(), &comment.mentions)?;
    if let Some(root) = comment.reply_to {
        // As in `add_comment`: a copied root quotation is context, not a
        // fresh mention; a mention outside that quotation still notifies.
        let root: Comment = db::one(m.conn, "comments", root, "comment")?;
        reconciled.added.retain(|agent| {
            reconciled.occurrences.iter().any(|occurrence| {
                occurrence.agent.id == agent.id
                    && !operations::quotes_root_line(
                        body.as_str(),
                        occurrence.start,
                        root.body.as_str(),
                    )
            })
        });
    }
    let source_id = id.to_string();
    operations::persist_source_mentions(
        m,
        item.card.id,
        "comment",
        &source_id,
        &reconciled.occurrences,
    )?;
    let mut outcome = MentionOutcome::default();
    operations::merge_mention_outcome(&mut outcome, &reconciled);
    operations::apply_mention_subscriptions(m, &mut item, &reconciled.added, &mut outcome)?;
    let subscriber_changes = operations::subscriber_changes(m.conn, &before, &item)?;
    let (added_subscribers, removed_subscribers) =
        operations::subscriber_event_changes(&subscriber_changes);
    let mention_change = operations::mention_change(
        board_core::MentionSource::Comment { comment_id: id },
        &reconciled,
    );
    comment.body = body;
    comment.mentions = reconciled.occurrences;
    comment.revision = revision;
    comment.edited_at = Some(m.ctx.now);
    m.conn
        .execute(
            "UPDATE comments SET revision=?,edited_at=?,edited_by=?,data=? WHERE id=?",
            params![
                db::integer(revision)?,
                m.ctx.now.0,
                author.id.to_string(),
                db::encode(&comment)?,
                source_id,
            ],
        )
        .map_err(db::error)?;
    // The thread's participants follow the new text (ARCHITECTURE §5).
    derive_thread_participants(m.conn, &comment)?;
    if !subscriber_changes.is_empty() {
        operations::changed_without_activity(m, &mut item)?;
    }
    // The stored JSON keeps attachments empty; the result and event carry them.
    attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut comment))?;
    let notice_start = m.mention_notices.len();
    m.emit(
        item.card.board_id,
        Some(item.card.id),
        EventBody::CommentEdited {
            comment: comment.clone(),
            revision,
            changes: mention_change.map(|change| vec![change]),
        },
    )?;
    outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
    if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
        let suppressed = added_subscribers
            .iter()
            .map(|agent| agent.id)
            .collect::<Vec<_>>();
        m.emit_suppressing_recipients(
            item.card.board_id,
            Some(item.card.id),
            EventBody::SubscribersChanged {
                item: item.card.clone(),
                added: added_subscribers,
                removed: removed_subscribers,
            },
            &suppressed,
        )?;
    }
    Ok(CommentEdited {
        comment,
        mentions: outcome.reported(),
    })
}

/// Saves the text that edit `revision` replaces, and keeps the newest
/// [`limits::MAX_COMMENT_REVISIONS`].
fn save_revision(conn: &Connection, comment: &Comment, revision: u64) -> Result<bool> {
    let id = comment.id.to_string();
    conn.prepare_cached(
        "INSERT INTO comment_revisions(comment_id,revision,body,mentions,editor,at) \
         VALUES(?,?,?,?,?,?)",
    )
    .map_err(db::error)?
    .execute(params![
        id,
        db::integer(revision)?,
        comment.body.as_str(),
        db::encode(&comment.mentions)?,
        comment.author.id.to_string(),
        comment.edited_at.unwrap_or(comment.created_at).0,
    ])
    .map_err(db::error)?;
    conn.prepare_cached(
        "DELETE FROM comment_revisions WHERE comment_id=?1 AND revision NOT IN \
         (SELECT revision FROM comment_revisions WHERE comment_id=?1 ORDER BY revision DESC LIMIT ?2)",
    )
    .map_err(db::error)?
    .execute(params![
        id,
        db::integer(limits::MAX_COMMENT_REVISIONS as u64)?
    ])
    .map_err(db::error)?;
    Ok(conn.changes() > 0)
}

/// The comment's author, a board admin or the local administrator; the same
/// rule for agents and humans.
fn require_delete_access(m: &mut Mutation<'_>, comment: &Comment, item: &ItemDetail) -> Result<()> {
    let board = item.card.board_id;
    if m.ctx.actor.is_local_admin() {
        return Ok(());
    }
    db::member(m.conn, m.ctx, board)?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if actor == comment.author.id {
        return Ok(());
    }
    if m.uses_board_admin(board)? {
        Ok(())
    } else {
        Err(StoreError::Forbidden(
            ForbiddenReason::CommentDeleteRequired { board },
        ))
    }
}

/// Deletes a comment and removes its text from every copy in the store, in
/// the caller's one write transaction (ARCHITECTURE §5, "Comment deletes").
pub(crate) fn delete(m: &mut Mutation<'_>, id: CommentId) -> Result<CommentDeleted> {
    let mut comment: Comment = db::one(m.conn, "comments", id, "comment")?;
    let mut item: ItemDetail = db::one(m.conn, "items", comment.item_id, "item")?;
    require_delete_access(m, &comment, &item)?;
    if comment.is_deleted() {
        // A second delete changes nothing and writes no event.
        return Ok(CommentDeleted {
            comment,
            comment_count: item.card.comment_count,
            removed_attachments: Vec::new(),
        });
    }
    let deleted_by = m.ctx.actor.as_agent().cloned();
    let source_id = id.to_string();
    comment.body = CommentBody::deleted();
    comment.mentions.clear();
    comment.structured = None;
    comment.attachments.clear();
    comment.deleted_at = Some(m.ctx.now);
    comment.deleted_by.clone_from(&deleted_by);
    m.conn
        .execute(
            "UPDATE comments SET deleted_at=?,deleted_by=?,data=? WHERE id=?",
            params![
                m.ctx.now.0,
                deleted_by.as_ref().map(|agent| agent.id.to_string()),
                db::encode(&comment)?,
                source_id,
            ],
        )
        .map_err(db::error)?;
    for sql in [
        "DELETE FROM comment_revisions WHERE comment_id=?",
        "DELETE FROM comment_reactions WHERE comment_id=?",
        "DELETE FROM comment_reaction_notices WHERE comment_id=?",
    ] {
        m.conn
            .prepare_cached(sql)
            .map_err(db::error)?
            .execute([&source_id])
            .map_err(db::error)?;
    }
    // The comment stops counting in `mentions_of`.
    operations::persist_source_mentions(m, item.card.id, "comment", &source_id, &[])?;
    derive_thread_participants(m.conn, &comment)?;
    let tombstone = serde_json::to_value(&comment).map_err(db::json_error)?;
    let redaction = Redaction {
        id: &source_id,
        keep_body: None,
        text: DELETED_COMMENT_TEXT,
    };
    let redacted_seqs = redact_events(m.conn, item.card.id, &redaction)?;
    redact_keyed_results(m.conn, &redaction, Some(&tombstone))?;
    redact_notices(m.conn, &redaction)?;
    // A wait-clear notice to the asker references the event, not the
    // comment, and copies the structured answers.
    drop_notice_answers(m.conn, &redacted_seqs)?;
    redact_notice_copies(m.conn, item.card.id, &redaction, &redacted_seqs)?;
    item.card.comment_count = item
        .card
        .comment_count
        .checked_sub(1)
        .ok_or_else(|| StoreError::Internal("item comment count underflow".into()))?;
    db::save_item(m.conn, &item, None)?;
    m.emit(
        item.card.board_id,
        Some(item.card.id),
        EventBody::CommentDeleted {
            comment_id: id,
            item_id: item.card.id,
            reply_to: comment.reply_to,
            deleted_by,
            at: m.ctx.now,
        },
    )?;
    let removed_attachments = attachments::remove_comment_attachments(m, &mut item, id)?;
    m.emit(
        item.card.board_id,
        Some(item.card.id),
        EventBody::ItemCounters {
            item_id: item.card.id,
            comment_count: item.card.comment_count,
            child_count: item.card.child_count,
            open_child_count: item.card.open_child_count,
            task_count: item.card.task_count,
            open_task_count: item.card.open_task_count,
        },
    )?;
    m.checkpoint = true;
    Ok(CommentDeleted {
        comment,
        comment_count: item.card.comment_count,
        removed_attachments,
    })
}

/// Derives a thread's `comment_thread_participants` again from the comments
/// that remain, in the caller's write transaction: the author and current
/// mentions of every comment of the thread (the root and its replies) that
/// is not deleted. It is the rule of `add_comment` and of the `0035`
/// backfill, applied to live comments only, so a deleted or edited comment
/// leaves no stale participant; a thread with no live comment has none.
/// Call after the comment's row and its `mentions` rows are current.
fn derive_thread_participants(conn: &Connection, comment: &Comment) -> Result<()> {
    let root = comment.reply_to.unwrap_or(comment.id).to_string();
    for sql in [
        "DELETE FROM comment_thread_participants WHERE root_id=?1",
        "INSERT OR IGNORE INTO comment_thread_participants(root_id,agent_id) \
         SELECT ?1,author FROM comments WHERE id=?1 AND deleted_at IS NULL \
         UNION SELECT ?1,author FROM comments WHERE reply_to=?1 AND deleted_at IS NULL",
        "INSERT OR IGNORE INTO comment_thread_participants(root_id,agent_id) \
         SELECT ?1,mention.agent FROM mentions AS mention \
         JOIN comments AS comment ON comment.item_id=mention.item AND comment.id=mention.source_id \
         WHERE mention.source_kind='comment' AND comment.deleted_at IS NULL \
         AND (comment.id=?1 OR comment.reply_to=?1)",
    ] {
        conn.prepare_cached(sql)
            .map_err(db::error)?
            .execute([&root])
            .map_err(db::error)?;
    }
    Ok(())
}

/// Removes a comment's saved earlier texts, and every earlier text that a
/// stored copy still holds, without deleting the comment.
pub(crate) fn purge_revisions(m: &mut Mutation<'_>, id: CommentId) -> Result<u64> {
    let comment: Comment = db::one(m.conn, "comments", id, "comment")?;
    let item: ItemDetail = db::one(m.conn, "items", comment.item_id, "item")?;
    require_delete_access(m, &comment, &item)?;
    if comment.is_deleted() {
        // A delete already removed every revision.
        return Ok(0);
    }
    let source_id = id.to_string();
    let purged = m
        .conn
        .execute(
            "DELETE FROM comment_revisions WHERE comment_id=?",
            [&source_id],
        )
        .map_err(db::error)?;
    // `comment_added` holds the first text and each `comment_edited` the
    // text of its edit: every copy that is not the current text is an
    // earlier revision, so it goes too.
    let redaction = Redaction {
        id: &source_id,
        keep_body: Some(comment.body.as_str()),
        text: REMOVED_REVISION_TEXT,
    };
    // A comment never edited has no earlier text in any copy.
    let redacted = if comment.revision == 0 {
        0
    } else {
        redact_events(m.conn, item.card.id, &redaction)?.len()
            + redact_keyed_results(m.conn, &redaction, None)?
            + redact_notices(m.conn, &redaction)?
    };
    if comment.revision > 0 {
        redact_notice_copies(m.conn, item.card.id, &redaction, &[])?;
    }
    // A purge leaves the current text, so the set stays the same; deriving
    // it here keeps every text-changing write on one rule.
    derive_thread_participants(m.conn, &comment)?;
    let purged = u64::try_from(purged).map_err(db::invalid)?;
    if purged > 0 || redacted > 0 {
        m.emit(
            item.card.board_id,
            Some(item.card.id),
            EventBody::CommentRevisionsPurged {
                comment_id: id,
                item_id: item.card.id,
                purged,
                purged_by: m.ctx.actor.as_agent().cloned(),
                at: m.ctx.now,
            },
        )?;
        m.checkpoint = true;
    }
    Ok(purged)
}

/// Fields next to a comment object, in a keyed result or an event payload,
/// that come from the comment's text: `MentionOutcome`, flattened into
/// `CommentAdded` and `CommentEdited` results, and the mention `changes` of
/// `comment_added` and `comment_edited`.
const TEXT_DERIVED_SIBLINGS: &[&str] = &[
    "mentioned",
    "unresolved_mentions",
    "unresolved_omitted",
    "not_subscribed",
    "mention_notices",
    "changes",
];

/// Replaces a non-empty `answers` list on a waiting-on event change with an
/// empty list. Keeping the key present preserves the answered state while
/// removing every answer text; an empty list or absent key is left unchanged.
pub(crate) fn clear_event_answers(map: &mut serde_json::Map<String, Value>) -> bool {
    if map
        .get("answers")
        .and_then(Value::as_array)
        .is_some_and(|answers| !answers.is_empty())
    {
        map.insert("answers".into(), Value::Array(Vec::new()));
        true
    } else {
        false
    }
}

/// What a redaction removes: copies of comment `id` whose body is not
/// `keep_body` lose their body (replaced by `text`), mentions and structured
/// answers.
struct Redaction<'a> {
    id: &'a str,
    keep_body: Option<&'a str>,
    text: &'a str,
}

impl Redaction<'_> {
    /// Redacts the stored copies of a notice in one JSON value. A copy is an
    /// object with an `id` and a `recipient` (a message or its summary).
    /// When its `ref.comment` names the comment, a delete replaces its
    /// `body` with this redaction's text and drops its `answers`; a purge
    /// replaces the body of a `comment` notice that is not the current text.
    /// When a delete's `seqs` hold its `ref.seq`, it drops its `answers`.
    /// Returns whether it changed anything.
    fn apply_to_notices(&self, value: &mut Value, seqs: &[i64]) -> bool {
        match value {
            Value::Object(map) => {
                if !(map.contains_key("id") && map.contains_key("recipient")) {
                    return map.values_mut().fold(false, |changed, child| {
                        self.apply_to_notices(child, seqs) | changed
                    });
                }
                let reference = map.get("ref");
                let by_comment = reference
                    .and_then(|reference| reference.get("comment"))
                    .and_then(Value::as_str)
                    == Some(self.id);
                let by_event = self.keep_body.is_none()
                    && reference
                        .and_then(|reference| reference.get("seq"))
                        .and_then(Value::as_i64)
                        .is_some_and(|seq| seqs.contains(&seq));
                let mut changed = false;
                if by_comment {
                    let replace = match self.keep_body {
                        None => true,
                        Some(current) => {
                            map.get("topic").and_then(Value::as_str) == Some("comment")
                                && map.get("body").and_then(Value::as_str) != Some(current)
                        }
                    };
                    if replace
                        && map.contains_key("body")
                        && map.get("body").and_then(Value::as_str) != Some(self.text)
                    {
                        map.insert("body".into(), Value::String(self.text.to_owned()));
                        changed = true;
                    }
                }
                if (by_comment && self.keep_body.is_none()) || by_event {
                    changed |= map.remove("answers").is_some();
                }
                changed
            }
            Value::Array(values) => values.iter_mut().fold(false, |changed, child| {
                self.apply_to_notices(child, seqs) | changed
            }),
            _ => false,
        }
    }

    /// Redacts one JSON value in place: every comment object with this id
    /// (an object with `id` and `body`), and every waiting-on change that
    /// this comment answered (an object with `comment` and `answers`).
    /// With `replacement`, a matching comment object becomes that value.
    /// Returns whether it changed anything.
    fn apply(&self, value: &mut Value, replacement: Option<&Value>) -> bool {
        match value {
            Value::Object(map) => {
                if map.get("id").and_then(Value::as_str) == Some(self.id)
                    && let Some(body) = map.get("body").and_then(Value::as_str)
                {
                    let current = self.keep_body == Some(body);
                    let done = map.get("redacted").and_then(Value::as_bool) == Some(true)
                        && body == self.text;
                    if current || done {
                        return false;
                    }
                    if let Some(Value::Object(tombstone)) = replacement {
                        map.clone_from(tombstone);
                    } else {
                        map.insert("body".into(), Value::String(self.text.to_owned()));
                        map.remove("mentions");
                        map.remove("structured");
                        if self.keep_body.is_none() {
                            // A delete removes the attachments; a snapshot
                            // keeps no list of their names.
                            map.remove("attachments");
                        }
                    }
                    map.insert("redacted".into(), Value::Bool(true));
                    return true;
                }
                let mut changed = false;
                if self.keep_body.is_none()
                    && map.get("comment").and_then(Value::as_str) == Some(self.id)
                    && clear_event_answers(map)
                {
                    changed = true;
                }
                if self.keep_body.is_none()
                    && map.get("comment_id").and_then(Value::as_str) == Some(self.id)
                    && map.contains_key("sha256")
                {
                    // An attachment of the deleted comment, in an
                    // `attachment_added` event or a keyed upload result.
                    changed |= map.remove("path").is_some();
                    for (key, safe) in [
                        ("name", attachments::DELETED_ATTACHMENT_NAME),
                        ("content_type", attachments::DELETED_ATTACHMENT_TYPE),
                        ("sha256", attachments::DELETED_ATTACHMENT_SHA256),
                    ] {
                        if map.get(key).and_then(Value::as_str) != Some(safe) {
                            map.insert(key.into(), Value::String(safe.to_owned()));
                            changed = true;
                        }
                    }
                }
                let mut redacted_child = false;
                for child in map.values_mut() {
                    let is_comment = child.get("id").and_then(Value::as_str) == Some(self.id)
                        && child.get("body").is_some_and(Value::is_string);
                    let child_changed = self.apply(child, replacement);
                    redacted_child |= is_comment && child_changed;
                    changed |= child_changed;
                }
                if redacted_child {
                    // The siblings of a redacted comment that come from its
                    // text go with it: the flattened mention outcome of a
                    // keyed add or edit result (`unresolved_mentions` keeps
                    // the raw names) and an event's mention `changes`. A
                    // copy of the current text is not redacted, so a purge
                    // keeps that copy's fields.
                    for key in TEXT_DERIVED_SIBLINGS {
                        changed |= map.remove(*key).is_some();
                    }
                }
                changed
            }
            Value::Array(values) => values.iter_mut().fold(false, |changed, child| {
                self.apply(child, replacement) | changed
            }),
            _ => false,
        }
    }
}

/// Rewrites the stored payload of every event of `item` that holds the
/// comment. Only `data` changes: `seq`, `kind`, item, actor, time and order
/// stay (the one allowed change to a stored event, ARCHITECTURE §5).
fn redact_events(
    conn: &Connection,
    item: board_core::ItemId,
    redaction: &Redaction<'_>,
) -> Result<Vec<i64>> {
    let rows = {
        let mut statement = conn
            .prepare_cached(
                "SELECT seq,data FROM events WHERE item_id=? AND instr(data,?)>0 ORDER BY seq",
            )
            .map_err(db::error)?;
        statement
            .query_map(params![item.to_string(), redaction.id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    let mut changed = Vec::new();
    for (seq, data) in rows {
        let mut value: Value = db::decode(&data)?;
        if redaction.apply(&mut value, None) {
            conn.prepare_cached("UPDATE events SET data=?,redacted=1 WHERE seq=?")
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, seq])
                .map_err(db::error)?;
            changed.push(seq);
        }
    }
    Ok(changed)
}

/// Drops the structured answers that live notices of the rewritten events
/// copy (the asker's wait-clear notice). Their text has no comment text.
/// Stored copies of those notices go in [`redact_notice_copies`].
fn drop_notice_answers(conn: &Connection, seqs: &[i64]) -> Result<()> {
    if seqs.is_empty() {
        return Ok(());
    }
    let seqs = Value::Array(seqs.iter().map(|seq| Value::from(*seq)).collect()).to_string();
    let messages: Vec<Message> = db::rows(
        conn,
        "SELECT data FROM messages WHERE event_seq IN (SELECT value FROM json_each(?)) \
         AND json_extract(data,'$.answers') IS NOT NULL",
        vec![seqs.into()],
    )?;
    for mut message in messages {
        message.answers = None;
        conn.prepare_cached("UPDATE messages SET data=? WHERE id=?")
            .map_err(db::error)?
            .execute(params![db::encode(&message)?, message.id.to_string()])
            .map_err(db::error)?;
    }
    Ok(())
}

/// Redacts every stored copy of a notice of the comment. Finding a copy
/// does not require the live message: retention can prune it first.
/// A notice of the comment is a message whose `ref.comment` names it, or,
/// for a delete, whose `ref.seq` names a rewritten event (`seqs`: the
/// asker's wait-clear notice, which copies the structured answers). Its
/// copies are:
/// - the `message_received` events of the recipient's inbox log
///   (`inbox_events`, 30 days; the summary copies `answers`), found through
///   the `inbox_events_message_item` index on `ref.item`;
/// - the stored results of keyed `read_messages` calls (`idempotency`, 7
///   days; they copy the whole message), found through `idempotency_method`
///   and the item id;
/// - the summary excerpt of a frozen delivery batch whose newest message is
///   one (`deliveries`, kept 1 day after delivery and 7 days when dead),
///   found through `deliveries_batch_data`. A purge rebuilds the excerpt
///   from the redacted live notice or replaces it if the notice is gone.
///
/// Each lookup is bounded by the item and by its table's retention.
fn redact_notice_copies(
    conn: &Connection,
    item: board_core::ItemId,
    redaction: &Redaction<'_>,
    seqs: &[i64],
) -> Result<()> {
    let item_id = item.to_string();
    let events = {
        let mut statement = conn
            .prepare_cached(
                "SELECT recipient,seq,data FROM inbox_events WHERE kind='message_received' \
                 AND json_extract(data,'$.data.message.ref.item')=?",
            )
            .map_err(db::error)?;
        statement
            .query_map([&item_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for (recipient, seq, data) in events {
        let mut value: Value = db::decode(&data)?;
        if redaction.apply_to_notices(&mut value, seqs) {
            // The typed marker of a rewritten private event: the
            // row is the whole `InboxEvent`, whose `redacted` field it sets.
            if let Value::Object(event) = &mut value {
                event.insert("redacted".into(), Value::Bool(true));
            }
            conn.prepare_cached("UPDATE inbox_events SET data=? WHERE recipient=? AND seq=?")
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, recipient, seq])
                .map_err(db::error)?;
        }
    }
    let results = {
        let mut statement = conn
            .prepare_cached(
                "SELECT agent,key,result FROM idempotency \
                 WHERE method='read_messages' AND instr(result,?)>0",
            )
            .map_err(db::error)?;
        statement
            .query_map([&item_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for (agent, key, result) in results {
        let mut value: Value = db::decode(&result)?;
        if redaction.apply_to_notices(&mut value, seqs) {
            conn.prepare_cached("UPDATE idempotency SET result=? WHERE agent=? AND key=?")
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, agent, key])
                .map_err(db::error)?;
        }
    }
    let batches = {
        let mut statement = conn
            .prepare_cached(
                "SELECT seq,batch_data FROM deliveries \
                 WHERE batch_data IS NOT NULL AND instr(batch_data,?)>0",
            )
            .map_err(db::error)?;
        statement
            .query_map([redaction.id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for (seq, data) in batches {
        let mut batch: DeliveryBatch = db::decode(&data)?;
        let Some(newest) = batch.payload.messages.last().filter(|message| {
            message
                .reference
                .as_ref()
                .and_then(|reference| reference.comment)
                .is_some_and(|comment| comment.to_string() == redaction.id)
        }) else {
            continue;
        };
        let Some(summary) = batch.payload.summary.as_mut() else {
            continue;
        };
        let excerpt = match redaction.keep_body {
            None => redaction.text.to_owned(),
            Some(_) if newest.topic == Some(Topic::Comment) => {
                match db::one(conn, "messages", newest.id, "message") {
                    Ok(message) => DeliverySummary::of(&message).body_excerpt,
                    Err(StoreError::NotFound { .. }) => redaction.text.to_owned(),
                    Err(error) => return Err(error),
                }
            }
            Some(_) => continue,
        };
        if summary.body_excerpt != excerpt {
            summary.body_excerpt = excerpt;
            conn.prepare_cached("UPDATE deliveries SET batch_data=? WHERE seq=?")
                .map_err(db::error)?
                .execute(params![db::encode(&batch)?, seq])
                .map_err(db::error)?;
        }
    }
    Ok(())
}

/// Rewrites the stored idempotency results that hold the comment, so a
/// replay of their key answers the tombstone (or the current text), never
/// the removed text. The ledger keeps at most 7 days of keys.
fn redact_keyed_results(
    conn: &Connection,
    redaction: &Redaction<'_>,
    replacement: Option<&Value>,
) -> Result<usize> {
    let rows = {
        let mut statement = conn
            .prepare_cached("SELECT agent,key,result FROM idempotency WHERE instr(result,?)>0")
            .map_err(db::error)?;
        statement
            .query_map([redaction.id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    let mut changed = 0;
    for (agent, key, result) in rows {
        let mut value: Value = db::decode(&result)?;
        if redaction.apply(&mut value, replacement) {
            conn.prepare_cached("UPDATE idempotency SET result=? WHERE agent=? AND key=?")
                .map_err(db::error)?
                .execute(params![db::encode(&value)?, agent, key])
                .map_err(db::error)?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Replaces the text of the live inbox notices that reference the comment.
/// A revision purge rewrites only a notice that quotes an earlier text (a
/// `comment` notice whose body is not the current text). Stored copies of
/// the notices go in [`redact_notice_copies`].
fn redact_notices(conn: &Connection, redaction: &Redaction<'_>) -> Result<usize> {
    let messages: Vec<Message> = db::rows(
        conn,
        "SELECT data FROM messages WHERE comment=?",
        vec![redaction.id.to_owned().into()],
    )?;
    let replacement = board_core::MessageBody::parse(redaction.text)?;
    let mut changed = 0;
    for mut message in messages {
        let quotes_removed_text = match redaction.keep_body {
            None => true,
            Some(current) => {
                message.topic == Some(board_core::Topic::Comment)
                    && message.body.as_str() != current
            }
        };
        if !quotes_removed_text || (message.body == replacement && message.answers.is_none()) {
            continue;
        }
        message.body = replacement.clone();
        message.answers = None;
        conn.prepare_cached("UPDATE messages SET body=?,data=? WHERE id=?")
            .map_err(db::error)?
            .execute(params![
                message.body.as_str(),
                db::encode(&message)?,
                message.id.to_string()
            ])
            .map_err(db::error)?;
        changed += 1;
    }
    Ok(changed)
}

/// Adds (`add`) or removes the actor's reaction, and returns the target's
/// reactions. A repeat changes nothing and writes no event.
pub(crate) fn react(
    m: &mut Mutation<'_>,
    target: ReactionTarget,
    name: ReactionName,
    add: bool,
) -> Result<Vec<ReactionSummary>> {
    if name == ReactionName::Unknown {
        return Err(StoreError::Invalid(
            "name must be one of +1, -1, eyes, check, heart, tada, rocket, thinking".into(),
        ));
    }
    let agent = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or_else(|| StoreError::Invalid("an agent is required".into()))?;
    let item: ItemDetail = db::one(m.conn, "items", target.item, "item")?;
    db::member(m.conn, m.ctx, item.card.board_id)?;
    if let Some(comment) = target.comment {
        let comment: Comment = db::one(m.conn, "comments", comment, "comment")?;
        if comment.item_id != target.item {
            return Err(StoreError::Invalid(format!(
                "comment {} belongs to another item",
                comment.id
            )));
        }
        if comment.is_deleted() {
            return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
        }
    }
    let comment_id = target.comment.map(|id| id.to_string());
    let changed = if add {
        m.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO comment_reactions(item,comment_id,agent,name,at) \
                 VALUES(?,?,?,?,?)",
            )
            .map_err(db::error)?
            .execute(params![
                target.item.to_string(),
                comment_id,
                agent.id.to_string(),
                name.as_str(),
                m.ctx.now.0
            ])
            .map_err(db::error)?
    } else {
        m.conn
            .prepare_cached(
                "DELETE FROM comment_reactions WHERE item=? AND comment_id IS ? AND agent=? AND name=?",
            )
            .map_err(db::error)?
            .execute(params![
                target.item.to_string(),
                comment_id,
                agent.id.to_string(),
                name.as_str()
            ])
            .map_err(db::error)?
    };
    if changed > 0 {
        let body = if add {
            EventBody::ReactionAdded {
                item_id: target.item,
                comment_id: target.comment,
                name,
                agent,
            }
        } else {
            EventBody::ReactionRemoved {
                item_id: target.item,
                comment_id: target.comment,
                name,
                agent,
            }
        };
        m.emit(item.card.board_id, Some(target.item), body)?;
    }
    summaries(m.conn, target)
}

/// The comment author a `reaction_added` notice goes to, or none: a
/// description reaction, the author's own reaction, and a (reactor,
/// comment, name) already notified once (also before an unreact) notify
/// nobody. Records the notice so a repeat does not send another.
pub(crate) fn reaction_recipient(
    conn: &Connection,
    body: &EventBody,
) -> Result<Option<board_core::AgentId>> {
    let EventBody::ReactionAdded {
        comment_id: Some(comment_id),
        name,
        agent,
        ..
    } = body
    else {
        return Ok(None);
    };
    let author: String = conn
        .query_row(
            "SELECT author FROM comments WHERE id=?",
            [comment_id.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    let author: board_core::AgentId = author.parse()?;
    if author == agent.id {
        return Ok(None);
    }
    let first = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO comment_reaction_notices(comment_id,agent,name) VALUES(?,?,?)",
        )
        .map_err(db::error)?
        .execute(params![
            comment_id.to_string(),
            agent.id.to_string(),
            name.as_str()
        ])
        .map_err(db::error)?;
    Ok((first > 0).then_some(author))
}

/// The reactions on one target, in name order.
fn summaries(conn: &Connection, target: ReactionTarget) -> Result<Vec<ReactionSummary>> {
    let comment_id = target.comment.map(|id| id.to_string());
    let mut counts = BTreeMap::<ReactionName, u64>::new();
    {
        let mut statement = conn
            .prepare_cached(
                "SELECT name,COUNT(*) FROM comment_reactions WHERE item=? AND comment_id IS ? GROUP BY name",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(params![target.item.to_string(), comment_id], |row| {
                Ok((row.get::<_, String>(0)?, db::unsigned(row, 1)?))
            })
            .map_err(db::error)?;
        for row in rows {
            let (name, count) = row.map_err(db::error)?;
            counts.insert(stored_name(&name)?, count);
        }
    }
    let mut agents = HashMap::<ReactionName, Vec<AgentRef>>::new();
    {
        let mut statement = conn
            .prepare_cached(
                "SELECT name,data FROM (SELECT r.name,a.data,ROW_NUMBER() OVER \
                 (PARTITION BY r.name ORDER BY r.at,r.agent) AS n FROM comment_reactions r \
                 JOIN agents a ON a.id=r.agent WHERE r.item=? AND r.comment_id IS ?) \
                 WHERE n<=? ORDER BY name,n",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(
                params![
                    target.item.to_string(),
                    comment_id,
                    db::integer(limits::MAX_REACTION_AGENTS_SHOWN as u64)?
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(db::error)?;
        for row in rows {
            let (name, data) = row.map_err(db::error)?;
            let agent: Agent = db::decode(&data)?;
            agents
                .entry(stored_name(&name)?)
                .or_default()
                .push(AgentRef::from(&agent));
        }
    }
    let mut out = counts
        .into_iter()
        .map(|(name, count)| ReactionSummary {
            name,
            count,
            agents: agents.remove(&name).unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    out.sort_by_key(|summary| summary.name.order());
    Ok(out)
}

fn stored_name(name: &str) -> Result<ReactionName> {
    ReactionName::parse(name)
        .map_err(|_| StoreError::Internal("invalid stored reaction name".into()))
}

/// Adds each comment's reactions to a page read from the store. Two
/// statements for the whole page; a tombstone has none.
pub(crate) fn hydrate_reactions(conn: &Connection, comments: &mut [Comment]) -> Result<()> {
    if comments.is_empty() {
        return Ok(());
    }
    let ids = Value::Array(
        comments
            .iter()
            .filter(|comment| !comment.is_deleted())
            .map(|comment| Value::String(comment.id.to_string()))
            .collect(),
    )
    .to_string();
    let mut counts = BTreeMap::<(String, ReactionName), u64>::new();
    {
        let mut statement = conn
            .prepare_cached(
                "SELECT comment_id,name,COUNT(*) FROM comment_reactions \
                 WHERE comment_id IN (SELECT value FROM json_each(?)) GROUP BY comment_id,name",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map([&ids], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    db::unsigned(row, 2)?,
                ))
            })
            .map_err(db::error)?;
        for row in rows {
            let (comment, name, count) = row.map_err(db::error)?;
            counts.insert((comment, stored_name(&name)?), count);
        }
    }
    if counts.is_empty() {
        return Ok(());
    }
    let mut agents = HashMap::<(String, ReactionName), Vec<AgentRef>>::new();
    {
        let mut statement = conn
            .prepare_cached(
                "SELECT comment_id,name,data FROM (SELECT r.comment_id,r.name,a.data,ROW_NUMBER() \
                 OVER (PARTITION BY r.comment_id,r.name ORDER BY r.at,r.agent) AS n \
                 FROM comment_reactions r JOIN agents a ON a.id=r.agent \
                 WHERE r.comment_id IN (SELECT value FROM json_each(?))) WHERE n<=? \
                 ORDER BY comment_id,name,n",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(
                params![ids, db::integer(limits::MAX_REACTION_AGENTS_SHOWN as u64)?],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(db::error)?;
        for row in rows {
            let (comment, name, data) = row.map_err(db::error)?;
            let agent: Agent = db::decode(&data)?;
            agents
                .entry((comment, stored_name(&name)?))
                .or_default()
                .push(AgentRef::from(&agent));
        }
    }
    let mut by_comment = HashMap::<String, Vec<ReactionSummary>>::new();
    for ((comment, name), count) in counts {
        let shown = agents.remove(&(comment.clone(), name)).unwrap_or_default();
        by_comment
            .entry(comment)
            .or_default()
            .push(ReactionSummary {
                name,
                count,
                agents: shown,
            });
    }
    for comment in comments {
        if let Some(mut reactions) = by_comment.remove(&comment.id.to_string()) {
            reactions.sort_by_key(|summary| summary.name.order());
            comment.reactions = reactions;
        }
    }
    Ok(())
}

/// Reads the reactions on one target.
pub(crate) fn list_reactions(
    conn: &Connection,
    store_id: StoreId,
    target: ReactionTarget,
    scoped: bool,
) -> Result<Snapshot<Vec<ReactionSummary>>> {
    let _: ItemDetail = db::one(conn, "items", target.item, "item")?;
    if let Some(comment) = target.comment {
        if scoped {
            let belongs = conn
                .prepare_cached("SELECT 1 FROM comments WHERE id=? AND item_id=?")
                .map_err(db::error)?
                .exists([comment.to_string(), target.item.to_string()])
                .map_err(db::error)?;
            if !belongs {
                return Err(StoreError::NotFound { what: "item" });
            }
        } else {
            let comment: Comment = db::one(conn, "comments", comment, "comment")?;
            if comment.item_id != target.item {
                return Err(StoreError::Invalid(format!(
                    "comment {} belongs to another item",
                    comment.id
                )));
            }
        }
    }
    Ok(Snapshot {
        value: summaries(conn, target)?,
        cursor: db::head(conn, store_id)?,
    })
}

/// Reads a comment's saved earlier texts, oldest first.
pub(crate) fn list_revisions(
    conn: &Connection,
    store_id: StoreId,
    id: CommentId,
) -> Result<Snapshot<Vec<CommentRevision>>> {
    let comment: Comment = db::one(conn, "comments", id, "comment")?;
    let mut statement = conn
        .prepare_cached(
            "SELECT revision,body,mentions,at FROM comment_revisions WHERE comment_id=? ORDER BY revision",
        )
        .map_err(db::error)?;
    let rows = statement
        .query_map([id.to_string()], |row| {
            Ok((
                db::unsigned(row, 0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(db::error)?;
    let mut revisions = Vec::new();
    for row in rows {
        let (revision, body, mentions, at) = row.map_err(db::error)?;
        revisions.push(CommentRevision {
            comment_id: id,
            revision,
            body: CommentBody::parse(&body)?,
            mentions: db::decode::<Vec<MentionOccurrence>>(&mentions)?,
            author: comment.author.clone(),
            at: board_core::Timestamp(at),
        });
    }
    Ok(Snapshot {
        value: revisions,
        cursor: db::head(conn, store_id)?,
    })
}
