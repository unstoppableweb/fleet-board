//! Attachments, their blob state rows and the erasure ledger, as in
//! the SQLite store. The store does no blob I/O. It keeps one
//! `blob_states` row for each digest key. A write that adds a
//! reference to the key, or records its erasure, locks that row first.
//!
//! The generation of a state row counts the publications of its key.
//! The store keeps this counter. It is not the generation of an object
//! in an object store. The first reference of a key with no live
//! attachment starts the next publication. An erasure record holds the
//! generation that was current when the key lost its last reference.
//! The daemon reads that generation with the check, and an `ErasedAt`
//! acknowledgement names it. The record goes only when the named
//! generation is the generation of the record and of the state row,
//! and no attachment uses the key. So a reuse and a new delete of the
//! key between the check and the acknowledgement keep the newer
//! record. A key-only `Erased` acknowledgement, for a caller that read
//! no generation, checks the record against the state row.

use std::collections::{BTreeSet, HashMap};

use board_core::{
    AgentId, AgentName, AgentRef, Attachment, AttachmentId, AttachmentName, Comment, CommentId,
    ConflictReason, ContentType, Event, EventBody, ItemId, Page, PageRequest, Sha256Hex, StoreId,
    Timestamp, input::Precondition,
};
use board_store::{
    AttachmentAdmission, BlobErasure, ForbiddenReason, NewAttachment, Snapshot, StoreError,
};

use super::{
    emit_all, load, member, precondition, read::hidden, refresh_activity, stored, uses_board_admin,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, head, integer, invalid, unsigned},
    ops::{page, require_member, token},
};

/// The columns that [`attachment`] reads, in its order.
const COLUMNS: &str = "id,board_id,item_id,comment_id,name,size,content_type,sha256,uploader,\
                       uploader_name,created_at";

/// The most comments that one hydration statement names.
const BATCH: usize = 500;

fn attachment(row: &postgres::Row) -> Result<Attachment> {
    Ok(Attachment {
        id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
        board_id: col::<&str>(row, 1)?.parse().map_err(invalid)?,
        item_id: col::<&str>(row, 2)?.parse().map_err(invalid)?,
        comment_id: col::<Option<&str>>(row, 3)?
            .map(|id| id.parse().map_err(invalid))
            .transpose()?,
        name: AttachmentName::try_from(col::<String>(row, 4)?).map_err(invalid)?,
        size: unsigned(col(row, 5)?)?,
        content_type: ContentType::parse(col::<&str>(row, 6)?).map_err(invalid)?,
        sha256: Sha256Hex::parse(col::<&str>(row, 7)?).map_err(invalid)?,
        uploader: AgentRef {
            id: col::<&str>(row, 8)?.parse().map_err(invalid)?,
            name: AgentName::parse(col::<&str>(row, 9)?).map_err(invalid)?,
            presence: None,
        },
        created_at: Timestamp(col(row, 10)?),
    })
}

/// An attachment and the blob key of its bytes.
fn by_id(c: &mut Conn<'_, '_>, id: AttachmentId) -> Result<(Attachment, String)> {
    let sql = format!("SELECT {COLUMNS},blob_key FROM @.attachments WHERE id=$1");
    let row = c
        .opt(&sql, &[&id.to_string()])?
        .ok_or(StoreError::NotFound { what: "attachment" })?;
    Ok((attachment(&row)?, col(&row, 11)?))
}

pub(in crate::store) fn get(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    id: AttachmentId,
) -> Result<Snapshot<Attachment>> {
    Ok(Snapshot {
        value: by_id(c, id)?.0,
        cursor: head(c, store)?,
    })
}

/// An attachment and its blob key. With a `member`, the board of the
/// attachment must hold that agent; an outsider sees no attachment.
pub(in crate::store) fn blob(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (id, member): (AttachmentId, Option<AgentId>),
) -> Result<Snapshot<(Attachment, String)>> {
    let value = by_id(c, id)?;
    if let Some(member) = member {
        require_member(c, value.0.board_id, member).map_err(|error| match error {
            StoreError::NotFound { .. }
            | StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                StoreError::NotFound { what: "attachment" }
            }
            error => error,
        })?;
    }
    Ok(Snapshot {
        value,
        cursor: head(c, store)?,
    })
}

/// The attachments of an item, or of one comment of it, in id order. A
/// hosted `member` must hold the item's board.
pub(in crate::store) fn list(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (item, comment, member): (ItemId, Option<CommentId>, Option<AgentId>),
    request: &PageRequest,
) -> Result<Page<Attachment>> {
    let detail = load(c, item, "item")?;
    if let Some(member) = member {
        require_member(c, detail.card.board_id, member).map_err(hidden)?;
    }
    if let Some(comment) = comment {
        let owning = c
            .opt(
                "SELECT item_id FROM @.comments WHERE id=$1",
                &[&comment.to_string()],
            )?
            .map(|row| col::<String>(&row, 0))
            .transpose()?;
        if owning != Some(item.to_string()) {
            // A hosted read answers a missing comment and a comment of
            // another item alike.
            return Err(if member.is_some() {
                StoreError::NotFound { what: "comment" }
            } else {
                StoreError::Invalid("comment must belong to the requested item".into())
            });
        }
    }
    let after: Option<String> = token(request)?;
    let (column, owner) = match comment {
        Some(comment) => ("comment_id", comment.to_string()),
        None => ("item_id", item.to_string()),
    };
    let sql = format!(
        "SELECT {COLUMNS} FROM @.attachments WHERE {column}=$1 AND id>$2 ORDER BY id LIMIT $3"
    );
    let rows = c.rows(
        &sql,
        &[
            &owner,
            &after.unwrap_or_default(),
            &(i64::from(request.limit) + 1),
        ],
    )?;
    let items = rows.iter().map(attachment).collect::<Result<Vec<_>>>()?;
    let cursor = head(c, store)?;
    page(items, request, cursor, |attachment| {
        attachment.id.to_string()
    })
}

/// What upload admission reads before it takes a byte of the body.
pub(in crate::store) fn admission(
    c: &mut Conn<'_, '_>,
    (item, comment, agent): (ItemId, Option<CommentId>, AgentId),
) -> Result<AttachmentAdmission> {
    let card = load(c, item, "item")?.card;
    let row = c.row(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2),\
         attachment_bytes, name FROM @.boards WHERE id=$1",
        &[&card.board_id.to_string(), &agent.to_string()],
    )?;
    let (member, used_bytes, board_name) = (
        col::<bool>(&row, 0)?,
        unsigned(col(&row, 1)?)?,
        col::<String>(&row, 2)?,
    );
    let (comment_on_item, comment_deleted) = match comment {
        None => (true, false),
        Some(comment) => c
            .opt(
                "SELECT deleted_at IS NOT NULL FROM @.comments WHERE id=$1 AND item_id=$2",
                &[&comment.to_string(), &item.to_string()],
            )?
            .map(|row| col::<bool>(&row, 0))
            .transpose()?
            .map_or((false, false), |deleted| (true, deleted)),
    };
    Ok(AttachmentAdmission {
        card,
        member,
        comment_on_item,
        comment_deleted,
        used_bytes,
        total_used_bytes: total_bytes(c)?,
        board_name,
    })
}

/// The attachment bytes of every board.
pub(in crate::store) fn total_bytes(c: &mut Conn<'_, '_>) -> Result<u64> {
    let row = c.row(
        "SELECT COALESCE(SUM(attachment_bytes),0)::int8 FROM @.boards",
        &[],
    )?;
    unsigned(col(&row, 0)?)
}

/// Whether the item is gone, or the comment is gone, deleted or on
/// another item.
pub(in crate::store) fn parent_deleted(
    c: &mut Conn<'_, '_>,
    (item, comment): (ItemId, Option<CommentId>),
) -> Result<bool> {
    c.flag(
        "SELECT NOT EXISTS(SELECT 1 FROM @.items WHERE id=$1) \
         OR ($2::text IS NOT NULL AND NOT EXISTS(SELECT 1 FROM @.comments \
         WHERE id=$2 AND item_id=$1 AND deleted_at IS NULL))",
        &[
            &item.to_string(),
            &comment.map(|comment| comment.to_string()),
        ],
    )
}

// Blob state and the erasure ledger.

/// Whether `key` has the form `sha256/` and 64 lowercase hex digits.
fn valid_key(key: &str) -> bool {
    key.strip_prefix("sha256/").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Gives `key` its state row and locks the row to the end of the
/// transaction. The row exists with no object too, so every operation
/// on the key locks the same row.
fn lock_state(c: &mut Conn<'_, '_>, key: &str) -> Result<()> {
    c.exec(
        "INSERT INTO @.blob_states(key) VALUES($1) ON CONFLICT(key) DO NOTHING",
        &[&key],
    )?;
    c.row(
        "SELECT 1 FROM @.blob_states WHERE key=$1 FOR UPDATE",
        &[&key],
    )?;
    Ok(())
}

/// A new reference to `key`. With no live attachment on the key, this
/// is the next publication of it: the generation moves on. Under live
/// attachments the object is the same one and the generation stays.
fn publish(c: &mut Conn<'_, '_>, key: &str) -> Result<()> {
    lock_state(c, key)?;
    c.exec(
        "UPDATE @.blob_states s SET generation=COALESCE(s.generation,0)+1 WHERE s.key=$1 \
         AND NOT EXISTS(SELECT 1 FROM @.attachments a WHERE a.blob_key=s.key)",
        &[&key],
    )?;
    Ok(())
}

/// Records `key` for erasure at the current generation of its state
/// row. A record that is there moves to that generation and keeps its
/// time.
fn record(c: &mut Conn<'_, '_>, key: &str, now: Timestamp) -> Result<()> {
    lock_state(c, key)?;
    c.exec(
        "UPDATE @.blob_states SET generation=1 WHERE key=$1 AND generation IS NULL",
        &[&key],
    )?;
    c.exec(
        "INSERT INTO @.blob_erasures AS e(key,at,generation) \
         SELECT key,$2::int8,generation FROM @.blob_states WHERE key=$1 \
         ON CONFLICT(key) DO UPDATE SET generation=excluded.generation \
         WHERE e.generation IS DISTINCT FROM excluded.generation",
        &[&key, &now.0],
    )?;
    Ok(())
}

/// Records the keys that no attachment uses. Each deleted object in
/// `sources` (an attachment, its comment or item) owns the record.
pub(super) fn record_unused(
    m: &mut Mutation<'_, '_>,
    keys: &[String],
    sources: &[String],
) -> Result<()> {
    let now = m.ctx.now;
    // Lock the state rows in key order before any check, so that a
    // caller with several keys never takes the locks in another order.
    let mut keys: Vec<&String> = keys.iter().collect();
    keys.sort_unstable();
    keys.dedup();
    for key in &keys {
        lock_state(&mut m.c, key)?;
    }
    for key in keys {
        let used = m.c.flag(
            "SELECT EXISTS(SELECT 1 FROM @.attachments WHERE blob_key=$1)",
            &[key],
        )?;
        if used {
            continue;
        }
        record(&mut m.c, key, now)?;
        for source in sources {
            m.c.exec(
                "INSERT INTO @.blob_erasure_sources(key,comment_id) VALUES($1,$2) \
                 ON CONFLICT DO NOTHING",
                &[key, source],
            )?;
        }
    }
    Ok(())
}

/// A published file whose attachment commit failed: nothing uses it,
/// and no delete owns the record.
pub(in crate::store) fn record_orphan(m: &mut Mutation<'_, '_>, key: &str) -> Result<()> {
    if !valid_key(key) {
        return Err(StoreError::Invalid(
            "a blob key is sha256/ and 64 lowercase hex digits".into(),
        ));
    }
    let now = m.ctx.now;
    record(&mut m.c, key, now)
}

/// Removes the records that the daemon handled. The state rows of the
/// keys are locked in key order first. `ErasedAt` removes the record
/// while the named generation is the generation of the record and of
/// the state row, and no attachment uses the key. `Erased` removes it
/// while the generation of the record is the current one and no
/// attachment uses the key. `InUse` removes it while an attachment
/// still uses the key.
pub(in crate::store) fn finish(m: &mut Mutation<'_, '_>, done: &[BlobErasure]) -> Result<()> {
    let mut keys: Vec<&str> = done
        .iter()
        .map(|erasure| match erasure {
            BlobErasure::Erased(key)
            | BlobErasure::InUse(key)
            | BlobErasure::ErasedAt { key, .. } => key.as_str(),
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    m.c.rows(
        "SELECT 1 FROM @.blob_states WHERE key=ANY($1::text[]) ORDER BY key FOR UPDATE",
        &[&keys],
    )?;
    for erasure in done {
        match erasure {
            BlobErasure::ErasedAt { key, generation } => m.c.exec(
                "DELETE FROM @.blob_erasures e USING @.blob_states s \
                 WHERE e.key=$1 AND s.key=e.key AND e.generation=$2::int8::numeric \
                 AND s.generation=$2::int8::numeric \
                 AND NOT EXISTS(SELECT 1 FROM @.attachments a WHERE a.blob_key=e.key)",
                &[key, generation],
            )?,
            BlobErasure::Erased(key) => m.c.exec(
                "DELETE FROM @.blob_erasures e USING @.blob_states s \
                 WHERE e.key=$1 AND s.key=e.key AND e.generation=s.generation \
                 AND NOT EXISTS(SELECT 1 FROM @.attachments a WHERE a.blob_key=e.key)",
                &[key],
            )?,
            BlobErasure::InUse(key) => m.c.exec(
                "DELETE FROM @.blob_erasures WHERE key=$1 \
                 AND EXISTS(SELECT 1 FROM @.attachments WHERE blob_key=$1)",
                &[key],
            )?,
        };
    }
    Ok(())
}

/// The keys with erasure records, oldest record first.
pub(in crate::store) fn pending(c: &mut Conn<'_, '_>) -> Result<Vec<String>> {
    c.rows("SELECT key FROM @.blob_erasures ORDER BY at,key", &[])?
        .iter()
        .map(|row| col(row, 0))
        .collect()
}

/// The records and whether an attachment uses each key, in one
/// snapshot.
pub(in crate::store) fn checked(c: &mut Conn<'_, '_>) -> Result<Vec<(String, bool)>> {
    c.rows(
        "SELECT e.key,EXISTS(SELECT 1 FROM @.attachments a WHERE a.blob_key=e.key) \
         FROM @.blob_erasures e ORDER BY e.at,e.key",
        &[],
    )?
    .iter()
    .map(|row| Ok((col(row, 0)?, col(row, 1)?)))
    .collect()
}

/// As [`checked`], with the generation of each record, in the same
/// snapshot.
pub(in crate::store) fn checked_with_generation(
    c: &mut Conn<'_, '_>,
) -> Result<Vec<(String, bool, Option<i64>)>> {
    c.rows(
        "SELECT e.key,EXISTS(SELECT 1 FROM @.attachments a WHERE a.blob_key=e.key),\
         e.generation::int8 FROM @.blob_erasures e ORDER BY e.at,e.key",
        &[],
    )?
    .iter()
    .map(|row| Ok((col(row, 0)?, col(row, 1)?, Some(col(row, 2)?))))
    .collect()
}

/// The keys that the delete of `source` (a comment, item, board or
/// attachment id) recorded.
pub(in crate::store) fn sources(c: &mut Conn<'_, '_>, source: &str) -> Result<Vec<String>> {
    c.rows(
        "SELECT key FROM @.blob_erasure_sources WHERE comment_id=$1 ORDER BY key",
        &[&source],
    )?
    .iter()
    .map(|row| col(row, 0))
    .collect()
}

/// The keys of `keys` that an attachment uses.
pub(in crate::store) fn referenced(
    c: &mut Conn<'_, '_>,
    keys: &[String],
) -> Result<BTreeSet<String>> {
    key_set(
        c,
        "SELECT DISTINCT blob_key FROM @.attachments WHERE blob_key=ANY($1::text[])",
        keys,
    )
}

/// The keys of `keys` that have an erasure record.
pub(in crate::store) fn recorded(
    c: &mut Conn<'_, '_>,
    keys: &[String],
) -> Result<BTreeSet<String>> {
    key_set(
        c,
        "SELECT key FROM @.blob_erasures WHERE key=ANY($1::text[])",
        keys,
    )
}

fn key_set(c: &mut Conn<'_, '_>, sql: &str, keys: &[String]) -> Result<BTreeSet<String>> {
    c.rows(sql, &[&keys])?
        .iter()
        .map(|row| col(row, 0))
        .collect()
}

// Writes.

/// Writes the attachment count and the owner's activity time of an
/// item. The version and the update time stay, as in the SQLite store.
fn save_counts(c: &mut Conn<'_, '_>, item: &board_core::ItemDetail) -> Result<()> {
    let (card, data) = stored(item)?;
    c.exec(
        "UPDATE @.items SET attachment_count=$2,owner_active_at=$3,card=$4,data=$5 WHERE id=$1",
        &[
            &item.card.id.to_string(),
            &integer(item.card.attachment_count)?,
            &item.card.owner_liveness_at().map(|at| at.0),
            &card,
            &data,
        ],
    )?;
    Ok(())
}

/// The events of one attachment write: its own, and the owner's
/// activity when the owner made the write.
fn emit_change(
    m: &mut Mutation<'_, '_>,
    item: &mut board_core::ItemDetail,
    attachment: &Attachment,
    added: bool,
) -> Result<()> {
    let owner = refresh_activity(m, &mut item.card);
    save_counts(&mut m.c, item)?;
    let (board, id) = (attachment.board_id, attachment.item_id);
    let (card, attachment) = (item.card.clone(), attachment.clone());
    let body = if added {
        EventBody::AttachmentAdded {
            item: card,
            attachment,
        }
    } else {
        EventBody::AttachmentRemoved {
            item: card,
            attachment,
        }
    };
    let mut events = vec![(board, id, body)];
    if let Some(owner) = owner {
        let at = item.card.owner_active_at.ok_or_else(|| {
            StoreError::Internal("owner activity event requires an activity timestamp".into())
        })?;
        events.push((
            board,
            id,
            EventBody::OwnerActivity {
                item_id: id,
                owner,
                at,
            },
        ));
    }
    emit_all(m, events)
}

/// The checks of an upload, in this order: the key, the item, the
/// comment, the uploader's board, the owner guard, the quotas and the
/// comment cap. Returns the item.
fn admit(m: &mut Mutation<'_, '_>, new: &NewAttachment) -> Result<board_core::ItemDetail> {
    if new.blob.key != format!("sha256/{}", new.blob.sha256) {
        return Err(StoreError::Invalid(
            "attachment blob key must match sha256/<digest>".into(),
        ));
    }
    let item = load(&mut m.c, new.item, "item")?;
    if let Some(comment) = new.comment {
        let row = m.c.opt(
            "SELECT item_id,deleted_at IS NOT NULL FROM @.comments WHERE id=$1",
            &[&comment.to_string()],
        )?;
        let on_item = |row: &postgres::Row| {
            col::<&str>(row, 0).is_ok_and(|owner| owner == new.item.to_string())
        };
        let Some(row) = row.filter(on_item) else {
            return Err(StoreError::Invalid(
                "comment must belong to the item".into(),
            ));
        };
        // An upload staged before a delete cannot publish to the
        // tombstone; the write checks again in its transaction.
        if col::<bool>(&row, 1)? {
            return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
        }
    }
    member(m, item.card.board_id, "item")?;
    let board = item.card.board_id.to_string();
    let row = m.c.row(
        "SELECT attachment_bytes, name FROM @.boards WHERE id=$1",
        &[&board],
    )?;
    let (used, board_name) = (unsigned(col(&row, 0)?)?, col::<String>(&row, 1)?);
    if new.if_board.is_some_and(|b| b != item.card.board_id) {
        return Err(StoreError::Conflict(ConflictReason::BoardMismatch {
            board: item.card.board_id,
            board_name: Some(board_name),
        }));
    }
    precondition(
        &item.card,
        Precondition {
            if_owner: new.if_owner,
            ..Precondition::default()
        },
    )?;
    if used > new.quota_bytes || new.blob.size > new.quota_bytes.saturating_sub(used) {
        return Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used,
            limit: new.quota_bytes,
        }));
    }
    let total_used = total_bytes(&mut m.c)?;
    if total_used > new.total_quota_bytes
        || new.blob.size > new.total_quota_bytes.saturating_sub(total_used)
    {
        return Err(StoreError::Conflict(ConflictReason::StorageFull {
            used: Some(total_used),
            limit: new.total_quota_bytes,
        }));
    }
    if new.blob.size > i64::MAX.unsigned_abs().saturating_sub(used)
        || new.blob.size > i64::MAX.unsigned_abs().saturating_sub(total_used)
    {
        return Err(StoreError::Invalid(
            "attachment byte counter exceeds the integer range".into(),
        ));
    }
    if let Some(comment) = new.comment {
        let row = m.c.row(
            "SELECT COUNT(*)::int8 FROM @.attachments WHERE comment_id=$1",
            &[&comment.to_string()],
        )?;
        if unsigned(col(&row, 0)?)? >= board_core::limits::ATTACHMENTS_PER_COMMENT {
            return Err(StoreError::Conflict(ConflictReason::TooManyAttachments {
                limit: board_core::limits::ATTACHMENTS_PER_COMMENT,
            }));
        }
    }
    Ok(item)
}

/// Records an uploaded blob as an attachment of an item or of one of
/// its comments, within the quotas.
pub(in crate::store) fn add(m: &mut Mutation<'_, '_>, new: NewAttachment) -> Result<Attachment> {
    let mut item = admit(m, &new)?;
    let board = item.card.board_id.to_string();
    let uploader = m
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
        created_at: m.ctx.now,
    };
    // The state row is locked, and the generation moves on for a key
    // with no live attachment, before the first reference to the key.
    publish(&mut m.c, &new.blob.key)?;
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &attachment.id.to_string(), &board, &attachment.item_id.to_string(),
        &attachment.comment_id.map(|id| id.to_string()), &new.blob.key,
        &attachment.name.as_str(), &integer(attachment.size)?, &attachment.content_type.as_str(),
        &attachment.sha256.as_str(), &uploader.id.to_string(), &uploader.name.as_str(),
        &attachment.created_at.0,
    ];
    m.c.exec(
        "INSERT INTO @.attachments(id,board_id,item_id,comment_id,blob_key,name,size,\
         content_type,sha256,uploader,uploader_name,created_at) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        params,
    )?;
    m.c.exec(
        "UPDATE @.boards SET attachment_bytes=attachment_bytes+$2 WHERE id=$1",
        &[&board, &integer(attachment.size)?],
    )?;
    item.card.attachment_count = item
        .card
        .attachment_count
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("item attachment count overflow".into()))?;
    emit_change(m, &mut item, &attachment, true)?;
    Ok(attachment)
}

/// Removes an attachment. Its uploader, the item's owner and a board
/// admin may. A key that no attachment uses any more is recorded for
/// erasure.
pub(in crate::store) fn delete(
    m: &mut Mutation<'_, '_>,
    (id, pre): (AttachmentId, Precondition),
) -> Result<Attachment> {
    let (attachment, key) = by_id(&mut m.c, id)?;
    let mut item = load(&mut m.c, attachment.item_id, "item")?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let owner = item
        .card
        .owner
        .as_ref()
        .is_some_and(|owner| owner.id == actor);
    if attachment.uploader.id != actor && !owner && !uses_board_admin(m, attachment.board_id)? {
        return Err(StoreError::Forbidden(ForbiddenReason::AttachmentRemoval {
            board: attachment.board_id,
        }));
    }
    precondition(&item.card, pre)?;
    let board = attachment.board_id.to_string();
    // The state row is locked before the reference goes.
    lock_state(&mut m.c, &key)?;
    m.c.exec("DELETE FROM @.attachments WHERE id=$1", &[&id.to_string()])?;
    // The attachment and its comment or item own the record.
    let parent = attachment.comment_id.map_or_else(
        || attachment.item_id.to_string(),
        |comment| comment.to_string(),
    );
    record_unused(m, &[key], &[id.to_string(), parent])?;
    let size = integer(attachment.size)?;
    let changed = m.c.exec(
        "UPDATE @.boards SET attachment_bytes=attachment_bytes-$2 WHERE id=$1 \
         AND attachment_bytes>=$2",
        &[&board, &size],
    )?;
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
    emit_change(m, &mut item, &attachment, false)?;
    Ok(attachment)
}

/// Removes every attachment of one comment that a delete removes:
/// the rows, the board byte counter and the item's attachment count,
/// with an `attachment_removed` event each. The blob keys are recorded
/// for erasure. Returns the redacted attachment metadata.
pub(in crate::store) fn remove_comment_attachments(
    m: &mut Mutation<'_, '_>,
    item: &mut board_core::ItemDetail,
    comment: CommentId,
) -> Result<Vec<Attachment>> {
    let removed = by_comments(&mut m.c, &[comment], None)?
        .remove(&comment)
        .unwrap_or_default();
    let keys: Vec<String> =
        m.c.rows(
            "SELECT DISTINCT blob_key FROM @.attachments WHERE comment_id=$1",
            &[&comment.to_string()],
        )?
        .iter()
        .map(|row| col(row, 0))
        .collect::<Result<_>>()?;
    let board = item.card.board_id.to_string();
    for attachment in &removed {
        m.c.exec(
            "DELETE FROM @.attachments WHERE id=$1",
            &[&attachment.id.to_string()],
        )?;
        let size = integer(attachment.size)?;
        let changed = m.c.exec(
            "UPDATE @.boards SET attachment_bytes=attachment_bytes-$2 WHERE id=$1 \
             AND attachment_bytes>=$2",
            &[&board, &size],
        )?;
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
        let mut redacted = attachment.clone();
        redacted.redact_file_metadata();
        save_counts(&mut m.c, item)?;
        super::emit(
            m,
            redacted.board_id,
            redacted.item_id,
            EventBody::AttachmentRemoved {
                item: item.card.clone(),
                attachment: redacted,
            },
        )?;
    }
    record_unused(m, &keys, &[comment.to_string()])?;
    Ok(removed
        .iter()
        .map(|a| {
            let mut r = a.clone();
            r.redact_file_metadata();
            r
        })
        .collect())
}

// Comment hydration.

/// The attachments of `ids`, by comment. With a `member`, only those on
/// boards that the agent holds.
fn by_comments(
    c: &mut Conn<'_, '_>,
    ids: &[CommentId],
    member: Option<AgentId>,
) -> Result<HashMap<CommentId, Vec<Attachment>>> {
    let scope = if member.is_some() {
        " AND board_id IN (SELECT board_id FROM @.board_members WHERE agent_id=$2)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT {COLUMNS} FROM @.attachments WHERE comment_id=ANY($1::text[]){scope} \
         ORDER BY comment_id,id"
    );
    let who = member.map(|member| member.to_string());
    let mut found: HashMap<CommentId, Vec<Attachment>> = HashMap::new();
    for batch in ids.chunks(BATCH) {
        let texts: Vec<String> = batch.iter().map(ToString::to_string).collect();
        let rows = match &who {
            Some(who) => c.rows(&sql, &[&texts, who])?,
            None => c.rows(&sql, &[&texts])?,
        };
        for row in &rows {
            let one = attachment(row)?;
            if let Some(comment) = one.comment_id {
                found.entry(comment).or_default().push(one);
            }
        }
    }
    Ok(found)
}

/// Sets the live attachments of each comment.
pub(in crate::store) fn hydrate_comments(
    c: &mut Conn<'_, '_>,
    comments: &mut [Comment],
) -> Result<()> {
    let ids: Vec<CommentId> = comments.iter().map(|comment| comment.id).collect();
    let mut found = by_comments(c, &ids, None)?;
    for comment in comments {
        comment.attachments = found.remove(&comment.id).unwrap_or_default();
    }
    Ok(())
}

/// The comment that an event carries, when it carries one.
fn comment_of(body: &mut EventBody) -> Option<&mut Comment> {
    match body {
        EventBody::CommentAdded { comment, .. }
        | EventBody::CommentEdited { comment, .. }
        | EventBody::ThreadResolved { root: comment }
        | EventBody::ThreadReopened { root: comment } => Some(comment),
        _ => None,
    }
}

/// Sets the live attachments of each comment that an event carries. A
/// root can head several thread events, so each id is read once.
pub(in crate::store) fn hydrate_comment_events(
    c: &mut Conn<'_, '_>,
    events: &mut [Event],
    member: Option<AgentId>,
) -> Result<()> {
    let ids: BTreeSet<CommentId> = events
        .iter_mut()
        .filter_map(|event| comment_of(&mut event.body).map(|comment| comment.id))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<CommentId> = ids.into_iter().collect();
    let found = by_comments(c, &ids, member)?;
    for event in events {
        if let Some(comment) = comment_of(&mut event.body) {
            comment.attachments = found.get(&comment.id).cloned().unwrap_or_default();
        }
    }
    Ok(())
}
