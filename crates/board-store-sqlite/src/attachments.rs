use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};

use board_core::{
    AgentId, AgentName, AgentRef, Attachment, AttachmentId, AttachmentName, BlobDigest, Comment,
    CommentId, ConflictReason, ContentType, Event, EventBody, ItemDetail, ItemId, Page,
    PageRequest, Sha256Hex, Timestamp, input::Precondition,
};
use board_store::{AttachmentAdmission, ForbiddenReason, NewAttachment, Snapshot, StoreError};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::{Result, db, queries};

type RawAttachment = (
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    String,
    String,
    String,
    String,
    i64,
);

fn raw_attachment(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawAttachment> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
    ))
}

fn metadata(
    (
        id,
        board_id,
        item_id,
        comment_id,
        name,
        size,
        content_type,
        sha256,
        uploader,
        uploader_name,
        created_at,
    ): RawAttachment,
) -> Result<Attachment> {
    Ok(Attachment {
        id: id.parse().map_err(db::invalid)?,
        board_id: board_id.parse().map_err(db::invalid)?,
        item_id: item_id.parse().map_err(db::invalid)?,
        comment_id: comment_id
            .map(|id| id.parse().map_err(db::invalid))
            .transpose()?,
        name: AttachmentName::try_from(name).map_err(db::invalid)?,
        size: u64::try_from(size).map_err(db::invalid)?,
        content_type: ContentType::parse(&content_type).map_err(db::invalid)?,
        sha256: Sha256Hex::parse(&sha256).map_err(db::invalid)?,
        uploader: AgentRef {
            id: uploader.parse().map_err(db::invalid)?,
            name: AgentName::parse(&uploader_name).map_err(db::invalid)?,
            presence: None,
        },
        created_at: Timestamp(created_at),
    })
}

fn row_by_id(conn: &Connection, id: AttachmentId) -> Result<(Attachment, String)> {
    let row = conn
        .query_row(
            "SELECT id,board_id,item_id,comment_id,name,size,content_type,sha256,uploader,uploader_name,created_at,blob_key FROM attachments WHERE id=?",
            [id.to_string()],
            |row| Ok((raw_attachment(row)?, row.get::<_, String>(11)?)),
        )
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound {
            what: "attachment",
        })?;
    Ok((metadata(row.0)?, row.1))
}

fn by_comments(
    conn: &Connection,
    comments: &[CommentId],
    member: Option<AgentId>,
) -> Result<HashMap<CommentId, Vec<Attachment>>> {
    let mut attachments = HashMap::new();
    for batch in comments.chunks(500) {
        if batch.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; batch.len()].join(",");
        let mut sql = format!(
            "SELECT id,board_id,item_id,comment_id,name,size,content_type,sha256,uploader,uploader_name,created_at FROM attachments WHERE comment_id IN ({placeholders})"
        );
        let mut values = batch.iter().map(ToString::to_string).collect::<Vec<_>>();
        if let Some(member) = member {
            sql.push_str(" AND board_id IN (SELECT board_id FROM board_members WHERE agent_id=?)");
            values.push(member.to_string());
        }
        sql.push_str(" ORDER BY comment_id,id");
        let mut statement = conn.prepare(&sql).map_err(db::error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values), raw_attachment)
            .map_err(db::error)?;
        for row in rows {
            let attachment = metadata(row.map_err(db::error)?)?;
            if let Some(comment) = attachment.comment_id {
                attachments
                    .entry(comment)
                    .or_insert_with(Vec::new)
                    .push(attachment);
            }
        }
    }
    Ok(attachments)
}

pub(crate) fn hydrate_comments(conn: &Connection, comments: &mut [Comment]) -> Result<()> {
    let ids = comments
        .iter()
        .map(|comment| comment.id)
        .collect::<Vec<_>>();
    let mut attachments = by_comments(conn, &ids, None)?;
    for comment in comments {
        comment.attachments = attachments.remove(&comment.id).unwrap_or_default();
    }
    Ok(())
}

pub(crate) fn hydrate_comment_events(
    conn: &Connection,
    events: &mut [Event],
    member: Option<AgentId>,
) -> Result<()> {
    let ids = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::CommentAdded { comment, .. }
            | EventBody::CommentEdited { comment, .. }
            | EventBody::ThreadResolved { root: comment }
            | EventBody::ThreadReopened { root: comment } => Some(comment.id),
            _ => None,
        })
        // A root can head several thread events; each id is read once, so a
        // repeat in another 500-id batch cannot add its attachments twice.
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let attachments = by_comments(conn, &ids, member)?;
    for event in events {
        if let EventBody::CommentAdded { comment, .. }
        | EventBody::CommentEdited { comment, .. }
        | EventBody::ThreadResolved { root: comment }
        | EventBody::ThreadReopened { root: comment } = &mut event.body
        {
            // One comment can be the root of several thread events.
            comment.attachments = attachments.get(&comment.id).cloned().unwrap_or_default();
        }
    }
    Ok(())
}

pub(crate) fn list(
    conn: &Connection,
    store_id: board_core::StoreId,
    item: ItemId,
    comment: Option<CommentId>,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Attachment>> {
    let detail: ItemDetail = db::one(conn, "items", item, "item")?;
    if let Some(member) = member {
        db::require_board_member(conn, detail.card.board_id, member)?;
    }
    if let Some(comment) = comment {
        let owning_item: Option<String> = conn
            .query_row(
                "SELECT item_id FROM comments WHERE id=?",
                [comment.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?;
        let expected_item = item.to_string();
        if owning_item.as_deref() != Some(expected_item.as_str()) {
            // A hosted read gives the same answer for a missing comment and
            // a comment of another item.
            return Err(if member.is_some() {
                StoreError::NotFound { what: "comment" }
            } else {
                StoreError::Invalid("comment must belong to the requested item".into())
            });
        }
    }
    let after: Option<AttachmentId> = queries::token(request)?;
    let mut sql = String::from(
        "SELECT id,board_id,item_id,comment_id,name,size,content_type,sha256,uploader,uploader_name,created_at FROM attachments WHERE ",
    );
    let mut values = Vec::<rusqlite::types::Value>::new();
    if let Some(comment) = comment {
        sql.push_str("comment_id=?");
        values.push(comment.to_string().into());
    } else {
        sql.push_str("item_id=?");
        values.push(item.to_string().into());
    }
    if let Some(after) = after {
        sql.push_str(" AND id>?");
        values.push(after.to_string().into());
    }
    sql.push_str(" ORDER BY id LIMIT ?");
    values.push(i64::from(request.limit + 1).into());
    let mut statement = conn.prepare(&sql).map_err(db::error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values), raw_attachment)
        .map_err(db::error)?;
    let items = rows
        .map(|row| metadata(row.map_err(db::error)?))
        .collect::<Result<Vec<_>>>()?;
    queries::page(items, request, db::head(conn, store_id)?, |attachment| {
        attachment.id.to_string()
    })
}

pub(crate) fn get(
    conn: &Connection,
    store_id: board_core::StoreId,
    id: AttachmentId,
) -> Result<Snapshot<Attachment>> {
    Ok(Snapshot {
        value: row_by_id(conn, id)?.0,
        cursor: db::head(conn, store_id)?,
    })
}

pub(crate) fn blob(
    conn: &Connection,
    store_id: board_core::StoreId,
    id: AttachmentId,
) -> Result<Snapshot<(Attachment, String)>> {
    Ok(Snapshot {
        value: row_by_id(conn, id)?,
        cursor: db::head(conn, store_id)?,
    })
}

pub(crate) fn keys_referenced(conn: &Connection, keys: &[String]) -> Result<BTreeSet<String>> {
    select_keys(
        conn,
        keys,
        "SELECT DISTINCT blob_key FROM attachments WHERE blob_key IN",
    )
}

pub(crate) fn recorded_blob_erasures(
    conn: &Connection,
    keys: &[String],
) -> Result<BTreeSet<String>> {
    select_keys(conn, keys, "SELECT key FROM blob_erasures WHERE key IN")
}

fn select_keys(conn: &Connection, keys: &[String], query: &str) -> Result<BTreeSet<String>> {
    let mut selected = BTreeSet::new();
    for batch in keys.chunks(500) {
        let placeholders = vec!["?"; batch.len()].join(",");
        let sql = format!("{query} ({placeholders})");
        let mut statement = conn.prepare(&sql).map_err(db::error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(batch), |row| {
                row.get::<_, String>(0)
            })
            .map_err(db::error)?;
        for row in rows {
            selected.insert(row.map_err(db::error)?);
        }
    }
    Ok(selected)
}

/// Records unused keys for the daemon to erase.
/// The deletes in `sources` own the records.
/// `blob_erasure_sources.comment_id` holds a comment, item, board or attachment id.
pub(crate) fn record_unused_erasures(
    mutation: &db::Mutation<'_>,
    keys: &[String],
    sources: &[&str],
) -> Result<()> {
    let used = keys_referenced(mutation.conn, keys)?;
    for key in keys.iter().filter(|key| !used.contains(key.as_str())) {
        mutation
            .conn
            .prepare_cached("INSERT OR IGNORE INTO blob_erasures(key,at) VALUES(?,?)")
            .map_err(db::error)?
            .execute(params![key, mutation.ctx.now.0])
            .map_err(db::error)?;
        for source in sources {
            mutation
                .conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO blob_erasure_sources(key,comment_id) VALUES(?,?)",
                )
                .map_err(db::error)?
                .execute(params![key, source])
                .map_err(db::error)?;
        }
    }
    Ok(())
}

pub(crate) fn admission(
    conn: &Connection,
    item: ItemId,
    comment: Option<CommentId>,
    agent: AgentId,
) -> Result<AttachmentAdmission> {
    let detail: ItemDetail = db::one(conn, "items", item, "item")?;
    let board = detail.card.board_id.to_string();
    let (member, used_bytes) = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=?1 AND agent_id=?2),
                    attachment_bytes FROM boards WHERE id=?1",
            params![board, agent.to_string()],
            |row| Ok((row.get::<_, bool>(0)?, db::unsigned(row, 1)?)),
        )
        .map_err(db::error)?;
    let (comment_on_item, comment_deleted) = match comment {
        None => (true, false),
        Some(comment) => conn
            .query_row(
                "SELECT deleted_at IS NOT NULL FROM comments WHERE id=? AND item_id=?",
                params![comment.to_string(), item.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map_err(db::error)?
            .map_or((false, false), |deleted| (true, deleted)),
    };
    Ok(AttachmentAdmission {
        card: detail.card,
        member,
        comment_on_item,
        comment_deleted,
        used_bytes,
        total_used_bytes: total_bytes(conn)?,
    })
}

pub(crate) fn total_bytes(conn: &Connection) -> Result<u64> {
    conn.query_row(
        "SELECT COALESCE(SUM(attachment_bytes), 0) FROM boards",
        [],
        |row| db::unsigned(row, 0),
    )
    .map_err(db::error)
}

pub(crate) fn add(mutation: &mut db::Mutation<'_>, new: NewAttachment) -> Result<Attachment> {
    let mut item: ItemDetail = db::one(mutation.conn, "items", new.item, "item")?;
    if let Some(comment) = new.comment {
        let target: Option<(String, bool)> = mutation
            .conn
            .query_row(
                "SELECT item_id,deleted_at IS NOT NULL FROM comments WHERE id=?",
                [comment.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db::error)?;
        let expected_item = new.item.to_string();
        match target {
            Some((item, _)) if item != expected_item => {
                return Err(StoreError::Invalid(
                    "comment must belong to the item".into(),
                ));
            }
            None => {
                return Err(StoreError::Invalid(
                    "comment must belong to the item".into(),
                ));
            }
            // An upload staged before a delete cannot publish to the
            // tombstone; the write checks again in its transaction.
            Some((_, true)) => {
                return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
            }
            Some((_, false)) => {}
        }
    }
    crate::operations::item_member(mutation, item.card.board_id)?;
    crate::operations::precondition(
        &item.card,
        Precondition {
            if_owner: new.if_owner,
            ..Precondition::default()
        },
    )?;

    let used: u64 = mutation
        .conn
        .query_row(
            "SELECT attachment_bytes FROM boards WHERE id=?",
            [item.card.board_id.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if used > new.quota_bytes || new.blob.size > new.quota_bytes.saturating_sub(used) {
        return Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used,
            limit: new.quota_bytes,
        }));
    }
    let total_used = total_bytes(mutation.conn)?;
    if total_used > new.total_quota_bytes
        || new.blob.size > new.total_quota_bytes.saturating_sub(total_used)
    {
        return Err(StoreError::Conflict(ConflictReason::StorageFull {
            used: Some(total_used),
            limit: new.total_quota_bytes,
        }));
    }
    if new.blob.size > (i64::MAX as u64).saturating_sub(used) {
        return Err(StoreError::Invalid(
            "attachment byte counter exceeds SQLite's integer range".into(),
        ));
    }
    if let Some(comment) = new.comment {
        let count: u64 = mutation
            .conn
            .query_row(
                "SELECT COUNT(*) FROM attachments WHERE comment_id=?",
                [comment.to_string()],
                |row| db::unsigned(row, 0),
            )
            .map_err(db::error)?;
        if count >= board_core::limits::ATTACHMENTS_PER_COMMENT {
            return Err(StoreError::Conflict(ConflictReason::TooManyAttachments {
                limit: board_core::limits::ATTACHMENTS_PER_COMMENT,
            }));
        }
    }

    let uploader = mutation
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let attachment = Attachment {
        id: AttachmentId::new(),
        board_id: item.card.board_id,
        item_id: new.item,
        comment_id: new.comment,
        name: new.name,
        size: new.blob.size,
        content_type: new.content_type,
        sha256: new.blob.sha256,
        uploader: uploader.clone(),
        created_at: mutation.ctx.now,
    };
    mutation
        .conn
        .execute(
            "INSERT INTO attachments(id,board_id,item_id,comment_id,blob_key,name,size,content_type,sha256,uploader,uploader_name,created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                attachment.id.to_string(),
                attachment.board_id.to_string(),
                attachment.item_id.to_string(),
                attachment.comment_id.map(|id| id.to_string()),
                new.blob.key,
                attachment.name.as_str(),
                db::integer(attachment.size)?,
                attachment.content_type.as_str(),
                attachment.sha256.as_str(),
                uploader.id.to_string(),
                uploader.name.as_str(),
                attachment.created_at.0,
            ],
        )
        .map_err(db::error)?;
    mutation
        .conn
        .execute(
            "UPDATE boards SET attachment_bytes=attachment_bytes+? WHERE id=?",
            params![
                db::integer(attachment.size)?,
                attachment.board_id.to_string()
            ],
        )
        .map_err(db::error)?;
    item.card.attachment_count = item
        .card
        .attachment_count
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("item attachment count overflow".into()))?;
    // The owner's own add or remove refreshes its liveness (phase 06); a
    // keyed replay never reaches this closure, so it refreshes nothing.
    let owner_activity =
        crate::operations::refresh_owner_activity_for_actor(mutation, &mut item.card);
    db::save_item(mutation.conn, &item, None)?;
    mutation.emit(
        attachment.board_id,
        Some(attachment.item_id),
        EventBody::AttachmentAdded {
            item: item.card.clone(),
            attachment: attachment.clone(),
        },
    )?;
    if let Some(owner) = owner_activity {
        crate::operations::emit_owner_activity(mutation, &item.card, owner)?;
    }
    Ok(attachment)
}

#[expect(
    clippy::option_option,
    reason = "matches the Store's tri-state if_owner precondition"
)]
pub(crate) fn delete(
    mutation: &mut db::Mutation<'_>,
    id: AttachmentId,
    if_owner: Option<Option<AgentId>>,
) -> Result<Attachment> {
    let (attachment, key) = row_by_id(mutation.conn, id)?;
    let mut item: ItemDetail = db::one(mutation.conn, "items", attachment.item_id, "item")?;
    let actor = mutation.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let uploader = attachment.uploader.id == actor;
    let owner = item
        .card
        .owner
        .as_ref()
        .is_some_and(|value| value.id == actor);
    if !uploader && !owner && !mutation.uses_board_admin(attachment.board_id)? {
        return Err(StoreError::Forbidden(ForbiddenReason::AttachmentRemoval {
            board: attachment.board_id,
        }));
    }
    crate::operations::precondition(
        &item.card,
        Precondition {
            if_owner,
            ..Precondition::default()
        },
    )?;
    mutation
        .conn
        .execute("DELETE FROM attachments WHERE id=?", [id.to_string()])
        .map_err(db::error)?;
    // Record the file if this delete removes its last use.
    // The attachment and its comment or item own the record.
    let parent = attachment.comment_id.map_or_else(
        || attachment.item_id.to_string(),
        |comment| comment.to_string(),
    );
    record_unused_erasures(
        mutation,
        &[key],
        &[id.to_string().as_str(), parent.as_str()],
    )?;
    let changed = mutation
        .conn
        .execute(
            "UPDATE boards SET attachment_bytes=attachment_bytes-? WHERE id=? AND attachment_bytes>=?",
            params![
                db::integer(attachment.size)?,
                attachment.board_id.to_string(),
                db::integer(attachment.size)?,
            ],
        )
        .map_err(db::error)?;
    if changed != 1 {
        return Err(StoreError::Internal(
            "board attachment byte counter underflow".into(),
        ));
    }
    item.card.attachment_count = item
        .card
        .attachment_count
        .checked_sub(1)
        .ok_or_else(|| StoreError::Internal("item attachment count underflow".into()))?;
    // The owner's own add or remove refreshes its liveness (phase 06); a
    // keyed replay never reaches this closure, so it refreshes nothing.
    let owner_activity =
        crate::operations::refresh_owner_activity_for_actor(mutation, &mut item.card);
    db::save_item(mutation.conn, &item, None)?;
    mutation.emit(
        attachment.board_id,
        Some(attachment.item_id),
        EventBody::AttachmentRemoved {
            item: item.card.clone(),
            attachment: attachment.clone(),
        },
    )?;
    if let Some(owner) = owner_activity {
        crate::operations::emit_owner_activity(mutation, &item.card, owner)?;
    }
    Ok(attachment)
}

/// Removes every attachment of one comment that a delete removes:
/// the rows, the board byte counter and the item's attachment count, with an
/// `attachment_removed` event each. The blob files stay until the daemon's
/// collector finds them unreferenced: the store does no file I/O.
pub(crate) fn remove_comment_attachments(
    mutation: &mut db::Mutation<'_>,
    item: &mut ItemDetail,
    comment: CommentId,
) -> Result<Vec<Attachment>> {
    let removed = by_comments(mutation.conn, &[comment], None)?
        .remove(&comment)
        .unwrap_or_default();
    let keys = {
        let mut statement = mutation
            .conn
            .prepare_cached("SELECT DISTINCT blob_key FROM attachments WHERE comment_id=?")
            .map_err(db::error)?;
        statement
            .query_map([comment.to_string()], |row| row.get::<_, String>(0))
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for attachment in &removed {
        mutation
            .conn
            .execute(
                "DELETE FROM attachments WHERE id=?",
                [attachment.id.to_string()],
            )
            .map_err(db::error)?;
        let changed = mutation
            .conn
            .execute(
                "UPDATE boards SET attachment_bytes=attachment_bytes-? WHERE id=? AND attachment_bytes>=?",
                params![
                    db::integer(attachment.size)?,
                    attachment.board_id.to_string(),
                    db::integer(attachment.size)?,
                ],
            )
            .map_err(db::error)?;
        if changed != 1 {
            return Err(StoreError::Internal(
                "board attachment byte counter underflow".into(),
            ));
        }
        item.card.attachment_count = item
            .card
            .attachment_count
            .checked_sub(1)
            .ok_or_else(|| StoreError::Internal("item attachment count underflow".into()))?;
        db::save_item(mutation.conn, item, None)?;
        mutation.emit(
            attachment.board_id,
            Some(attachment.item_id),
            EventBody::AttachmentRemoved {
                item: item.card.clone(),
                attachment: redacted_attachment(attachment)?,
            },
        )?;
    }
    // A blob file that no attachment uses any more goes with the delete: the
    // daemon erases it after the commit, from this durable record.
    record_unused_erasures(mutation, &keys, &[comment.to_string().as_str()])?;
    // The removal events and the delete's own stored result keep only the
    // safe metadata: never the name, the declared type or the hash.
    removed.iter().map(redacted_attachment).collect()
}

/// The name a removed comment attachment shows in events and stored
/// results after a comment delete.
pub(crate) const DELETED_ATTACHMENT_NAME: &str = "deleted-attachment";
/// The declared type and the hash that replace a removed attachment's.
pub(crate) const DELETED_ATTACHMENT_TYPE: &str = "application/octet-stream";
pub(crate) const DELETED_ATTACHMENT_SHA256: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// A removed comment attachment with the metadata that the user chose or
/// that comes from the file (name, declared type, hash) replaced; id,
/// board, item, comment, size, uploader and time stay.
fn redacted_attachment(attachment: &Attachment) -> Result<Attachment> {
    Ok(Attachment {
        name: AttachmentName::sanitize(DELETED_ATTACHMENT_NAME),
        content_type: ContentType::parse(DELETED_ATTACHMENT_TYPE).map_err(db::invalid)?,
        sha256: Sha256Hex::parse(DELETED_ATTACHMENT_SHA256).map_err(db::invalid)?,
        ..attachment.clone()
    })
}

pub(crate) fn subtract_item_quota(
    conn: &Connection,
    board: board_core::BoardId,
    item: ItemId,
) -> Result<()> {
    let size: u64 = conn
        .query_row(
            "SELECT COALESCE(SUM(size),0) FROM attachments WHERE item_id=?",
            [item.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if size > 0 {
        let changed = conn
            .execute(
                "UPDATE boards SET attachment_bytes=attachment_bytes-? WHERE id=? AND attachment_bytes>=?",
                params![db::integer(size)?, board.to_string(), db::integer(size)?],
            )
            .map_err(db::error)?;
        if changed != 1 {
            return Err(StoreError::Internal(
                "board attachment byte counter underflow".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn backup(path: &Path, dest: &Path) -> Result<Vec<BlobDigest>> {
    if dest.exists() {
        return Err(StoreError::Invalid(
            "backup destination must not exist".into(),
        ));
    }
    let destination = dest
        .to_str()
        .ok_or_else(|| StoreError::Invalid("backup destination path must be valid UTF-8".into()))?;
    let mut snapshot_created = false;
    let result = (|| {
        let conn = Connection::open(path).map_err(db::error)?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(db::error)?;
        conn.execute("VACUUM INTO ?", [destination])
            .map_err(db::error)?;
        snapshot_created = true;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| StoreError::Unavailable(error.to_string()))?;
        drop(conn);

        let snapshot = Connection::open_with_flags(
            dest,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db::error)?;
        let mut statement = snapshot
            .prepare("SELECT blob_key,size,sha256 FROM attachments ORDER BY blob_key")
            .map_err(db::error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    db::unsigned(row, 1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(db::error)?;
        let mut blobs = BTreeMap::<String, BlobDigest>::new();
        for row in rows {
            let (key, size, sha256) = row.map_err(db::error)?;
            let digest = BlobDigest {
                key: key.clone(),
                size,
                sha256: Sha256Hex::parse(&sha256).map_err(db::invalid)?,
            };
            if let Some(existing) = blobs.get(&key) {
                if existing != &digest {
                    return Err(StoreError::Internal(
                        "one blob key has inconsistent attachment metadata".into(),
                    ));
                }
            } else {
                blobs.insert(key, digest);
            }
        }
        Ok(blobs.into_values().collect())
    })();
    if result.is_err() && snapshot_created {
        match std::fs::remove_file(dest) {
            Ok(()) | Err(_) => {}
        }
    }
    result
}
