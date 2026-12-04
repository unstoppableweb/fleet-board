use std::{collections::BTreeSet, sync::Arc};

use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, AgentId, AttachmentName, BlobDigest, CommentBody,
    CommentId, CommentKind, ConflictReason, ContentType, EventBody, EventKind, IdempotencyKey,
    ItemId, PageRequest, Sha256Hex, Timestamp,
    input::{Position, Precondition, SetOwner},
};

use super::{CaseResult, context, context_as, item_input, make_board, make_item};
use crate::{BlobErasure, ErasureSource, Idempotency, NewAttachment, Store, StoreError, WriteCtx};

#[expect(
    clippy::option_option,
    reason = "mirrors the Store's tri-state if_owner precondition"
)]
pub(super) fn attachment_input(
    item: ItemId,
    comment: Option<CommentId>,
    blob_key: &str,
    name: &str,
    size: u64,
    quota_bytes: u64,
    if_owner: Option<Option<AgentId>>,
) -> CaseResult<NewAttachment> {
    let sha256 = Sha256Hex::parse(&"a".repeat(64))
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    let content_type = ContentType::parse("application/octet-stream")
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    Ok(NewAttachment {
        item,
        comment,
        blob: BlobDigest {
            key: blob_key.to_owned(),
            size,
            sha256,
        },
        name: AttachmentName::sanitize(name),
        content_type,
        quota_bytes,
        total_quota_bytes: u64::MAX,
        if_owner,
    })
}

/// Pins daemon-wide attachment accounting across boards and deletion.
#[doc(hidden)]
pub async fn attachment_total_usage_contract(store: Arc<dyn Store>) -> CaseResult {
    let first_board = make_board(&store, "attachments-total-first", 1).await?;
    let actor = context(store.as_ref(), 2).await?;
    let first_item = make_item(&store, first_board.board.id, None, "first total item", 3)
        .await?
        .item;
    assert_eq!(store.attachment_bytes_total().await?, 0);
    assert!(!store.has_attachments().await?);

    let first = store
        .add_attachment(
            &actor,
            attachment_input(
                first_item.id,
                None,
                "total-first",
                "first.bin",
                7,
                100,
                None,
            )?,
        )
        .await?
        .value;
    assert_eq!(store.attachment_bytes_total().await?, 7);
    let first_admission = store
        .attachment_admission(first_item.id, None, agent_id(&actor)?)
        .await?;
    assert_eq!(first_admission.used_bytes, 7);
    assert_eq!(first_admission.total_used_bytes, 7);

    let second_board = make_board(&store, "attachments-total-second", 4).await?;
    let second_item = make_item(&store, second_board.board.id, None, "second total item", 5)
        .await?
        .item;
    let second = store
        .add_attachment(
            &actor,
            attachment_input(
                second_item.id,
                None,
                "total-second",
                "second.bin",
                11,
                100,
                None,
            )?,
        )
        .await?
        .value;
    assert_eq!(store.attachment_bytes_total().await?, 18);
    assert_eq!(
        store
            .attachment_admission(second_item.id, None, agent_id(&actor)?)
            .await?
            .total_used_bytes,
        18
    );

    store.delete_attachment(&actor, first.id, None).await?;
    assert_eq!(store.attachment_bytes_total().await?, 11);
    assert_eq!(
        store
            .attachment_admission(second_item.id, None, agent_id(&actor)?)
            .await?
            .total_used_bytes,
        11
    );
    store.delete_attachment(&actor, second.id, None).await?;
    assert_eq!(store.attachment_bytes_total().await?, 0);
    assert!(!store.has_attachments().await?);

    // A zero-byte attachment adds no bytes but is a row (the adoption rule).
    let empty = store
        .add_attachment(
            &actor,
            attachment_input(
                second_item.id,
                None,
                "total-empty",
                "empty.bin",
                0,
                100,
                None,
            )?,
        )
        .await?
        .value;
    assert_eq!(store.attachment_bytes_total().await?, 0);
    assert!(store.has_attachments().await?);
    store.delete_attachment(&actor, empty.id, None).await?;
    assert!(!store.has_attachments().await?);
    Ok(())
}

/// Pins the daemon-wide transactional attachment quota.
#[doc(hidden)]
pub async fn attachment_storage_full_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-storage-full", 20).await?;
    let actor = context(store.as_ref(), 21).await?;
    let item = make_item(&store, board.board.id, None, "storage full item", 22)
        .await?
        .item;
    let first = NewAttachment {
        total_quota_bytes: 10,
        ..attachment_input(
            item.id,
            None,
            "storage-full-first",
            "first.bin",
            10,
            100,
            None,
        )?
    };
    store.add_attachment(&actor, first).await?;
    let over = NewAttachment {
        total_quota_bytes: 10,
        ..attachment_input(item.id, None, "storage-full-over", "over.bin", 1, 100, None)?
    };
    assert!(matches!(
        store.add_attachment(&actor, over).await,
        Err(StoreError::Conflict(ConflictReason::StorageFull {
            used: 10,
            limit: 10,
        }))
    ));
    assert_eq!(store.attachment_bytes_total().await?, 10);
    Ok(())
}

/// Pins the live method probe and its seven-day expiry boundary.
#[doc(hidden)]
pub async fn idempotency_method_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-idempotency-method", 30).await?;
    let mut actor = context(store.as_ref(), 32).await?;
    let item = make_item(&store, board.board.id, None, "method probe item", 32)
        .await?
        .item;
    let key = IdempotencyKey::parse("method-probe")?;
    actor.idempotency = Some(Idempotency {
        key: key.clone(),
        method: "attachment.add".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([7; 32]),
    });
    store
        .add_attachment(
            &actor,
            attachment_input(
                item.id,
                None,
                "method-probe-blob",
                "probe.bin",
                1,
                100,
                None,
            )?,
        )
        .await?;
    let agent = agent_id(&actor)?;
    assert_eq!(
        store
            .idempotency_method(agent, &key, board_core::Timestamp(604_800_032))
            .await?,
        Some("attachment.add".to_owned())
    );
    assert_eq!(
        store
            .idempotency_method(agent, &key, board_core::Timestamp(604_800_033))
            .await?,
        None
    );
    assert_eq!(
        store
            .idempotency_method(
                agent,
                &IdempotencyKey::parse("unknown-method-probe")?,
                board_core::Timestamp(32),
            )
            .await?,
        None
    );

    let other_key = IdempotencyKey::parse("other-method-probe")?;
    let mut other_actor = context(store.as_ref(), 33).await?;
    other_actor.idempotency = Some(Idempotency {
        key: other_key.clone(),
        method: "create_board".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([8; 32]),
    });
    store
        .create_board(
            &other_actor,
            super::board_input("method-probe-other", None)?,
        )
        .await?;
    assert_eq!(
        store
            .idempotency_method(
                agent_id(&other_actor)?,
                &other_key,
                board_core::Timestamp(33)
            )
            .await?,
        Some("create_board".to_owned())
    );
    Ok(())
}

fn agent_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

/// Pins the upload admission read: membership, the comment's item, and the
/// board's bytes in use as attachments are added and removed.
#[doc(hidden)]
pub async fn attachment_usage_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-usage", 1).await?;
    let actor = context(store.as_ref(), 2).await?;
    let outsider = context_as(store.as_ref(), "attachment-usage-outsider", 4).await?;
    let item = make_item(&store, board.board.id, None, "attachment usage", 3)
        .await?
        .item;
    let other = make_item(&store, board.board.id, None, "other item", 5)
        .await?
        .item;
    let comment = add_comment(store.as_ref(), &actor, item.id, 6).await?;
    let used = |admission: crate::AttachmentAdmission| admission.used_bytes;
    let agent = agent_id(&actor)?;

    let admission = store.attachment_admission(item.id, None, agent).await?;
    assert_eq!(admission.card.id, item.id);
    assert!(admission.member);
    assert!(admission.comment_on_item);
    assert_eq!(admission.used_bytes, 0);
    assert!(
        !store
            .attachment_admission(item.id, None, agent_id(&outsider)?)
            .await?
            .member
    );
    assert!(
        store
            .attachment_admission(item.id, Some(comment), agent)
            .await?
            .comment_on_item
    );
    assert!(
        !store
            .attachment_admission(other.id, Some(comment), agent)
            .await?
            .comment_on_item
    );

    let first = store
        .add_attachment(
            &actor,
            attachment_input(item.id, None, "usage-first", "first.bin", 7, 100, None)?,
        )
        .await?;
    assert_eq!(
        used(store.attachment_admission(item.id, None, agent).await?),
        7
    );
    store
        .add_attachment(
            &actor,
            attachment_input(other.id, None, "usage-second", "second.bin", 11, 100, None)?,
        )
        .await?;
    // The quota is per board: an upload to any of its items counts.
    assert_eq!(
        used(store.attachment_admission(item.id, None, agent).await?),
        18
    );
    store
        .delete_attachment(&actor, first.value.id, None)
        .await?;
    assert_eq!(
        used(store.attachment_admission(item.id, None, agent).await?),
        11
    );
    // A standalone attachment delete records the file whose last use it
    // removed, owned by that attachment delete and by the
    // attachment's item here (it has no comment), so that delete and a
    // later item delete answer for it.
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-first".to_owned()]
    );
    assert_eq!(
        store.checked_blob_erasures().await?,
        vec![("usage-first".to_owned(), false)]
    );
    for source in [
        ErasureSource::Attachment(first.value.id),
        ErasureSource::Item(item.id),
    ] {
        assert_eq!(
            store.delete_blob_erasures(source).await?,
            vec!["usage-first".to_owned()],
            "{source:?}"
        );
    }
    store
        .finish_blob_erasures(vec![BlobErasure::Erased("usage-first".to_owned())])
        .await?;
    // On a comment, the record is the comment's; a shared key is never
    // recorded.
    let holder = add_comment(store.as_ref(), &actor, item.id, 17).await?;
    let mut removed = Vec::new();
    for (key, name) in [
        ("usage-standalone", "standalone.bin"),
        ("usage-second", "shared.bin"),
    ] {
        removed.push(
            store
                .add_attachment(
                    &actor,
                    attachment_input(item.id, Some(holder), key, name, 3, 100, None)?,
                )
                .await?
                .value
                .id,
        );
    }
    for id in &removed {
        store.delete_attachment(&actor, *id, None).await?;
    }
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-standalone".to_owned()],
        "the exclusive key only"
    );
    assert_eq!(
        store.comment_blob_erasures(holder).await?,
        vec!["usage-standalone".to_owned()]
    );
    // Each attachment delete answers only for its own file: the delete of
    // the shared one owns no record.
    assert_eq!(
        store
            .delete_blob_erasures(ErasureSource::Attachment(removed[0]))
            .await?,
        vec!["usage-standalone".to_owned()]
    );
    assert_eq!(
        store
            .delete_blob_erasures(ErasureSource::Attachment(removed[1]))
            .await?,
        Vec::<String>::new()
    );
    store
        .finish_blob_erasures(vec![BlobErasure::Erased("usage-standalone".to_owned())])
        .await?;
    assert_eq!(
        used(store.attachment_admission(item.id, None, agent).await?),
        11
    );

    // An upload staged for a comment that is deleted before the publish:
    // admission refuses the tombstone, and so does the write.
    let staged = add_comment(store.as_ref(), &actor, item.id, 12).await?;
    assert!(
        !store
            .attachment_admission(item.id, Some(staged), agent)
            .await?
            .comment_deleted
    );
    store.delete_comment(&actor, staged).await?;
    let after = store
        .attachment_admission(item.id, Some(staged), agent)
        .await?;
    assert!(after.comment_on_item);
    assert!(after.comment_deleted);
    let published = store
        .add_attachment(
            &actor,
            attachment_input(
                item.id,
                Some(staged),
                "usage-staged",
                "staged.bin",
                5,
                100,
                None,
            )?,
        )
        .await;
    assert!(
        matches!(
            published,
            Err(StoreError::Conflict(ConflictReason::CommentDeleted))
        ),
        "{published:?}"
    );
    assert_eq!(
        store
            .list_attachments(item.id, Some(staged), PageRequest::first())
            .await?
            .items,
        Vec::new()
    );
    assert_eq!(
        used(store.attachment_admission(item.id, None, agent).await?),
        11
    );

    // A delete records each blob that no attachment uses any more,
    // for the daemon to erase: an exclusive key, never a shared one.
    let owner = add_comment(store.as_ref(), &actor, item.id, 13).await?;
    for (key, name) in [
        ("usage-exclusive", "exclusive.bin"),
        ("usage-second", "shared.bin"),
    ] {
        store
            .add_attachment(
                &actor,
                attachment_input(item.id, Some(owner), key, name, 3, 100, None)?,
            )
            .await?;
    }
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    store.delete_comment(&actor, owner).await?;
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-exclusive".to_owned()]
    );
    // The record names the delete that made it, so that delete
    // alone answers for it.
    assert_eq!(
        store.comment_blob_erasures(owner).await?,
        vec!["usage-exclusive".to_owned()]
    );
    store
        .finish_blob_erasures(vec![BlobErasure::Erased("usage-exclusive".to_owned())])
        .await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    assert_eq!(
        store.comment_blob_erasures(owner).await?,
        Vec::<String>::new()
    );

    // A stale acknowledgement: the daemon found the key in use
    // again, and before it acknowledged that, a delete removed the key's
    // last use. The record is now the newer delete's obligation and stays.
    let first = add_comment(store.as_ref(), &actor, item.id, 14).await?;
    store
        .add_attachment(
            &actor,
            attachment_input(item.id, Some(first), "usage-reused", "a.bin", 3, 100, None)?,
        )
        .await?;
    store.delete_comment(&actor, first).await?;
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-reused".to_owned()]
    );
    let reuser = add_comment(store.as_ref(), &actor, item.id, 15).await?;
    store
        .add_attachment(
            &actor,
            attachment_input(item.id, Some(reuser), "usage-reused", "b.bin", 3, 100, None)?,
        )
        .await?;
    // The daemon's check sees the key in use; the delete lands first.
    store.delete_comment(&actor, reuser).await?;
    store
        .finish_blob_erasures(vec![BlobErasure::InUse("usage-reused".to_owned())])
        .await?;
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-reused".to_owned()],
        "a stale in-use acknowledgement left the newer obligation"
    );
    // One record, owned by both deletes: each one answers for it.
    for deleted in [first, reuser] {
        assert_eq!(
            store.comment_blob_erasures(deleted).await?,
            vec!["usage-reused".to_owned()]
        );
    }
    // An in-use acknowledgement while the key is still used removes it.
    let keeper = add_comment(store.as_ref(), &actor, item.id, 16).await?;
    store
        .add_attachment(
            &actor,
            attachment_input(item.id, Some(keeper), "usage-reused", "c.bin", 3, 100, None)?,
        )
        .await?;
    store
        .finish_blob_erasures(vec![BlobErasure::InUse("usage-reused".to_owned())])
        .await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());

    // A published file whose attachment commit failed is recorded
    // once, with no event.
    let head = store.head().await?;
    store.record_blob_erasure("usage-orphan".to_owned()).await?;
    store.record_blob_erasure("usage-orphan".to_owned()).await?;
    // No delete owns it, so no delete answers for it.
    assert_eq!(
        store.comment_blob_erasures(owner).await?,
        Vec::<String>::new()
    );
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec!["usage-orphan".to_owned()]
    );
    assert_eq!(store.head().await?, head, "bookkeeping writes no event");
    store
        .finish_blob_erasures(vec![BlobErasure::Erased("usage-orphan".to_owned())])
        .await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    Ok(())
}

pub(super) async fn add_comment(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    now: i64,
) -> CaseResult<CommentId> {
    let mut ctx = ctx.clone();
    ctx.now = Timestamp(now);
    Ok(store
        .add_comment(
            &ctx,
            item,
            CommentBody::parse("Attachment conformance comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment
        .id)
}

/// Pins attachment CRUD, metadata hydration, card counts and event payloads.
#[doc(hidden)]
pub async fn attachment_crud_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-crud", 1).await?;
    let creator = context(store.as_ref(), 2).await?;
    let item = make_item(&store, board.board.id, None, "attachment item", 3)
        .await?
        .item;
    let other_item = make_item(&store, board.board.id, None, "other item", 4)
        .await?
        .item;
    let comment = add_comment(store.as_ref(), &creator, item.id, 5).await?;
    let other_comment = add_comment(store.as_ref(), &creator, other_item.id, 6).await?;

    // From a named client: the upload's event records it.
    let item_attachment = store
        .add_attachment(
            &WriteCtx {
                surface: Some(board_core::Surface::Web),
                ..creator.clone()
            },
            attachment_input(
                item.id,
                None,
                "crud-item-blob",
                "item.bin",
                5,
                100,
                Some(None),
            )?,
        )
        .await?;
    assert_eq!(item_attachment.events.len(), 1);
    assert_eq!(
        item_attachment.events[0].body.kind(),
        EventKind::AttachmentAdded
    );
    assert_eq!(
        item_attachment.events[0].surface,
        Some(board_core::Surface::Web)
    );
    match &item_attachment.events[0].body {
        EventBody::AttachmentAdded {
            item: card,
            attachment,
        } => {
            assert_eq!(card.id, item.id);
            assert_eq!(card.attachment_count, 1);
            assert_eq!(attachment, &item_attachment.value);
        }
        body => panic!("expected attachment_added, got {body:?}"),
    }

    let comment_attachment = store
        .add_attachment(
            &creator,
            attachment_input(
                item.id,
                Some(comment),
                "crud-comment-blob",
                "comment.bin",
                7,
                100,
                None,
            )?,
        )
        .await?;
    match &comment_attachment.events[0].body {
        EventBody::AttachmentAdded {
            item: card,
            attachment,
        } => {
            assert_eq!(card.attachment_count, 2);
            assert_eq!(attachment.comment_id, Some(comment));
        }
        body => panic!("expected attachment_added, got {body:?}"),
    }
    assert_eq!(
        store.get_item(item.id).await?.value.card.attachment_count,
        2
    );

    let comments = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(
        comments.items[0].attachments,
        vec![comment_attachment.value.clone()]
    );
    assert_eq!(
        store
            .list_attachments(item.id, Some(comment), PageRequest::first())
            .await?
            .items,
        vec![comment_attachment.value.clone()]
    );

    let first = store
        .list_attachments(
            item.id,
            None,
            PageRequest {
                limit: 1,
                after: None,
            },
        )
        .await?;
    assert_eq!(first.items.len(), 1);
    let second = store
        .list_attachments(
            item.id,
            None,
            PageRequest {
                limit: 1,
                after: first.next.clone(),
            },
        )
        .await?;
    assert_eq!(second.items.len(), 1);
    let mut paged = first.items;
    paged.extend(second.items);
    let mut sorted = paged.clone();
    sorted.sort_by_key(|attachment| attachment.id);
    assert_eq!(paged, sorted);

    let read = store.get_attachment(item_attachment.value.id).await?;
    assert_eq!(read.value, item_attachment.value);
    let blob = store.attachment_blob(item_attachment.value.id).await?;
    assert_eq!(blob.value.0, item_attachment.value);
    assert_eq!(blob.value.1, "crud-item-blob");

    let activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(item.id),
                kinds: vec![ActivityKind::Attachments],
                since: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(activity.items.len(), 2);
    assert!(activity.items.iter().all(|event| {
        matches!(
            event.body,
            EventBody::AttachmentAdded { .. } | EventBody::AttachmentRemoved { .. }
        )
    }));
    let comment_history = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items;
    let comment_event = comment_history.iter().find_map(|event| match &event.body {
        EventBody::CommentAdded { comment, .. } => Some(comment),
        _ => None,
    });
    assert_eq!(
        comment_event.map(|comment| comment.attachments.as_slice()),
        Some(std::slice::from_ref(&comment_attachment.value))
    );

    let wrong_comment = store
        .add_attachment(
            &creator,
            attachment_input(
                item.id,
                Some(other_comment),
                "wrong-comment-blob",
                "wrong.bin",
                1,
                100,
                None,
            )?,
        )
        .await;
    assert!(matches!(wrong_comment, Err(StoreError::Invalid(_))));
    Ok(())
}

/// Pins upload membership, owner guards, and uploader/owner delete permission.
#[doc(hidden)]
pub async fn attachment_permissions_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-permissions", 10).await?;
    let uploader = context(store.as_ref(), 11).await?;
    let owner = context_as(store.as_ref(), "attachment-owner", 12).await?;
    let member = context_as(store.as_ref(), "attachment-member", 13).await?;
    let outsider = context_as(store.as_ref(), "attachment-outsider", 14).await?;
    store.join_board(&owner, board.board.id).await?;
    store.join_board(&member, board.board.id).await?;
    let item = make_item(&store, board.board.id, None, "permission item", 15)
        .await?
        .item;
    let owner_id = agent_id(&owner)?;

    let rejected_add = store
        .add_attachment(
            &outsider,
            attachment_input(item.id, None, "outsider-blob", "outsider.bin", 1, 100, None)?,
        )
        .await;
    assert!(matches!(
        rejected_add,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(16),
        idempotency: None,
        surface: None,
    };
    assert!(matches!(
        store
            .add_attachment(
                &admin,
                attachment_input(item.id, None, "admin-blob", "admin.bin", 1, 100, None,)?,
            )
            .await,
        Err(StoreError::Unauthorized)
    ));

    let attachment = store
        .add_attachment(
            &uploader,
            attachment_input(
                item.id,
                None,
                "permission-blob",
                "permission.bin",
                3,
                100,
                Some(None),
            )?,
        )
        .await?
        .value;
    let wrong_owner_guard = store
        .add_attachment(
            &uploader,
            attachment_input(
                item.id,
                None,
                "owner-guard-blob",
                "guard.bin",
                1,
                100,
                Some(Some(owner_id)),
            )?,
        )
        .await;
    assert!(matches!(
        wrong_owner_guard,
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: None
        }))
    ));

    let not_uploader_or_owner = store
        .delete_attachment(&member, attachment.id, Some(Some(owner_id)))
        .await;
    assert!(matches!(
        not_uploader_or_owner,
        Err(StoreError::Forbidden(
            crate::ForbiddenReason::AttachmentRemoval { board }
        )) if board == item.board_id
    ));
    let wrong_delete_guard = store
        .delete_attachment(&uploader, attachment.id, Some(Some(owner_id)))
        .await;
    assert!(matches!(
        wrong_delete_guard,
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: None
        }))
    ));

    store
        .set_owner(
            &uploader,
            item.id,
            SetOwner {
                owner: Some(owner_id),
                steal: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    let deleted = store
        .delete_attachment(&owner, attachment.id, Some(Some(owner_id)))
        .await?;
    assert_eq!(deleted.value, attachment);
    // The owner's removal also refreshes its liveness (`owner_activity`).
    assert_eq!(deleted.events.len(), 2);
    assert!(matches!(
        deleted.events[1].body,
        EventBody::OwnerActivity { .. }
    ));
    match &deleted.events[0].body {
        EventBody::AttachmentRemoved {
            item: card,
            attachment: removed,
        } => {
            assert_eq!(card.attachment_count, 0);
            assert_eq!(removed, &attachment);
        }
        body => panic!("expected attachment_removed, got {body:?}"),
    }
    let removed_activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(item.id),
                kinds: vec![ActivityKind::Attachments],
                since: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        removed_activity
            .items
            .iter()
            .any(|event| { event.body.kind() == EventKind::AttachmentRemoved })
    );
    assert!(matches!(
        store.get_attachment(attachment.id).await,
        Err(StoreError::NotFound { .. })
    ));

    // A board admin (the creator, phase 10) who is neither the uploader nor
    // the item's owner may remove any attachment on the board.
    let by_member = store
        .add_attachment(
            &member,
            attachment_input(item.id, None, "member-blob", "member.bin", 1, 100, None)?,
        )
        .await?
        .value;
    let by_admin = store
        .delete_attachment(&uploader, by_member.id, None)
        .await?;
    assert_eq!(by_admin.value, by_member);
    assert!(matches!(
        store.get_attachment(by_member.id).await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

/// Pins the exact quota boundary and immediate reclamation through every delete path.
#[doc(hidden)]
pub async fn attachment_quota_contract(store: Arc<dyn Store>) -> CaseResult {
    let direct_board = make_board(&store, "attachments-quota-direct", 20).await?;
    let actor = context(store.as_ref(), 21).await?;
    let direct_item = make_item(&store, direct_board.board.id, None, "direct quota item", 22)
        .await?
        .item;
    let full = store
        .add_attachment(
            &actor,
            attachment_input(
                direct_item.id,
                None,
                "direct-full",
                "full.bin",
                10,
                10,
                None,
            )?,
        )
        .await?
        .value;
    assert!(matches!(
        store
            .add_attachment(
                &actor,
                attachment_input(direct_item.id, None, "direct-over", "over.bin", 1, 10, None,)?,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used: 10,
            limit: 10,
        }))
    ));
    store.delete_attachment(&actor, full.id, None).await?;
    assert!(
        store
            .add_attachment(
                &actor,
                attachment_input(
                    direct_item.id,
                    None,
                    "direct-reused",
                    "reused.bin",
                    10,
                    10,
                    None,
                )?,
            )
            .await
            .is_ok()
    );

    let tree_board = make_board(&store, "attachments-quota-tree", 30).await?;
    let tree_actor = context(store.as_ref(), 31).await?;
    let parent = make_item(&store, tree_board.board.id, None, "quota parent", 32)
        .await?
        .item;
    let parent_task = match parent.id {
        ItemId::Task(id) => id,
        ItemId::Project(_) => {
            return Err(StoreError::Internal("task fixture was a project".into()));
        }
    };
    let child = store
        .create_item(
            &tree_actor,
            item_input(
                tree_board.board.id,
                None,
                "quota child",
                Position::Bottom,
                Some(parent_task),
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let parent_comment = add_comment(store.as_ref(), &tree_actor, parent.id, 33).await?;
    let child_comment = add_comment(store.as_ref(), &tree_actor, child.id, 34).await?;
    for (item, comment, key, size) in [
        (parent.id, None, "tree-parent", 2),
        (parent.id, Some(parent_comment), "tree-parent-comment", 3),
        (child.id, None, "tree-child", 4),
        (child.id, Some(child_comment), "tree-child-comment", 1),
    ] {
        store
            .add_attachment(
                &tree_actor,
                attachment_input(item, comment, key, key, size, 10, None)?,
            )
            .await?;
    }
    assert!(matches!(
        store
            .add_attachment(
                &tree_actor,
                attachment_input(parent.id, None, "tree-over", "over.bin", 1, 10, None)?,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used: 10,
            limit: 10,
        }))
    ));
    assert_eq!(
        store
            .delete_item(&tree_actor, parent.id, true, false, Precondition::default(),)
            .await?
            .value,
        2
    );
    let replacement = make_item(&store, tree_board.board.id, None, "quota replacement", 35)
        .await?
        .item;
    store
        .add_attachment(
            &tree_actor,
            attachment_input(
                replacement.id,
                None,
                "tree-reclaimed",
                "reclaimed.bin",
                10,
                10,
                None,
            )?,
        )
        .await?;

    let board_delete = make_board(&store, "attachments-quota-board-delete", 40).await?;
    let delete_actor = context(store.as_ref(), 41).await?;
    let board_item = make_item(&store, board_delete.board.id, None, "board attachment", 42)
        .await?
        .item;
    store
        .add_attachment(
            &delete_actor,
            attachment_input(
                board_item.id,
                None,
                "board-delete-blob",
                "board.bin",
                1,
                10,
                None,
            )?,
        )
        .await?;
    store
        .delete_board(&delete_actor, board_delete.board.id)
        .await?;
    assert!(matches!(
        store.get_item(board_item.id).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(
        store
            .attachment_keys_referenced(&["board-delete-blob".to_owned()])
            .await?
            .is_empty()
    );
    Ok(())
}

/// Pins the per-comment attachment cap.
#[doc(hidden)]
pub async fn attachment_comment_limit_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-comment-limit", 50).await?;
    let actor = context(store.as_ref(), 51).await?;
    let item = make_item(&store, board.board.id, None, "comment limit item", 52)
        .await?
        .item;
    let comment = add_comment(store.as_ref(), &actor, item.id, 53).await?;
    let mut added = Vec::new();
    for index in 0..board_core::limits::ATTACHMENTS_PER_COMMENT {
        let key = format!("comment-limit-{index}");
        added.push(
            store
                .add_attachment(
                    &actor,
                    attachment_input(item.id, Some(comment), &key, &key, 1, 100, None)?,
                )
                .await?
                .value,
        );
    }
    let too_many = store
        .add_attachment(
            &actor,
            attachment_input(
                item.id,
                Some(comment),
                "comment-limit-extra",
                "extra",
                1,
                100,
                None,
            )?,
        )
        .await;
    assert!(matches!(
        too_many,
        Err(StoreError::Conflict(ConflictReason::TooManyAttachments {
            limit: 20
        }))
    ));
    assert_eq!(
        store
            .list_attachments(item.id, Some(comment), PageRequest::first())
            .await?
            .items
            .len(),
        20
    );
    store.delete_attachment(&actor, added[0].id, None).await?;
    store
        .add_attachment(
            &actor,
            attachment_input(
                item.id,
                Some(comment),
                "comment-limit-reuse",
                "reuse",
                1,
                100,
                None,
            )?,
        )
        .await?;
    Ok(())
}

/// Pins attachment idempotency before and after removal.
#[doc(hidden)]
pub async fn attachment_idempotency_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-idempotency", 60).await?;
    let mut actor = context(store.as_ref(), 61).await?;
    let item = make_item(&store, board.board.id, None, "idempotent attachment", 62)
        .await?
        .item;
    let name = AttachmentName::sanitize("retry.bin");
    let content_type = ContentType::parse("application/octet-stream")
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    let sha256 = Sha256Hex::parse(&"a".repeat(64))
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    let fingerprint =
        crate::attachment_add_fingerprint(item.id, None, &name, Some(&content_type), &sha256, 8);
    assert_ne!(
        fingerprint,
        crate::attachment_add_fingerprint(item.id, None, &name, None, &sha256, 8)
    );
    actor.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("attachment-retry")?,
        method: "attachment.add".to_owned(),
        fingerprint,
    });
    let new = NewAttachment {
        item: item.id,
        comment: None,
        blob: BlobDigest {
            key: "idempotent-blob".to_owned(),
            size: 8,
            sha256,
        },
        name,
        content_type,
        quota_bytes: 100,
        total_quota_bytes: 100,
        if_owner: None,
    };
    let first = store.add_attachment(&actor, new.clone()).await?;
    assert!(!first.replayed);
    assert_eq!(first.events.len(), 1);
    store
        .delete_attachment(&context(store.as_ref(), 63).await?, first.value.id, None)
        .await?;
    let before_retry = store.item_history(item.id, PageRequest::first()).await?;
    let replay = store.add_attachment(&actor, new.clone()).await?;
    assert!(replay.replayed);
    assert_eq!(replay.value, first.value);
    assert_eq!(replay.events, Vec::new());
    assert_eq!(replay.cursor, first.cursor);
    let after_retry = store.item_history(item.id, PageRequest::first()).await?;
    assert_eq!(after_retry.items.len(), before_retry.items.len());

    let changed_name = AttachmentName::sanitize("different.bin");
    let changed_fingerprint = crate::attachment_add_fingerprint(
        item.id,
        None,
        &changed_name,
        Some(&new.content_type),
        &new.blob.sha256,
        new.blob.size,
    );
    let mut changed_ctx = actor;
    if let Some(idempotency) = &mut changed_ctx.idempotency {
        idempotency.fingerprint = changed_fingerprint;
    }
    let different = NewAttachment {
        name: changed_name,
        ..new
    };
    assert!(matches!(
        store.add_attachment(&changed_ctx, different).await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    assert_eq!(
        store
            .item_history(item.id, PageRequest::first())
            .await?
            .items
            .len(),
        before_retry.items.len()
    );
    Ok(())
}

/// Pins quota races, referenced-key filtering, and snapshot-derived backup manifests.
#[doc(hidden)]
pub async fn attachment_quota_race_and_backup_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-quota-race", 70).await?;
    let actor = context(store.as_ref(), 71).await?;
    let item = make_item(&store, board.board.id, None, "quota race item", 72)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut jobs = tokio::task::JoinSet::new();
    for index in 0..16 {
        let store = Arc::clone(&store);
        let actor = actor.clone();
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            let key = format!("race-blob-{index}");
            store
                .add_attachment(
                    &actor,
                    attachment_input(item.id, None, &key, &key, 3, 30, None)?,
                )
                .await
        });
    }
    let mut successful_size = 0_u64;
    let mut successes = 0_u64;
    let mut quota_conflicts = 0_u64;
    while let Some(result) = jobs.join_next().await {
        match result.map_err(|error| StoreError::Internal(error.to_string()))? {
            Ok(written) => {
                successes += 1;
                successful_size += written.value.size;
            }
            Err(StoreError::Conflict(ConflictReason::QuotaExceeded { limit: 30, .. })) => {
                quota_conflicts += 1;
            }
            Err(error) => return Err(error),
        }
    }
    assert_eq!(successes + quota_conflicts, 16);

    let backup_path =
        std::env::temp_dir().join(format!("board-store-attachments-{}.db", board.board.id));
    let blobs = store.backup(&backup_path).await?;
    let used: u64 = blobs.iter().map(|blob| blob.size).sum();
    let listed = store
        .list_attachments(item.id, None, PageRequest::first())
        .await?;
    let listed_keys = listed
        .items
        .iter()
        .map(|attachment| store.attachment_blob(attachment.id))
        .collect::<Vec<_>>();
    let mut expected_keys = BTreeSet::new();
    for result in listed_keys {
        expected_keys.insert(result.await?.value.1);
    }
    let backup_keys = blobs
        .iter()
        .map(|blob| blob.key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(backup_keys, expected_keys);
    assert!(used <= 30);
    assert_eq!(successful_size, used);
    assert!(blobs.windows(2).all(|pair| pair[0].key < pair[1].key));
    let _ = std::fs::remove_file(&backup_path);

    assert!(matches!(
        store
            .add_attachment(
                &actor,
                attachment_input(item.id, None, "race-over", "over.bin", 1, 30, None)?,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used: 30,
            limit: 30,
        }))
    ));
    assert_eq!(used, 30);

    let mut keys = blobs
        .iter()
        .map(|blob| blob.key.clone())
        .collect::<Vec<_>>();
    keys.push("not-referenced".to_owned());
    let referenced = store.attachment_keys_referenced(&keys).await?;
    let expected = blobs
        .iter()
        .map(|blob| blob.key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(referenced, expected);
    Ok(())
}

/// Pins phase 06's liveness rule for attachments: an add or remove by the
/// item's owner refreshes `owner_active_at` and writes `owner_activity`;
/// another member's add does not, and a keyed replay refreshes nothing.
#[doc(hidden)]
pub async fn attachment_owner_activity_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "attachments-owner-activity", 80).await?;
    let owner = context(store.as_ref(), 81).await?;
    let member = context_as(store.as_ref(), "attachment-activity-member", 82).await?;
    store.join_board(&member, board.board.id).await?;
    let item = make_item(&store, board.board.id, None, "owner activity item", 83)
        .await?
        .item;
    let owner_id = agent_id(&owner)?;
    let at = |ctx: &WriteCtx, now: i64| WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    };
    store
        .set_owner(
            &at(&owner, 84),
            item.id,
            SetOwner {
                owner: Some(owner_id),
                steal: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    let active = |written: &crate::Written<board_core::Attachment>| {
        written
            .events
            .iter()
            .filter(|event| matches!(event.body, EventBody::OwnerActivity { .. }))
            .count()
    };

    let by_member = store
        .add_attachment(
            &at(&member, 90),
            attachment_input(item.id, None, "member-blob", "member.bin", 1, 100, None)?,
        )
        .await?;
    assert_eq!(active(&by_member), 0);
    assert_eq!(
        store.get_item(item.id).await?.value.card.owner_active_at,
        Some(Timestamp(84))
    );

    let mut keyed = at(&owner, 100);
    let new = attachment_input(item.id, None, "owner-blob", "owner.bin", 2, 100, None)?;
    keyed.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("owner-activity-add")?,
        method: "attachment.add".to_owned(),
        fingerprint: crate::attachment_add_fingerprint(
            item.id,
            None,
            &new.name,
            Some(&new.content_type),
            &new.blob.sha256,
            new.blob.size,
        ),
    });
    let by_owner = store.add_attachment(&keyed, new.clone()).await?;
    assert_eq!(active(&by_owner), 1);
    let card = store.get_item(item.id).await?.value.card;
    assert_eq!(card.owner_active_at, Some(Timestamp(100)));
    assert!(by_owner.events.iter().any(|event| matches!(
        &event.body,
        EventBody::AttachmentAdded { item, .. } if item.owner_active_at == Some(Timestamp(100))
    )));

    keyed.now = Timestamp(110);
    let replay = store.add_attachment(&keyed, new).await?;
    assert!(replay.replayed);
    assert_eq!(replay.events, Vec::new());
    assert_eq!(
        store.get_item(item.id).await?.value.card.owner_active_at,
        Some(Timestamp(100))
    );

    let removed = store
        .delete_attachment(&at(&owner, 120), by_member.value.id, None)
        .await?;
    assert_eq!(active(&removed), 1);
    assert_eq!(
        store.get_item(item.id).await?.value.card.owner_active_at,
        Some(Timestamp(120))
    );
    Ok(())
}
