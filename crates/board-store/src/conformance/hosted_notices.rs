//! Hosted notice cases: a queued delivery, a duplicate notice and a
//! duplicate rewrite read only the boards that the recipient or the caller
//! holds a grant on when the store reads them.
use super::{CaseResult, board_input, context_as, item_input};
use crate::{
    InboxFilter, MarkDuplicate, SendMessage, Store, StoreError, WriteCtx,
    write_scope::{Target, run},
};
use board_core::{
    ActorRef, AgentId, AgentLookup, AgentPatch, BoardId, DeliveryChannelRegistration, ItemId,
    ItemRef, MessageBody, MessageRef, PageRequest, Position, Precondition, Timestamp, Topic,
};
use std::sync::Arc;

fn admin() -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
    }
}

fn id_of(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

async fn board(store: &dyn Store, owner: &WriteCtx, slug: &str) -> CaseResult<BoardId> {
    let new = board_input(slug, None)?;
    Ok(store.create_board(owner, new).await?.value.board.id)
}

async fn grant(store: &dyn Store, board: BoardId, agent: AgentId) -> CaseResult {
    store
        .add_member(&admin(), board, AgentLookup::Id(agent), None)
        .await
        .map(|_| ())
}

async fn task(
    store: &dyn Store,
    owner: &WriteCtx,
    board: BoardId,
    title: &str,
    subscribers: Vec<AgentId>,
) -> CaseResult<ItemId> {
    let mut new = item_input(board, None, title, Position::default(), None, None)?;
    new.subscribers = subscribers;
    Ok(store.create_item(owner, new, None).await?.value.item.id)
}

fn mark() -> MarkDuplicate {
    MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: Precondition::default(),
    }
}

/// A queued delivery names an item only while its recipient holds a grant
/// on the item's current board; a duplicate notice names the other task
/// only to a recipient with a grant on its board; a hosted duplicate mark
/// that rewrites a child on an ungranted board fails and changes nothing.
#[doc(hidden)]
pub async fn hosted_notice_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "notice-owner", 1).await?;
    let reader = context_as(s, "notice-reader", 1).await?;
    let solo = id_of(&context_as(s, "notice-solo", 1).await?)?;
    let both = id_of(&context_as(s, "notice-both", 1).await?)?;
    let marker = context_as(s, "notice-marker", 1).await?;
    let (reader_id, marker_id) = (id_of(&reader)?, id_of(&marker)?);
    let mut boards = Vec::new();
    for slug in [
        "hn-revoked",
        "hn-kept",
        "hn-away",
        "hn-src",
        "hn-dst",
        "hn-third",
    ] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [revoked, kept, away, src, dst, third] = boards[..] else {
        return Err(StoreError::Internal("six boards expected".into()));
    };
    for (board, agent) in [
        (revoked, reader_id),
        (kept, reader_id),
        (src, solo),
        (src, both),
        (dst, both),
        (src, marker_id),
        (dst, marker_id),
    ] {
        grant(s, board, agent).await?;
    }

    let channel = DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content: board_core::DeliveryContent::Notice,
        escalate_to: None,
    };
    let patch = AgentPatch {
        delivery_channels: Some(vec![channel]),
        ..AgentPatch::default()
    };
    s.update_agent(&admin(), reader_id, patch).await?;
    let mut queued = Vec::new();
    for (board, title) in [
        (revoked, "Revoked title"),
        (kept, "Moved title"),
        (kept, "Kept title"),
    ] {
        let item = task(s, &owner, board, title, vec![]).await?;
        let message = SendMessage {
            recipients: vec![reader_id],
            subject: None,
            body: MessageBody::parse("queued notice")?,
            reference: Some(MessageRef {
                board: Some(board),
                item: Some(item),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(&reader, message).await?;
        queued.push(item);
    }

    let source = task(s, &owner, src, "Source task", vec![solo, both]).await?;
    let canonical = task(s, &owner, dst, "Canonical task", vec![]).await?;
    let parent = task(s, &owner, src, "Parent task", vec![]).await?;
    let other = task(s, &owner, dst, "Other task", vec![]).await?;
    let child = task(s, &owner, third, "Third-board child", vec![]).await?;
    s.mark_duplicate(&owner, child, parent, mark()).await?;

    store.set_admin_grants_only(true);
    s.remove_member(&admin(), revoked, AgentLookup::Id(reader_id), false)
        .await?;
    s.move_item_board(
        &admin(),
        queued[1],
        away,
        None,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    let batch = s
        .claim_delivery(Timestamp(10), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| StoreError::Internal("no queued batch".into()))?;
    let shown = queued
        .iter()
        .map(|item| {
            let message = batch
                .payload
                .messages
                .iter()
                .find(|message| message.reference.as_ref().and_then(|r| r.item) == Some(*item));
            message.map(|message| (message.item_ref.clone(), message.item_title.clone()))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shown,
        vec![
            Some((None, None)),
            Some((None, None)),
            Some((Some("hn-kept#2".into()), Some("Kept title".into()))),
        ]
    );

    let target = Target::Relation(ItemRef::Id(source), ItemRef::Id(canonical));
    let write = s.mark_duplicate(&owner, source, canonical, mark());
    run(id_of(&owner)?, "mark_duplicate", target, write).await?;
    for (agent, counterpart) in [(solo, false), (both, true)] {
        let filter = InboxFilter {
            topic: Some(Topic::Duplicate),
            ..InboxFilter::default()
        };
        let notices = s.list_inbox(agent, filter, PageRequest::first()).await?;
        assert_eq!(notices.items.len(), 1);
        let notice = &notices.items[0];
        let subject = notice.subject.as_ref().map_or("", |text| text.as_str());
        let text = format!("{subject}\n{}", notice.body.as_str());
        assert!(text.contains("hn-src#1 Source task"), "{text}");
        for hidden in ["hn-dst", "Canonical task", "#1 Canonical"] {
            assert_eq!(text.contains(hidden), counterpart, "{text}");
        }
    }

    let target = || Target::Relation(ItemRef::Id(parent), ItemRef::Id(other));
    let write = s.mark_duplicate(&marker, parent, other, mark());
    let refused = run(marker_id, "mark_duplicate", target(), write).await;
    assert!(
        matches!(refused, Err(StoreError::NotFound { .. })),
        "{refused:?}"
    );
    let duplicate_of = |item| async move {
        let card = s.get_item(item).await?.value.card;
        CaseResult::Ok(card.duplicate_of.map(|related| related.id))
    };
    assert_eq!(duplicate_of(child).await?, Some(parent));
    assert_eq!(duplicate_of(parent).await?, None);
    grant(s, third, marker_id).await?;
    let write = s.mark_duplicate(&marker, parent, other, mark());
    run(marker_id, "mark_duplicate", target(), write).await?;
    assert_eq!(duplicate_of(child).await?, Some(other));
    Ok(())
}
