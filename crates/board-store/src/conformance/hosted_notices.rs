//! Hosted notice cases: a queued delivery, a duplicate notice and a
//! duplicate rewrite read only the boards that the recipient or the caller
//! holds a grant on when the store reads them.
use super::{CaseResult, board_input, context_as, item_input};
use crate::{
    ChannelExclusion, DeliveryBatch, DeliveryOutcome, InboxFilter,
    ItemVisibility::{AllItemMoves, Items, PeerLeftSharedBoard},
    MarkDuplicate, MoveTo, SendMessage, Store, StoreError, VisibilityScope, WriteCtx,
    write_scope::{Target, run},
};
use board_core::{
    ActorRef, AgentId, AgentLookup, AgentName, AgentPatch, AttachmentId, BoardId, BoardPatch,
    BoardRef, BoardRole, BoardSlug, CommentBody, CommentKind, DeliveryChannelRegistration,
    DeliveryContent, EventBody, InboxEventBody, Instructions, ItemId, ItemKind, ItemRef,
    MessageBody, MessageRef, MessageSubject, MessageSummary, PageRequest, Position, Precondition,
    Seq, SetWaiting, StatusCategory, SubscriptionLevel, TaskId, Timestamp, Topic, WaitingQuestion,
};
use std::sync::Arc;

fn admin() -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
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

/// Sets an exec channel with `content` on `reader` and queues one message
/// to it for each new task of `titles`; the message's subject and body name
/// the task's title. Returns the tasks in order.
async fn queue_notices(
    s: &dyn Store,
    owner: &WriteCtx,
    reader: &WriteCtx,
    titles: &[(BoardId, &str)],
    content: DeliveryContent,
) -> CaseResult<Vec<ItemId>> {
    let reader_id = id_of(reader)?;
    set_channel(s, reader_id, content).await?;
    let mut queued = Vec::new();
    for &(board, title) in titles {
        let item = task(s, owner, board, title, vec![]).await?;
        let message = SendMessage {
            recipients: vec![reader_id],
            subject: Some(MessageSubject::parse(&format!("Subject of {title}"))?),
            body: MessageBody::parse(&format!("Excerpt of {title}"))?,
            reference: Some(MessageRef {
                board: Some(board),
                item: Some(item),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(reader, message).await?;
        queued.push(item);
    }
    Ok(queued)
}

/// Sets one exec channel with `content` on `agent`.
async fn set_channel(s: &dyn Store, agent: AgentId, content: DeliveryContent) -> CaseResult {
    let channel = DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content,
        escalate_to: None,
    };
    let patch = AgentPatch {
        delivery_channels: Some(vec![channel]),
        ..AgentPatch::default()
    };
    s.update_agent(&admin(), agent, patch).await.map(|_| ())
}

async fn move_to(s: &dyn Store, item: ItemId, board: BoardId) -> CaseResult {
    let precondition = Precondition::default();
    s.move_item_board(
        &admin(),
        item,
        board,
        None,
        None,
        None,
        precondition,
        u64::MAX,
    )
    .await
    .map(|_| ())
}

async fn claim(s: &dyn Store, now: i64) -> CaseResult<crate::DeliveryBatch> {
    s.claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| StoreError::Internal("no queued batch".into()))
}

/// A claim skips the channel with the unreadable event and keeps its notice pending.
pub async fn status_delivery_skips_unreadable_source(
    s: &dyn Store,
    damage: impl FnOnce(Seq) -> CaseResult,
) -> CaseResult {
    let owner = context_as(s, "status-owner", 2).await?;
    let recipient = id_of(&context_as(s, "status-recipient", 2).await?)?;
    let healthy = id_of(&context_as(s, "status-healthy", 2).await?)?;
    let board = board(s, &owner, "status-delivery").await?;
    grant(s, board, recipient).await?;
    let item = task(s, &owner, board, "Review the plan", vec![recipient]).await?;
    set_channel(s, recipient, DeliveryContent::Notice).await?;
    set_channel(s, healthy, DeliveryContent::Notice).await?;
    let status = s
        .list_statuses(board, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("destination status missing".into()))?;
    let to = MoveTo {
        status: status.id,
        position: Position::Bottom,
    };
    let moved = s
        .move_item(&owner, item, to, None, Precondition::default())
        .await?;
    let source = moved
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemMoved { .. }))
        .ok_or_else(|| StoreError::Internal("status event missing".into()))?;
    s.send_message(
        &owner,
        SendMessage {
            recipients: vec![healthy],
            subject: None,
            body: MessageBody::parse("Ready for review")?,
            reference: None,
            urgent: false,
        },
    )
    .await?;
    assert_eq!(s.delivery_counts().await?.get("pending"), Some(&2));
    damage(source.seq)?;

    let batch = claim(s, 10).await?;
    assert_eq!(batch.agent.id, healthy);
    assert_eq!(batch.attempt, 1);
    assert!(
        s.claim_delivery(Timestamp(10), &ChannelExclusion::new())
            .await?
            .is_none()
    );
    assert_eq!(s.delivery_counts().await?.get("pending"), Some(&1));
    Ok(())
}

async fn queue_wait(
    store: &dyn Store,
    owner: &WriteCtx,
    board: BoardId,
    answerer: AgentId,
    observer: AgentId,
) -> CaseResult<ItemId> {
    let item = task(store, owner, board, "Confirm the plan", vec![observer]).await?;
    store
        .set_waiting(
            owner,
            item,
            SetWaiting {
                agent: answerer,
                question: WaitingQuestion::parse("Can we ship?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    Ok(item)
}

fn wait_notice(batch: &DeliveryBatch, item: ItemId) -> CaseResult<&board_core::DeliveryMessage> {
    batch
        .payload
        .messages
        .iter()
        .find(|message| {
            message.topic == Some(Topic::WaitingOn)
                && message.reference.as_ref().and_then(|r| r.item) == Some(item)
        })
        .ok_or_else(|| StoreError::Internal("wait notice missing from delivery batch".into()))
}

/// Deleting a wait's source board removes the answerer from both pending
/// and frozen deliveries for tasks that moved to another board.
pub async fn wait_delivery_source_deletion_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "wait-owner", 1).await?;
    let answerer = id_of(&context_as(s, "wait-answerer", 1).await?)?;
    let observer = context_as(s, "wait-observer", 1).await?;
    let observer_id = id_of(&observer)?;
    set_channel(s, observer_id, DeliveryContent::Notice).await?;
    for (hosted, source_slug, destination_slug, now) in [
        (false, "wait-local-source", "wait-local-destination", 10),
        (true, "wait-hosted-source", "wait-hosted-destination", 40),
    ] {
        let source = board(s, &owner, source_slug).await?;
        let destination = board(s, &owner, destination_slug).await?;
        for (board, agent) in [
            (source, answerer),
            (source, observer_id),
            (destination, answerer),
            (destination, observer_id),
        ] {
            grant(s, board, agent).await?;
        }
        s.mark_read(&observer, None).await?;
        let frozen = queue_wait(s, &owner, source, answerer, observer_id).await?;
        let first = claim(s, now).await?;
        assert_eq!(
            wait_notice(&first, frozen)?
                .wait_target
                .as_ref()
                .map(AgentName::as_str),
            Some("wait-answerer")
        );
        s.finish_delivery(
            &first,
            DeliveryOutcome::Retry {
                next_at: Timestamp(now + 10),
            },
            Timestamp(now + 1),
        )
        .await?;
        let pending = queue_wait(s, &owner, source, answerer, observer_id).await?;
        s.set_admin_grants_only(hosted);
        move_to(s, frozen, destination).await?;
        move_to(s, pending, destination).await?;
        assert_eq!(s.delete_board(&admin(), source).await?.value, 0);

        let retry = claim(s, now + 10).await?;
        assert_eq!(retry.key, first.key);
        assert_eq!(wait_notice(&retry, frozen)?.wait_target, None);
        s.finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(now + 10))
            .await?;

        let next = claim(s, now + 11).await?;
        let notice = wait_notice(&next, pending)?;
        assert_eq!(
            notice.reference.as_ref().and_then(|r| r.board),
            Some(source)
        );
        assert_eq!(
            notice.wait_target, None,
            "pending wait names a deleted source"
        );
        s.finish_delivery(&next, DeliveryOutcome::Delivered, Timestamp(now + 11))
            .await?;
    }
    Ok(())
}

/// Both recipients get the answerer's name. A hosted retry shows it again
/// after the observer regains access to the source board.
pub async fn hosted_wait_delivery_retry_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "wait-owner", 1).await?;
    let answerer = context_as(s, "wait-answerer", 1).await?;
    let answerer_id = id_of(&answerer)?;
    let observer = context_as(s, "wait-observer", 1).await?;
    let observer_id = id_of(&observer)?;
    let source = board(s, &owner, "wait-source").await?;
    let destination = board(s, &owner, "wait-destination").await?;
    for (board, agent) in [
        (source, answerer_id),
        (source, observer_id),
        (destination, answerer_id),
        (destination, observer_id),
    ] {
        grant(s, board, agent).await?;
    }
    for (ctx, id) in [(&answerer, answerer_id), (&observer, observer_id)] {
        set_channel(s, id, DeliveryContent::Notice).await?;
        s.mark_read(ctx, None).await?;
    }
    let item = queue_wait(s, &owner, source, answerer_id, observer_id).await?;
    s.set_admin_grants_only(true);

    let first = claim(s, 10).await?;
    let excluded = ChannelExclusion::from([first.channel.id.clone()]);
    let second = s
        .claim_delivery(Timestamp(10), &excluded)
        .await?
        .ok_or_else(|| StoreError::Internal("second wait delivery batch missing".into()))?;
    let (answerer_batch, observer_batch) = if first.agent.id == answerer_id {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(answerer_batch.agent.id, answerer_id);
    assert_eq!(observer_batch.agent.id, observer_id);
    for batch in [&answerer_batch, &observer_batch] {
        let notice = wait_notice(batch, item)?;
        assert_eq!(
            notice.wait_target.as_ref().map(AgentName::as_str),
            Some("wait-answerer")
        );
    }
    s.finish_delivery(&answerer_batch, DeliveryOutcome::Delivered, Timestamp(11))
        .await?;
    s.finish_delivery(
        &observer_batch,
        DeliveryOutcome::Retry {
            next_at: Timestamp(20),
        },
        Timestamp(11),
    )
    .await?;
    move_to(s, item, destination).await?;
    let mark_read = s.mark_read(&answerer, None);
    run(answerer_id, "mark_read", Target::Global, mark_read).await?;
    s.remove_member(&admin(), source, AgentLookup::Id(observer_id), false)
        .await?;

    let hidden = claim(s, 20).await?;
    assert_eq!(hidden.key, observer_batch.key);
    let notice = wait_notice(&hidden, item)?;
    assert_eq!(notice.item_title.as_deref(), Some("Confirm the plan"));
    assert_eq!(notice.wait_target, None);
    s.finish_delivery(
        &hidden,
        DeliveryOutcome::Retry {
            next_at: Timestamp(30),
        },
        Timestamp(21),
    )
    .await?;
    grant(s, source, observer_id).await?;
    let restored = claim(s, 30).await?;
    assert_eq!(restored.key, observer_batch.key);
    assert_eq!(
        wait_notice(&restored, item)?
            .wait_target
            .as_ref()
            .map(AgentName::as_str),
        Some("wait-answerer"),
        "retry omits the answerer after the source grant returns"
    );
    Ok(())
}

type Named = Option<(Option<String>, Option<String>)>;

fn named(item_ref: &str, title: &str) -> (Option<String>, Option<String>) {
    (Some(item_ref.to_owned()), Some(title.to_owned()))
}

/// The item reference and title that `payload` gives each task of
/// `queued`; `None` for a task whose names the payload leaves out.
fn names(payload: &board_core::DeliveryPayload, queued: &[ItemId]) -> Vec<Named> {
    let messages = &payload.messages;
    let names = |item: &ItemId| {
        let message = messages
            .iter()
            .find(|message| message.reference.as_ref().and_then(|r| r.item) == Some(*item))?;
        match (&message.item_ref, &message.item_title) {
            (None, None) => None,
            (item_ref, title) => Some((item_ref.clone(), title.clone())),
        }
    };
    queued.iter().map(names).collect()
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

    let titles = [
        (revoked, "Revoked title"),
        (kept, "Moved title"),
        (kept, "Kept title"),
    ];
    let queued = queue_notices(s, &owner, &reader, &titles, DeliveryContent::Notice).await?;

    let source = task(s, &owner, src, "Source task", vec![solo, both]).await?;
    let canonical = task(s, &owner, dst, "Canonical task", vec![]).await?;
    let parent = task(s, &owner, src, "Parent task", vec![]).await?;
    let other = task(s, &owner, dst, "Other task", vec![]).await?;
    let child = task(s, &owner, third, "Third-board child", vec![]).await?;
    s.mark_duplicate(&owner, child, parent, mark()).await?;

    store.set_admin_grants_only(true);
    s.remove_member(&admin(), revoked, AgentLookup::Id(reader_id), false)
        .await?;
    move_to(s, queued[1], away).await?;
    let batch = claim(s, 10).await?;
    let kept_name = Some(named("hn-kept#2", "Kept title"));
    assert_eq!(names(&batch.payload, &queued), [None, None, kept_name]);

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

    // `solo` cannot read the canonical task's board: the notice keeps its own
    // task and loses its text.
    let filter = InboxFilter {
        topic: Some(Topic::Duplicate),
        ..InboxFilter::default()
    };
    let page = s.list_inbox(solo, filter, PageRequest::first()).await?;
    let stored: Vec<_> = page
        .items
        .iter()
        .map(board_core::MessageSummary::from)
        .collect();
    let scoped = s.scope_inbox_items(solo, stored).await?;
    let reference = scoped[0].reference.as_ref();
    assert_eq!(reference.and_then(|r| r.item), Some(source), "{scoped:?}");
    assert_eq!(reference.and_then(|r| r.board), Some(src), "{scoped:?}");
    assert!(scoped[0].subject.is_none(), "{scoped:?}");
    assert!(scoped[0].text_hidden, "{scoped:?}");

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

/// A retried or reclaimed delivery batch names each item from its current
/// board and title while its recipient holds a grant on that board at the
/// claim, and leaves the names out otherwise; the batch keeps its key.
#[doc(hidden)]
pub async fn hosted_delivery_retry_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "retry-owner", 1).await?;
    let reader = context_as(s, "retry-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let mut boards = Vec::new();
    for slug in ["hr-revoked", "hr-kept", "hr-away", "hr-source"] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [revoked, kept, away, source] = boards[..] else {
        return Err(StoreError::Internal("four boards expected".into()));
    };
    for board in [revoked, kept, source] {
        grant(s, board, reader_id).await?;
    }
    let titles = [
        (revoked, "Revoked title"),
        (kept, "Moved title"),
        (kept, "Kept title"),
        (source, "Source title"),
    ];
    let queued = queue_notices(s, &owner, &reader, &titles, DeliveryContent::Notice).await?;
    store.set_admin_grants_only(true);
    let first = claim(s, 10).await?;
    let moved_name = Some(named("hr-kept#1", "Moved title"));
    let kept_name = Some(named("hr-kept#2", "Kept title"));
    let arrived_name = Some(named("hr-kept#3", "Source title"));
    let all = [
        Some(named("hr-revoked#1", "Revoked title")),
        moved_name.clone(),
        kept_name.clone(),
        Some(named("hr-source#1", "Source title")),
    ];
    assert_eq!(names(&first.payload, &queued), all);

    move_to(s, queued[3], kept).await?;
    for board in [revoked, source] {
        s.remove_member(&admin(), board, AgentLookup::Id(reader_id), false)
            .await?;
    }
    s.maintain_deliveries(Timestamp(90_100)).await?;
    let reclaimed = claim(s, 90_100).await?;
    assert_eq!(reclaimed.key, first.key);
    let expected = [None, moved_name, kept_name.clone(), arrived_name.clone()];
    assert_eq!(names(&reclaimed.payload, &queued), expected);
    let text = serde_json::to_string(&reclaimed.payload)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(!text.contains("hr-source"), "{text}");

    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(90_120),
    };
    s.finish_delivery(&reclaimed, due, Timestamp(90_110))
        .await?;
    move_to(s, queued[1], away).await?;
    let retried = claim(s, 90_120).await?;
    assert_eq!(retried.key, first.key);
    let expected = [None, None, kept_name.clone(), arrived_name.clone()];
    assert_eq!(names(&retried.payload, &queued), expected);

    // A grant on the item's board that returns gives the names back.
    grant(s, away, reader_id).await?;
    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(90_140),
    };
    s.finish_delivery(&retried, due, Timestamp(90_130)).await?;
    let returned = claim(s, 90_140).await?;
    assert_eq!(returned.key, first.key);
    let moved_back = Some(named("hr-away#1", "Moved title"));
    let expected = [None, moved_back, kept_name, arrived_name];
    assert_eq!(names(&returned.payload, &queued), expected);
    Ok(())
}

/// The Fleet text and the JSON form of `payload`.
fn rendered(payload: &board_core::DeliveryPayload) -> CaseResult<String> {
    let json =
        serde_json::to_string(payload).map_err(|error| StoreError::Internal(error.to_string()))?;
    Ok(format!(
        "{}\n{json}",
        payload.fleet_prompt(DeliveryContent::Summary)
    ))
}

/// `scope_delivery_items` sets the names and the summary of a payload from
/// the current state on each call: names from the item's current board for
/// a granted board, none for an ungranted board or a deleted item, names
/// and summary again after a grant returns, and no summary for a message
/// whose board has no grant. The Fleet text and the JSON form name no
/// ungranted board, task or text.
#[doc(hidden)]
pub async fn hosted_delivery_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "scope-owner", 1).await?;
    let reader = context_as(s, "scope-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let mut boards = Vec::new();
    for slug in ["hs-first", "hs-second", "hs-closed"] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [first, second, closed] = boards[..] else {
        return Err(StoreError::Internal("three boards expected".into()));
    };
    for board in [first, second] {
        grant(s, board, reader_id).await?;
    }
    let titles = [(first, "Older scoped task"), (first, "Newest scoped task")];
    let summary = DeliveryContent::Summary;
    let queued = queue_notices(s, &owner, &reader, &titles, summary).await?;
    let payload = claim(s, 10).await?.payload;
    let scope = || s.scope_delivery_items(reader_id, payload.clone(), summary);
    let older = Some(named("hs-first#1", "Older scoped task"));
    let newest = Some(named("hs-first#2", "Newest scoped task"));
    let scoped = scope().await?;
    assert_eq!(names(&scoped, &queued), [older.clone(), newest.clone()]);
    let subject = scoped
        .summary
        .as_ref()
        .and_then(|summary| summary.subject.clone());
    assert_eq!(subject.as_deref(), Some("Subject of Newest scoped task"));

    s.remove_member(&admin(), first, AgentLookup::Id(reader_id), false)
        .await?;
    let hidden = scope().await?;
    assert_eq!(names(&hidden, &queued), [None, None]);
    assert!(hidden.summary.is_none());
    let text = rendered(&hidden)?;
    for name in ["hs-first", "scoped task", "Subject of", "Excerpt of"] {
        assert!(!text.contains(name), "{name}: {text}");
    }

    grant(s, first, reader_id).await?;
    let returned = scope().await?;
    assert_eq!(names(&returned, &queued), [older, newest]);
    assert_eq!(returned.summary, scoped.summary);

    move_to(s, queued[1], closed).await?;
    let moved_away = scope().await?;
    assert_eq!(names(&moved_away, &queued)[1], None);
    assert!(moved_away.summary.is_none());
    assert!(!rendered(&moved_away)?.contains("Newest scoped task"));

    move_to(s, queued[0], second).await?;
    s.remove_member(&admin(), first, AgentLookup::Id(reader_id), false)
        .await?;
    let moved = scope().await?;
    let arrived = Some(named("hs-second#1", "Older scoped task"));
    assert_eq!(names(&moved, &queued), [arrived, None]);
    let text = rendered(&moved)?;
    assert!(text.contains("hs-second#1"), "{text}");
    assert!(!text.contains("hs-first"), "{text}");

    let precondition = Precondition::default();
    s.delete_item(&owner, queued[0], false, false, precondition)
        .await?;
    let deleted = scope().await?;
    assert_eq!(names(&deleted, &queued), [None, None]);
    Ok(())
}

/// A delivery gives the status names of a status notice and the author's name
/// of a comment or mention notice only while the recipient holds a grant on
/// the item's current board and on the board that the notice stored. This
/// holds for a new batch, a retried batch and `scope_delivery_items`.
#[doc(hidden)]
pub async fn hosted_delivery_notice_text_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "text-owner", 1).await?;
    let reader_ctx = context_as(s, "text-reader", 1).await?;
    let reader = id_of(&reader_ctx)?;
    let stored = board(s, &owner, "ht-stored").await?;
    let current = board(s, &owner, "ht-current").await?;
    for board in [stored, current] {
        grant(s, board, reader).await?;
    }
    let content = DeliveryContent::Summary;
    set_channel(s, reader, content).await?;
    let item = task(s, &owner, stored, "Followed task", vec![reader]).await?;
    let statuses = s.list_statuses(stored, ItemKind::Task).await?.value;
    let to = MoveTo {
        status: statuses
            .iter()
            .find(|status| status.category == StatusCategory::Done)
            .map(|status| status.id)
            .ok_or_else(|| StoreError::Internal("done status expected".into()))?,
        position: Position::default(),
    };
    let precondition = Precondition::default;
    s.move_item(&owner, item, to, None, precondition()).await?;
    // Comment notices go to subscribers at level `all`.
    let level = SubscriptionLevel::All;
    s.set_subscription_level(&reader_ctx, item, reader, level, precondition())
        .await?;
    let mut comments = Vec::new();
    for body in ["Plain note", "A note for @text-reader"] {
        let body = CommentBody::parse(body)?;
        let kind = CommentKind::Comment;
        let added = s
            .add_comment(&owner, item, body, kind, None, precondition())
            .await?;
        comments.push(added.value.comment.id);
    }
    let ctx = admin();
    let end = |board| s.remove_member(&ctx, board, AgentLookup::Id(reader), false);
    let again = |next_at| DeliveryOutcome::Retry {
        next_at: Timestamp(next_at),
    };

    s.set_admin_grants_only(true);
    end(stored).await?;
    let queued = claim(s, 10).await?;
    let ids = &queued.payload.message_ids;
    let mut failures = Vec::new();
    let mut check = |payload: &board_core::DeliveryPayload, both_grants, surface| {
        assert!(payload.message_ids == *ids, "same batch notice IDs");
        let rows = payload.messages.iter().map(|row| row.id);
        assert!(rows.eq(ids.iter().copied()), "same notice IDs");
        for topic in [Topic::Status, Topic::Comment, Topic::Mentioned] {
            let mut notices = payload.messages.iter().filter(|row| {
                row.topic == Some(topic)
                    && row.reference.as_ref().and_then(|r| r.item) == Some(item)
            });
            let Some(row) = notices.next() else {
                panic!("{surface}: {topic:?} notice");
            };
            assert!(notices.next().is_none(), "{surface}: one {topic:?} notice");
            let status = both_grants && topic == Topic::Status;
            let author = match (both_grants, topic) {
                (true, Topic::Comment | Topic::Mentioned) => "@text-owner",
                _ => "fleet-board",
            };
            if row.sender_name.as_deref() != Some(author) {
                failures.push((surface, topic, "sender name"));
            }
            if [row.status_from.is_some(), row.status_to.is_some()] != [status; 2] {
                failures.push((surface, topic, "status names"));
            }
        }
    };
    check(&queued.payload, false, "new batch");

    grant(s, stored, reader).await?;
    s.finish_delivery(&queued, again(20), Timestamp(11)).await?;
    let granted = claim(s, 20).await?;
    assert_eq!(granted.key, queued.key);
    check(&granted.payload, true, "retry with grants");

    end(stored).await?;
    s.finish_delivery(&granted, again(30), Timestamp(21))
        .await?;
    let retried = claim(s, 30).await?;
    assert_eq!(retried.key, queued.key);
    let scoped = s
        .scope_delivery_items(reader, granted.payload.clone(), content)
        .await?;
    check(&retried.payload, false, "retried batch");
    check(&scoped, false, "delivery scope");

    // The item is readable on its new board; the stored board is not.
    move_to(s, item, current).await?;
    let moved = s
        .scope_delivery_items(reader, granted.payload.clone(), content)
        .await?;
    check(&moved, false, "stored board grant");
    assert!(names(&moved, &[item])[0].is_some(), "current item names");

    grant(s, stored, reader).await?;
    let restored = s
        .scope_delivery_items(reader, retried.payload, content)
        .await?;
    check(&restored, true, "delivery scope with grants");

    // The stored board alone is not enough: the grant on the current board ends.
    end(current).await?;
    let left = s.scope_delivery_items(reader, restored, content).await?;
    check(&left, false, "current board grant");

    grant(s, current, reader).await?;
    let [purged, deleted] = comments[..] else {
        panic!("two comments");
    };
    let author = id_of(&owner)?;
    let target = |id| Target::Comment(id, None);
    let delete = s.delete_comment(&owner, deleted);
    run(author, "delete_comment", target(deleted), delete).await?;
    let edit = s.edit_comment(&owner, purged, CommentBody::parse("Edited note")?, None);
    run(author, "edit_comment", target(purged), edit).await?;
    let purge = s.purge_comment_revisions(&owner, purged);
    let purged_count = run(author, "purge_comment_revisions", target(purged), purge).await?;
    assert_eq!(purged_count.value, 1);
    for (missing, label) in [(current, "current board"), (stored, "stored board")] {
        end(missing).await?;
        for (comment, topic) in [(deleted, Topic::Mentioned), (purged, Topic::Comment)] {
            let mut payload = granted.payload.clone();
            payload
                .messages
                .retain(|row| row.reference.as_ref().and_then(|r| r.comment) == Some(comment));
            assert_eq!(payload.messages.len(), 1, "{topic:?} notice count");
            let id = payload.messages[0].id;
            payload.message_ids = vec![id];
            let scoped = s.scope_delivery_items(reader, payload, content).await?;
            let [row] = scoped.messages.as_slice() else {
                panic!("one {topic:?} notice");
            };
            let same_ids = scoped.message_ids == [id] && row.id == id;
            assert!(same_ids, "{topic:?} notice ID");
            let key = (missing == stored).then_some("ht-current#1");
            let title = (missing == stored).then_some("Followed task");
            let generic_sender = row.sender_name.as_deref() == Some("fleet-board");
            for (ok, field) in [
                (generic_sender, "sender name"),
                (scoped.summary.is_none(), "summary"),
                (row.item_ref.as_deref() == key, "key"),
                (row.item_title.as_deref() == title, "title"),
            ] {
                if !ok {
                    failures.push((label, topic, field));
                }
            }
        }
        grant(s, missing, reader).await?;
    }
    assert!(failures.is_empty(), "notice fields: {failures:?}");
    assert!(names(&left, &[item])[0].is_none(), "current item names");
    Ok(())
}

/// A subscriber needs a board grant to receive a new comment notice.
pub async fn hosted_new_comment_notice_grant_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let mut owner = context_as(s, "comment-author", 1).await?;
    let author = id_of(&owner)?;
    let mut reader_ctx = context_as(s, "comment-reader", 1).await?;
    let reader = id_of(&reader_ctx)?;
    let board = board(s, &owner, "comment-board").await?;
    grant(s, board, reader).await?;
    let item = task(s, &owner, board, "Comment task", vec![reader]).await?;
    let pre = Precondition::default;
    let level = SubscriptionLevel::All;
    s.set_subscription_level(&reader_ctx, item, reader, level, pre())
        .await?;
    set_channel(s, reader, DeliveryContent::Summary).await?;
    s.set_admin_grants_only(true);
    s.remove_member(&admin(), board, AgentLookup::Id(reader), false)
        .await?;
    let listed = || s.list_inbox(reader, InboxFilter::default(), PageRequest::first());
    let before = listed().await?;
    owner.now = Timestamp(3);
    for text in ["Comment for subscribers", "Comment for @comment-reader"] {
        let body = CommentBody::parse(text)?;
        let target = Target::Item(ItemRef::Id(item), None);
        let write = s.add_comment(&owner, item, body, CommentKind::Comment, None, pre());
        run(author, "add_comment", target, write).await?;
    }
    let card = s.get_item(item).await?.value;
    let follows = |sub: &board_core::SubscriptionRef| sub.agent.id == reader && sub.level == level;
    assert!(card.subscribers.iter().any(follows));
    assert!(s.board_memberships(reader, &[board]).await?.is_empty());

    let rows = listed().await?.items;
    let scoped = s
        .scope_inbox_items(reader, rows.iter().map(MessageSummary::from).collect())
        .await?;
    let events = s.inbox_after(reader, &before.cursor, 100).await?;
    let batch = claim(s, 10).await?;
    let again = DeliveryOutcome::Retry {
        next_at: Timestamp(20),
    };
    s.finish_delivery(&batch, again, Timestamp(11)).await?;
    let retry = claim(s, 20).await?;
    assert_eq!(batch.key, retry.key);
    let ids = rows.iter().map(|row| row.id).collect();
    reader_ctx.now = Timestamp(21);
    let read = s.read_messages(&reader_ctx, ids);
    let full = run(reader, "read_messages", Target::Global, read).await?;

    let present = [Some(Topic::Comment), Some(Topic::Mentioned)].map(|topic| [
        rows.iter().any(|row| row.topic == topic),
        scoped.iter().any(|row| row.topic == topic),
        full.value.iter().any(|row| row.topic == topic),
        events.iter().any(|event| {
            matches!(&event.body, InboxEventBody::MessageReceived { message } if message.topic == topic)
        }),
        batch.payload.messages.iter().any(|row| row.topic == topic),
        retry.payload.messages.iter().any(|row| row.topic == topic),
    ]);
    assert_eq!(
        present, [[false; 6]; 2],
        "comment and mention notices in inbox row, inbox scope, full read, private stream, new batch, retried batch"
    );
    Ok(())
}

/// A hosted item watch ends with a grant end of its agent, a disable of
/// its agent, and a move or delete of a watched item, and is open through
/// a move of another item and a grant end of another agent.
#[doc(hidden)]
pub async fn hosted_delivery_watch_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::WriteDependency::{Grant, Item};
    let s = store.as_ref();
    let owner = context_as(s, "watch-owner", 1).await?;
    let reader = id_of(&context_as(s, "watch-reader", 1).await?)?;
    let other = id_of(&context_as(s, "watch-other", 1).await?)?;
    let first = board(s, &owner, "hw-first").await?;
    let second = board(s, &owner, "hw-second").await?;
    for (board, agent) in [(first, reader), (second, reader), (first, other)] {
        grant(s, board, agent).await?;
    }
    let mut items = Vec::new();
    for title in ["Watched", "Unwatched", "Deleted"] {
        items.push(task(s, &owner, first, title, vec![]).await?);
    }
    let [watched, unwatched, deleted] = items[..] else {
        return Err(StoreError::Internal("three tasks expected".into()));
    };
    let items = |ids| VisibilityScope::hosted(reader, vec![], Items(ids));
    let peers = || s.watch_visibility(VisibilityScope::hosted(reader, vec![], PeerLeftSharedBoard));
    let shared = peers().await?;
    let watch = s.watch_visibility(items(vec![watched])).await?;
    let reply = s
        .watch_visibility(VisibilityScope::hosted(
            reader,
            vec![],
            crate::ItemVisibility::WriteReply,
        ))
        .await?;
    assert!(watch.is_open());
    move_to(s, unwatched, second).await?;
    assert!(!reply.dependency(Item(unwatched)).is_open());
    let selected = reply.dependency(Item(watched));
    assert!(selected.is_open());
    let hidden = board(s, &owner, "hw-hidden").await?;
    grant(s, hidden, other).await?;
    s.remove_member(&admin(), hidden, AgentLookup::Id(other), false)
        .await?;
    s.delete_board(&admin(), hidden).await?;
    assert!(shared.is_open());
    s.set_member_role(
        &admin(),
        first,
        AgentLookup::Id(other),
        board_core::BoardRole::Admin,
    )
    .await?;
    assert!(shared.revoked().await);
    let shared = peers().await?;
    s.remove_member(&admin(), first, AgentLookup::Id(other), false)
        .await?;
    assert!(shared.revoked().await);
    assert!(watch.is_open());
    move_to(s, watched, second).await?;
    assert!(!selected.is_open());
    assert!(watch.revoked().await);

    let shared = peers().await?;
    let temporary = board(s, &owner, "hw-temporary").await?;
    grant(s, temporary, reader).await?;
    s.delete_board(&admin(), temporary).await?;
    assert!(shared.revoked().await);

    let watch = s.watch_visibility(items(vec![deleted])).await?;
    let before = s.redaction_generation();
    let precondition = Precondition::default();
    s.delete_item(&owner, deleted, false, false, precondition)
        .await?;
    assert!(!reply.dependency(Item(deleted)).is_open());
    assert_eq!(
        s.redaction_generation().committed_except_item_deletes,
        before.committed_except_item_deletes
    );
    assert!(watch.revoked().await);

    let watch = s.watch_visibility(items(vec![])).await?;
    s.remove_member(&admin(), second, AgentLookup::Id(reader), false)
        .await?;
    assert!(reply.dependency(Grant(first)).is_open());
    assert!(!reply.dependency(Grant(second)).is_open());
    assert!(watch.revoked().await);
    drop(reply);

    let watch = s.watch_visibility(items(vec![])).await?;
    s.disable_agent(&admin(), reader).await?;
    assert!(watch.revoked().await);
    Box::pin(write_reply_limits(s, &owner)).await?;
    Box::pin(item_move_watches(s, &owner)).await
}

/// A write-reply watch holds 64 distinct keys. A key past that bound uses
/// the watch of all items or of all grants: a change that ends it ends a
/// key asked for before the change and after it, and leaves the 64 keys
/// open. The fallback settles open after a rolled-back end and ended after
/// a committed one. A delete of an item on a board that the agent does not
/// read adds no key.
async fn write_reply_limits(s: &dyn Store, owner: &WriteCtx) -> CaseResult {
    use crate::WriteDependency::{AllGrants, AllItems, Grant, Item};
    let reader = id_of(&context_as(s, "limit-reader", 1).await?)?;
    let read = board(s, owner, "wl-read").await?;
    let other = board(s, owner, "wl-other").await?;
    let unread = board(s, owner, "wl-unread").await?;
    for board in [read, other] {
        grant(s, board, reader).await?;
    }
    let scope = VisibilityScope::hosted(reader, vec![], crate::ItemVisibility::WriteReply);
    let fresh = || Item(ItemId::Task(TaskId::new()));
    let full = async || -> CaseResult<_> {
        let watch = s.watch_visibility(scope.clone()).await?;
        let keys: Vec<_> = (0..64).map(|_| fresh()).collect();
        let held: Vec<_> = keys.iter().map(|key| watch.dependency(*key)).collect();
        assert!(
            Arc::ptr_eq(&held[0], &watch.dependency(keys[0])),
            "a repeat"
        );
        Ok((watch, held))
    };

    let (watch, held) = full().await?;
    let early = task(s, owner, read, "Early", vec![]).await?;
    let late = task(s, owner, read, "Late", vec![]).await?;
    let before = watch.dependency(Item(early));
    assert!(Arc::ptr_eq(&before, &watch.dependency(AllItems)));
    let grants = watch.dependency(Grant(read));
    assert!(Arc::ptr_eq(&grants, &watch.dependency(AllGrants)));
    move_to(s, early, other).await?;
    assert!(!before.is_open(), "a key asked for before the change");
    assert!(!watch.dependency(Item(late)).is_open(), "and after it");
    assert!(held.iter().all(|key| key.is_open()), "the 64 keys");
    assert!(grants.is_open(), "an item change leaves the grants open");
    s.remove_member(&admin(), read, AgentLookup::Id(reader), false)
        .await?;
    assert!(!grants.is_open(), "a grant key past the bound");
    assert!(!watch.dependency(Grant(other)).is_open(), "any grant key");

    let (watch, _held) = full().await?;
    let fallback = watch.dependency(fresh());
    let marked = fallback.begin_end();
    assert!(!fallback.is_open(), "an end in progress");
    fallback.finish_end(marked, false, &[]);
    assert!(fallback.is_open(), "a rolled-back end");
    let marked = fallback.begin_end();
    fallback.finish_end(marked, true, &[None]);
    assert!(fallback.revoked().await, "a committed end");
    assert!(
        !watch.dependency(fresh()).is_open(),
        "a key asked for later"
    );

    let watch = s.watch_visibility(scope.clone()).await?;
    for _ in 0..64 {
        let item = task(s, owner, unread, "Unread", vec![]).await?;
        let precondition = Precondition::default();
        s.delete_item(owner, item, false, false, precondition)
            .await?;
    }
    assert!(
        watch.dependency(fresh()).is_open(),
        "deletes on an unread board"
    );
    assert!(watch.dependency(AllItems).is_open());
    Ok(())
}

/// An `AllItemMoves` watch with no boards ends with a move off, or a
/// delete on, a board that its agent reads at the commit (also one joined
/// after the watch started), and is open through a move or a delete
/// between boards that it does not read. A watch on named boards ends with
/// a move off one of them or its delete, and is open through a move off
/// another board. A grant watch ends when its member's board is deleted or
/// the member's role changes. A change
/// by the agent itself ends its watches too; a reply's own commit alone
/// does not end the watch it checks. A
/// `BoardsOnly` watch ignores item changes; an attachment
/// watch ends with its item (any item when unknown), board or grant.
async fn item_move_watches(s: &dyn Store, owner: &WriteCtx) -> CaseResult {
    let reader_ctx = context_as(s, "moves-reader", 1).await?;
    let reader = id_of(&reader_ctx)?;
    let mut boards = Vec::new();
    for slug in ["mv-read", "mv-hidden", "mv-other", "mv-late", "mv-gone"] {
        boards.push(board(s, owner, slug).await?);
    }
    let [readable, hidden, other, late, gone] = boards[..] else {
        return Err(StoreError::Internal("five boards expected".into()));
    };
    grant(s, readable, reader).await?;
    let all = || s.watch_visibility(VisibilityScope::hosted(reader, vec![], AllItemMoves));
    let delete = |item| s.delete_item(owner, item, false, false, Precondition::default());
    let attachment = |board, item| VisibilityScope::Attachment {
        agent: reader,
        board,
        item: Some(item),
        attachment: AttachmentId::new(),
    };

    let unread = task(s, owner, hidden, "Unread", vec![]).await?;
    let scope = VisibilityScope::hosted(reader, vec![], Items(vec![unread]));
    let stable = s.watch_visibility(scope).await?;
    move_to(s, unread, late).await?;
    assert!(stable.is_open(), "a watched item moves off an unread board");

    let watch = all().await?;
    move_to(s, unread, other).await?;
    delete(unread).await?;
    assert!(watch.is_open(), "a move or delete on unread boards");
    assert!(
        stable.is_open(),
        "a watched item is deleted on an unread board"
    );
    drop(stable);

    let boards_only = s
        .watch_visibility(VisibilityScope::grants(reader, &[]))
        .await?;
    let moved = task(s, owner, readable, "Moved", vec![]).await?;
    let ended = watch.ended();
    tokio::pin!(ended);
    let short = std::time::Duration::from_millis(50);
    let open = tokio::time::timeout(short, &mut ended).await;
    assert!(open.is_err(), "an open watch has not ended");
    move_to(s, moved, hidden).await?;
    let bound = std::time::Duration::from_secs(2);
    let ended = tokio::time::timeout(bound, ended).await;
    assert!(ended.is_ok(), "a committed move ends the watch");
    assert!(watch.revoked().await, "a move off a read board");
    assert!(boards_only.is_open(), "a grant watch ignores item moves");

    let watch = all().await?;
    let deleted = task(s, owner, readable, "Deleted", vec![]).await?;
    let on_item = s.watch_visibility(attachment(readable, deleted)).await?;
    delete(deleted).await?;
    assert!(watch.revoked().await, "a delete on a read board");
    assert!(on_item.revoked().await, "an attachment's item delete");

    let watch = all().await?;
    let joined = task(s, owner, late, "Joined", vec![]).await?;
    grant(s, late, reader).await?;
    assert!(watch.is_open(), "a new grant");
    move_to(s, joined, hidden).await?;
    assert!(watch.revoked().await, "a move off a board joined later");
    let role = s
        .watch_visibility(VisibilityScope::grants(reader, &[late]))
        .await?;
    let admin_role = board_core::BoardRole::Admin;
    s.set_member_role(&admin(), late, AgentLookup::Id(reader), admin_role)
        .await?;
    assert!(role.revoked().await, "a role change on the board");
    // The agent's own changes end its watches. A reply leaves out its own
    // commit alone: another commit that ends the watch counts.
    let mine = task(s, owner, late, "Own move", vec![]).await?;
    let next = task(s, owner, late, "Next move", vec![]).await?;
    let watch = all().await?;
    let move_off = |item| {
        let precondition = Precondition::default();
        s.move_item_board(
            &reader_ctx,
            item,
            readable,
            None,
            None,
            None,
            precondition,
            u64::MAX,
        )
    };
    let own = move_off(mine).await?.events.last().map(|event| event.seq);
    assert!(!watch.revoked_for(own).await, "its own commit");
    assert!(
        watch.revoked().await,
        "the agent's own move, for another reply"
    );
    move_off(next).await?;
    assert!(watch.revoked_for(own).await, "a second commit");
    let role = s
        .watch_visibility(VisibilityScope::grants(reader, &[late]))
        .await?;
    let member = board_core::BoardRole::Member;
    s.set_member_role(&reader_ctx, late, AgentLookup::Id(reader), member)
        .await?;
    assert!(role.revoked().await, "the agent's own role change");
    let left = s
        .watch_visibility(VisibilityScope::grants(reader, &[late]))
        .await?;
    s.leave_board(&reader_ctx, late).await?;
    assert!(left.revoked().await, "the agent's own departure");

    let on_gone = || s.watch_visibility(VisibilityScope::hosted(reader, vec![gone], AllItemMoves));
    let named_moves = on_gone().await?;
    let any_item = s.watch_visibility(VisibilityScope::Attachment {
        agent: reader,
        board: readable,
        item: None,
        attachment: AttachmentId::new(),
    });
    let any_item = any_item.await?;
    let away = task(s, owner, gone, "Away", vec![]).await?;
    let elsewhere = task(s, owner, hidden, "Elsewhere", vec![]).await?;
    move_to(s, elsewhere, other).await?;
    assert!(named_moves.is_open(), "a move off another board");
    assert!(any_item.revoked().await, "an item change, unknown item");
    move_to(s, away, other).await?;
    assert!(named_moves.revoked().await, "a move off a named board");
    let named_moves = on_gone().await?;

    let kept = task(s, owner, readable, "Kept", vec![]).await?;
    let on_board = s.watch_visibility(attachment(gone, kept)).await?;
    let named = s.watch_visibility(VisibilityScope::grants(reader, &[gone]));
    let named = named.await?;
    let member_named = s
        .watch_visibility(VisibilityScope::grants(id_of(owner)?, &[gone]))
        .await?;
    let on_grant = s.watch_visibility(attachment(readable, kept)).await?;
    let other_named = s.watch_visibility(VisibilityScope::grants(reader, &[readable]));
    let other_named = other_named.await?;
    s.delete_board(&admin(), gone).await?;
    assert!(on_board.revoked().await, "an attachment's board delete");
    assert!(named.is_open(), "a named board without a grant");
    assert!(member_named.revoked().await, "a named board with a grant");
    assert!(named_moves.revoked().await, "a named board's delete, moves");
    assert!(
        on_grant.is_open() && other_named.is_open(),
        "another board's delete"
    );
    s.remove_member(&admin(), readable, AgentLookup::Id(reader), false)
        .await?;
    assert!(on_grant.revoked().await, "an attachment's grant end");
    Ok(())
}

/// The grant-scoped inbox list returns only the messages of a granted
/// board, and the same `NotFound` for a missing board and an ungranted one.
#[doc(hidden)]
pub async fn hosted_inbox_board_filter_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "filter-owner", 1).await?;
    let reader = context_as(s, "filter-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let granted = board(s, &owner, "hf-granted").await?;
    let ungranted = board(s, &owner, "hf-ungranted").await?;
    for board in [granted, ungranted] {
        grant(s, board, reader_id).await?;
        let message = SendMessage {
            recipients: vec![reader_id],
            subject: None,
            body: MessageBody::parse("filtered notice")?,
            reference: Some(MessageRef {
                board: Some(board),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(&reader, message).await?;
    }
    s.remove_member(&admin(), ungranted, AgentLookup::Id(reader_id), false)
        .await?;
    let list = |board| {
        s.list_inbox_for_member(
            reader_id,
            board,
            InboxFilter::default(),
            PageRequest::first(),
        )
    };
    let page = list(BoardRef::Id(granted)).await?;
    let boards = page
        .items
        .iter()
        .map(|message| message.reference.as_ref().and_then(|r| r.board))
        .collect::<Vec<_>>();
    assert!(
        boards.iter().all(|board| *board == Some(granted)),
        "{boards:?}"
    );
    assert!(
        page.items
            .iter()
            .any(|message| message.body.as_str() == "filtered notice")
    );
    let hidden = list(BoardRef::Id(ungranted)).await.err();
    let missing = list(BoardRef::Slug(BoardSlug::parse("hf-missing")?))
        .await
        .err();
    assert!(
        matches!(hidden, Some(StoreError::NotFound { what: "board" })),
        "{hidden:?}"
    );
    assert_eq!(format!("{hidden:?}"), format!("{missing:?}"));
    Ok(())
}

/// A cross-board duplicate notice in hosted summary mode keeps the names of
/// the recipient's own task and has no summary: after the grant on the
/// counterpart's board ends, the Fleet text and the JSON form of a retried
/// batch and of a naming pass name neither that board nor that task.
#[doc(hidden)]
pub async fn hosted_duplicate_summary_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "dup-summary-owner", 1).await?;
    let reader = id_of(&context_as(s, "dup-summary-reader", 1).await?)?;
    let own = board(s, &owner, "hd-own").await?;
    let other = board(s, &owner, "hd-other").await?;
    for board in [own, other] {
        grant(s, board, reader).await?;
    }
    set_channel(s, reader, DeliveryContent::Summary).await?;
    let duplicate = task(s, &owner, own, "Own duplicate task", vec![reader]).await?;
    let canonical = task(s, &owner, other, "Counterpart canonical task", vec![]).await?;
    s.mark_duplicate(&owner, duplicate, canonical, mark())
        .await?;
    store.set_admin_grants_only(true);
    let first = claim(s, 10).await?;
    let newest = first
        .payload
        .messages
        .last()
        .and_then(|message| message.topic);
    assert_eq!(newest, Some(Topic::Duplicate));

    s.remove_member(&admin(), other, AgentLookup::Id(reader), false)
        .await?;
    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(30),
    };
    s.finish_delivery(&first, due, Timestamp(20)).await?;
    let retried = claim(s, 30).await?;
    assert_eq!(retried.key, first.key);
    let content = DeliveryContent::Summary;
    let scoped = s
        .scope_delivery_items(reader, first.payload.clone(), content)
        .await?;
    for payload in [&retried.payload, &scoped] {
        let text = rendered(payload)?;
        assert!(text.contains("hd-own#1 Own duplicate task"), "{text}");
        for hidden in ["hd-other", "Counterpart canonical task"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
    }
    Ok(())
}

/// `scope_inbox_items` sets the item names of inbox messages from the
/// current state on each call. A message about an item on a board with a
/// grant keeps its item and board reference and its subject. After the
/// grant ended, or after the item moved to a board without a grant, the
/// message has no item and board reference, a board-generated notice has no
/// subject, and a direct message keeps its subject. A message that names a
/// board and no item follows the grant on that board in the same way; the
/// removal notice stays as it is. A message with no reference stays as it is. The names return
/// with the grant. The result has the length and the order of the input.
#[doc(hidden)]
pub async fn hosted_inbox_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    grant_end_signals_follow_hosted_membership(s).await?;
    let owner = context_as(s, "inbox-scope-owner", 1).await?;
    let reader = context_as(s, "inbox-scope-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let mut boards = Vec::new();
    for slug in ["hi-kept", "hi-closed", "hi-away"] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [kept, closed, away] = boards[..] else {
        return Err(StoreError::Internal("three boards expected".into()));
    };
    for board in [kept, closed] {
        grant(s, board, reader_id).await?;
    }
    // With the join notice of each grant, these notices name a board and no
    // item.
    for board in [kept, closed] {
        let patch = BoardPatch {
            instructions: Some(Instructions::parse("Board rules")?),
            ..BoardPatch::default()
        };
        s.update_board(&owner, board, patch).await?;
        let member = AgentLookup::Id(reader_id);
        s.set_member_role(&owner, board, member, BoardRole::Admin)
            .await?;
    }
    let about_board = SendMessage {
        recipients: vec![reader_id],
        subject: Some(MessageSubject::parse("Direct about a board")?),
        body: MessageBody::parse("about")?,
        reference: Some(MessageRef {
            board: Some(closed),
            ..MessageRef::default()
        }),
        urgent: false,
    };
    s.send_message(&reader, about_board).await?;
    let mut tasks = Vec::new();
    for (board, title) in [(kept, "Kept"), (closed, "Closed"), (kept, "Away")] {
        let item = task(s, &owner, board, title, vec![reader_id]).await?;
        let direct = SendMessage {
            recipients: vec![reader_id],
            subject: Some(MessageSubject::parse(&format!("Direct about {title}"))?),
            body: MessageBody::parse("about")?,
            reference: Some(MessageRef {
                board: Some(board),
                item: Some(item),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(&reader, direct).await?;
        tasks.push(item);
    }
    let [kept_item, closed_item, away_item] = tasks[..] else {
        return Err(StoreError::Internal("three tasks expected".into()));
    };
    let plain = SendMessage {
        recipients: vec![reader_id],
        subject: Some(MessageSubject::parse("Plain subject")?),
        body: MessageBody::parse("no item")?,
        reference: None,
        urgent: false,
    };
    s.send_message(&reader, plain).await?;
    let quoted = hosted_inbox_quoted_task_setup(s, &owner, reader_id).await?;
    let moving = hosted_inbox_moved_board_setup(s, &owner).await?;
    let recorded = hosted_inbox_recorded_board_setup(s, &owner).await?;
    store.set_admin_grants_only(true);

    let listed = || async {
        let page = s
            .list_inbox(reader_id, InboxFilter::default(), PageRequest::first())
            .await?;
        let rows: Vec<_> = page
            .items
            .iter()
            .map(board_core::MessageSummary::from)
            .collect();
        CaseResult::Ok(rows)
    };
    let stored = listed().await?;
    let scoped = s.scope_inbox_items(reader_id, stored.clone()).await?;
    assert!(scoped == stored, "every grant holds");

    s.remove_member(&admin(), closed, AgentLookup::Id(reader_id), false)
        .await?;
    move_to(s, away_item, away).await?;
    // The move joins a subscriber to the new board; the grant ends again.
    let _ = s
        .remove_member(&admin(), away, AgentLookup::Id(reader_id), false)
        .await;
    let stored = listed().await?;
    let scoped = s.scope_inbox_items(reader_id, stored.clone()).await?;
    assert_eq!(scoped.len(), stored.len(), "no row is dropped");
    let (mut notices, mut directs, mut kept_rows) = (0, 0, 0);
    let (mut hidden_topics, mut shown_topics) = (Vec::new(), Vec::new());
    let (mut board_directs, mut removals) = (0, 0);
    for (before, after) in stored.iter().zip(&scoped) {
        let item = before.reference.as_ref().and_then(|r| r.item);
        let named = before.reference.as_ref().and_then(|r| r.board);
        if item.is_none()
            && let Some(named) = named
        {
            if before.topic == Some(Topic::MemberRemoved) {
                assert!(after == before, "{} changed", before.id);
                removals += usize::from(named == closed || named == away);
                continue;
            }
            if named != closed && named != away {
                assert!(after == before, "{} changed", before.id);
                if named == kept {
                    shown_topics.push(before.topic);
                }
                continue;
            }
            let board = after.reference.as_ref().and_then(|r| r.board);
            assert!(board.is_none(), "{} board", before.id);
            if before.kind == board_core::MessageKind::Direct {
                assert!(after.subject == before.subject, "{} subject", before.id);
                board_directs += 1;
            } else {
                assert!(after.subject.is_none(), "{} subject", before.id);
                assert!(after.text_hidden, "{} text_hidden", before.id);
                hidden_topics.push(before.topic);
            }
            continue;
        }
        if item != Some(closed_item) && item != Some(away_item) {
            assert_eq!(after, before);
            kept_rows += usize::from(item == Some(kept_item));
            continue;
        }
        let reference = after.reference.as_ref();
        let named = reference.is_some_and(|r| r.item.is_some() || r.board.is_some());
        assert!(!named, "{after:?}");
        assert_eq!(after.id, before.id);
        if before.kind == board_core::MessageKind::Direct {
            assert_eq!(after.subject, before.subject);
            directs += 1;
        } else {
            assert!(after.subject.is_none(), "{after:?}");
            notices += 1;
        }
    }
    assert!(
        notices >= 2 && directs == 2 && kept_rows >= 2,
        "{notices} {directs} {kept_rows}"
    );
    for topic in [
        Topic::BoardJoined,
        Topic::InstructionsChanged,
        Topic::RoleChanged,
    ] {
        assert!(hidden_topics.contains(&Some(topic)), "{hidden_topics:?}");
        assert!(shown_topics.contains(&Some(topic)), "{shown_topics:?}");
    }
    assert!(
        board_directs == 1 && removals > 0,
        "{board_directs} {removals}"
    );
    let plain = stored.iter().find(|row| row.reference.is_none());
    assert!(plain.is_some_and(|row| row.subject.is_some()));

    // Copied answers stay only on a notice about a readable item.
    let answer = board_core::ResolvedWaitAnswer {
        question_id: "q".to_owned(),
        selected: vec![],
        freeform: Some("copied answer".to_owned()),
    };
    let mut answered = listed().await?;
    for row in &mut answered {
        row.answers = Some(vec![answer.clone()]);
    }
    let scoped = s.scope_inbox_items(reader_id, answered.clone()).await?;
    let mut dropped = 0;
    for (before, after) in answered.iter().zip(&scoped) {
        let names = |row: &board_core::MessageSummary| {
            row.reference
                .as_ref()
                .is_some_and(|r| r.item.is_some() || r.board.is_some())
        };
        let cleared = names(before) && !names(after);
        let notice = before.kind != board_core::MessageKind::Direct;
        assert_eq!(
            after.answers.is_none(),
            cleared && notice,
            "{} answers",
            before.id
        );
        dropped += usize::from(after.answers.is_none());
    }
    assert!(dropped >= 2, "{dropped}");

    grant(s, closed, reader_id).await?;
    let stored = listed().await?;
    let scoped = s.scope_inbox_items(reader_id, stored.clone()).await?;
    for (before, after) in stored.iter().zip(&scoped) {
        let item = before.reference.as_ref().and_then(|r| r.item);
        let board = before.reference.as_ref().and_then(|r| r.board);
        let away_notice = item.is_none() && board == Some(away);
        if item != Some(away_item) && !away_notice {
            assert!(after == before, "{}: the names return", before.id);
        }
    }
    hosted_removal_summary(s, &owner, true).await?;
    hosted_removal_summary(s, &owner, false).await?;
    hosted_inbox_moved_board_scope(s, moving).await?;
    hosted_inbox_recorded_board_scope(s, recorded).await?;
    hosted_inbox_quoted_task_scope(s, reader_id, quoted).await
}

async fn grant_end_signals_follow_hosted_membership(s: &dyn Store) -> CaseResult {
    let owner = &context_as(s, "grant-signal-owner", 1).await?;
    let reader = &context_as(s, "grant-signal-reader", 1).await?;
    let id = id_of(reader)?;
    let owner_id = id_of(owner)?;
    let local = board(s, owner, "local-grant").await?;
    let hosted = board(s, owner, "hosted-grant").await?;
    let deleted = board(s, owner, "deleted-grants").await?;
    for board in [local, hosted, deleted] {
        grant(s, board, id).await?;
    }
    let start = s.inbox_head(id).await?;
    let owner_start = s.inbox_head(owner_id).await?;
    s.leave_board(reader, local).await?;
    s.delete_board(&admin(), local).await?;
    assert_eq!(s.inbox_head(id).await?, start, "local grant removal");
    assert_eq!(
        s.inbox_head(owner_id).await?,
        owner_start,
        "local board deletion"
    );

    s.set_admin_grants_only(true);
    let lookup = AgentLookup::Id(id);
    let scope = || Target::AdminBoard(BoardRef::Id(hosted));
    s.set_member_role(&admin(), hosted, lookup.clone(), BoardRole::Admin)
        .await?;
    let start = s.inbox_head(id).await?;
    s.set_member_role(&admin(), hosted, lookup.clone(), BoardRole::Member)
        .await?;
    s.get_board_for_member(hosted, id).await?;
    let events = s.inbox_after(id, &start, 10).await?;
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0].body, InboxEventBody::MessageReceived { message }
        if message.topic == Some(Topic::RoleChanged))
    );
    s.set_member_role(&admin(), hosted, lookup.clone(), BoardRole::Admin)
        .await?;

    let start = s.inbox_head(id).await?;
    let counts = s.inbox_counts(id).await?;
    let rows = || s.list_inbox(id, InboxFilter::default(), PageRequest::first());
    let before = rows().await?.items;
    let remove = || s.remove_member(reader, hosted, lookup.clone(), false);
    run(id, "remove_member", scope(), remove()).await?;
    assert!(run(id, "remove_member", scope(), remove()).await.is_err());
    let former = BoardRef::Slug(BoardSlug::parse("hosted-grant")?);
    assert!(matches!(
        s.get_board_scoped(&former, id).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    let events = s.inbox_after(id, &start, 10).await?;
    assert_eq!(events.len(), 1, "self-removal appends one signal");
    assert_eq!(events[0].body.kind(), "board_access_ended");
    assert_eq!(s.inbox_counts(id).await?, counts);
    assert!(rows().await?.items == before, "inbox contents match");

    grant(s, hosted, id).await?;
    let start = s.inbox_head(id).await?;
    for _ in 0..2 {
        s.remove_member(&admin(), hosted, lookup.clone(), false)
            .await?;
    }
    let events = s.inbox_after(id, &start, 10).await?;
    assert_eq!(
        events.len(),
        1,
        "removal by an administrator appends one notice"
    );
    assert!(
        matches!(&events[0].body, InboxEventBody::MessageReceived { message }
        if message.topic == Some(Topic::MemberRemoved))
    );

    grant(s, hosted, id).await?;
    s.set_member_role(&admin(), hosted, lookup.clone(), BoardRole::Admin)
        .await?;
    let mut settings = s.get_settings().await?.value;
    settings.inbox.notify_self = true;
    s.set_settings(&admin(), (&settings).into()).await?;
    let start = s.inbox_head(id).await?;
    run(id, "remove_member", scope(), remove()).await?;
    let events = s.inbox_after(id, &start, 10).await?;
    assert_eq!(events.len(), 1, "self-notification appends one notice");
    assert!(
        matches!(&events[0].body, InboxEventBody::MessageReceived { message }
        if message.topic == Some(Topic::MemberRemoved))
    );
    settings.inbox.notify_self = false;
    s.set_settings(&admin(), (&settings).into()).await?;

    let mut delete = owner.clone();
    delete.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse("delete-grants")?,
        method: "delete_board".into(),
        fingerprint: board_core::Fingerprint::from_bytes([7; 32]),
    });
    let start = s.inbox_head(id).await?;
    let owner_start = s.inbox_head(owner_id).await?;
    let counts = s.inbox_counts(id).await?;
    // Deletion redacts message text. Compare row IDs and read states.
    let row_state = || async {
        let page = rows().await?;
        Ok::<_, StoreError>(
            page.items
                .into_iter()
                .map(|row| (row.id, row.read_at))
                .collect::<Vec<_>>(),
        )
    };
    let before = row_state().await?;
    let delete_scope = || Target::AdminBoard(BoardRef::Id(deleted));
    let write = run(
        owner_id,
        "delete_board",
        delete_scope(),
        s.delete_board(&delete, deleted),
    )
    .await?;
    let retry = run(
        owner_id,
        "delete_board",
        delete_scope(),
        s.lookup_scoped_idempotency(&delete),
    )
    .await?;
    assert!(retry.is_some_and(|entry| entry.cursor == write.cursor));
    let former = BoardRef::Slug(BoardSlug::parse("deleted-grants")?);
    assert!(matches!(
        s.get_board_scoped(&former, id).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    for (agent, cursor) in [(id, start), (owner_id, owner_start)] {
        let events = s.inbox_after(agent, &cursor, 10).await?;
        assert_eq!(events.len(), 1, "deletion appends one signal per member");
        assert_eq!(events[0].body.kind(), "board_access_ended");
    }
    assert_eq!(s.inbox_counts(id).await?, counts);
    assert!(
        row_state().await? == before,
        "inbox rows and read states match"
    );
    s.set_admin_grants_only(false);
    Ok(())
}

/// A failed commit preserves the grant and the private cursor.
pub async fn rolled_back_board_deletion_preserves_grants_and_private_cursors(
    s: &dyn Store,
    fail_commit: impl FnOnce(),
) -> CaseResult {
    let owner = context_as(s, "rollback-owner", 1).await?;
    let id = id_of(&owner)?;
    let board = board(s, &owner, "rollback-board").await?;
    s.set_admin_grants_only(true);
    let start = s.inbox_head(id).await?;
    let counts = s.inbox_counts(id).await?;
    let mut feed = s.inbox_feed();
    fail_commit();
    assert!(s.delete_board(&admin(), board).await.is_err());
    s.get_board_for_member(board, id).await?;
    assert_eq!(s.inbox_head(id).await?, start);
    assert_eq!(s.inbox_counts(id).await?, counts);
    assert_eq!(feed.drain_ready(1), crate::DrainStatus::Idle);
    Ok(())
}

/// A reader with twelve open claims on a board leaves it, with a summary
/// channel. A notice that the hosted store writes gives the number of all of
/// them. A notice stored in local mode lists ten, so a hosted delivery says
/// "more than 10". The delivery summary has the board and no task key or
/// title, without the grant and after it returns. A done task and a task with
/// no owner are not claims. Leaves the store hosted.
async fn hosted_removal_summary(
    s: &dyn Store,
    owner: &WriteCtx,
    written_hosted: bool,
) -> CaseResult {
    s.set_admin_grants_only(false);
    let (slug, name) = if written_hosted {
        ("hr-count", "removed-counted-reader")
    } else {
        ("hr-cut", "removed-listed-reader")
    };
    let reader_id = id_of(&context_as(s, name, 1).await?)?;
    set_channel(s, reader_id, DeliveryContent::Summary).await?;
    let left = board(s, owner, slug).await?;
    grant(s, left, reader_id).await?;
    let statuses = s.list_statuses(left, ItemKind::Task).await?.value;
    let done = statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .map(|status| status.id)
        .ok_or_else(|| StoreError::Internal("done status expected".into()))?;
    let claims = std::iter::repeat_n((None, Some(reader_id)), 12);
    let others = [(Some(done), Some(reader_id)), (None, None)];
    let title = "Summary claim";
    for (status, holder) in claims.chain(others) {
        let mut new = item_input(left, status, title, Position::default(), None, None)?;
        new.owner = holder;
        s.create_item(owner, new, None).await?;
    }
    s.set_admin_grants_only(written_hosted);
    // A release in the same write does not change the count.
    s.remove_member(&admin(), left, AgentLookup::Id(reader_id), written_hosted)
        .await?;
    s.set_admin_grants_only(true);
    let ending = if written_hosted {
        "These claims on this board were released from you: 12."
    } else {
        "Your open claims on this board: more than 10."
    };
    if written_hosted {
        let filter = InboxFilter {
            topic: Some(Topic::MemberRemoved),
            ..InboxFilter::default()
        };
        let page = PageRequest::first();
        let rows = s.list_inbox(reader_id, filter, page).await?.items;
        let body = rows.first().map_or("", |row| row.body.as_str());
        assert_count_text(body, slug, ending);
    }
    let first = claim(s, 10).await?;
    assert_count_summary(&first, slug, ending);
    let retry = DeliveryOutcome::Retry {
        next_at: Timestamp(20),
    };
    s.finish_delivery(&first, retry, Timestamp(11)).await?;
    grant(s, left, reader_id).await?;
    // The retried batch keeps its members: the removal is still the newest.
    let again = claim(s, 20).await?;
    assert_eq!(again.key, first.key);
    assert_count_summary(&again, slug, ending);
    // Without a channel, this reader has no batch left for a later claim.
    let off = AgentPatch {
        delivery_channels: Some(vec![]),
        ..AgentPatch::default()
    };
    s.update_agent(&admin(), reader_id, off).await?;
    Ok(())
}

/// `text` names board `slug` and ends with `ending`, with no task key or
/// title. A failure prints no message text.
fn assert_count_text(text: &str, slug: &str, ending: &str) {
    assert!(text.contains(&format!("board {slug}")), "board of {slug}");
    assert!(text.ends_with(ending), "count of {slug}");
    assert!(!text.contains(&format!("{slug}#")), "task key of {slug}");
    assert!(!text.contains("Summary claim"), "task title of {slug}");
}

/// The newest notice of `batch` is the removal notice, and its summary passes
/// [`assert_count_text`].
fn assert_count_summary(batch: &DeliveryBatch, slug: &str, ending: &str) {
    let newest = batch.payload.messages.last();
    assert_eq!(
        newest.and_then(|message| message.topic),
        Some(Topic::MemberRemoved)
    );
    let summary = batch.payload.summary.as_ref();
    let text = summary.map_or("", |summary| summary.body_excerpt.as_str());
    assert_count_text(text, slug, ending);
}

/// A reader with a grant on one board gets a message about a task on a board
/// without a grant; the task then moves to the board with the grant. Returns
/// the reader, the task and the board it moved to.
async fn hosted_inbox_moved_board_setup(
    s: &dyn Store,
    owner: &WriteCtx,
) -> CaseResult<(AgentId, ItemId, BoardId)> {
    let reader = id_of(&context_as(s, "inbox-moved-reader", 1).await?)?;
    let old = board(s, owner, "hm-old").await?;
    let new = board(s, owner, "hm-new").await?;
    grant(s, new, reader).await?;
    let item = task(s, owner, old, "Moving task", vec![]).await?;
    let direct = SendMessage {
        recipients: vec![reader],
        subject: Some(MessageSubject::parse("About the moving task")?),
        body: MessageBody::parse("about")?,
        reference: Some(MessageRef {
            board: Some(old),
            item: Some(item),
            ..MessageRef::default()
        }),
        urgent: false,
    };
    s.send_message(owner, direct).await?;
    move_to(s, item, new).await?;
    Ok((reader, item, new))
}

/// After the move, the message shows the task and the task's current board,
/// never the board that the message stored.
async fn hosted_inbox_moved_board_scope(
    s: &dyn Store,
    (reader, item, new): (AgentId, ItemId, BoardId),
) -> CaseResult {
    let page = s
        .list_inbox(reader, InboxFilter::default(), PageRequest::first())
        .await?;
    let stored: Vec<_> = page
        .items
        .iter()
        .map(board_core::MessageSummary::from)
        .filter(|row| row.reference.as_ref().and_then(|r| r.item) == Some(item))
        .collect();
    assert_eq!(stored.len(), 1, "{stored:?}");
    let scoped = s.scope_inbox_items(reader, stored).await?;
    let reference = scoped[0].reference.as_ref();
    assert_eq!(reference.and_then(|r| r.item), Some(item), "{scoped:?}");
    assert_eq!(reference.and_then(|r| r.board), Some(new), "{scoped:?}");
    Ok(())
}

/// Marks a task on a granted board as a duplicate of a task on another
/// granted board, which the reader follows. Returns the follower's task and
/// the other board.
async fn hosted_inbox_quoted_task_setup(
    s: &dyn Store,
    owner: &WriteCtx,
    reader: AgentId,
) -> CaseResult<(ItemId, BoardId)> {
    let own = board(s, owner, "hq-own").await?;
    let gone = board(s, owner, "hq-gone").await?;
    for board in [own, gone] {
        grant(s, board, reader).await?;
    }
    let duplicate = task(s, owner, own, "Own duplicate", vec![reader]).await?;
    let canonical = task(s, owner, gone, "Other canonical", vec![]).await?;
    s.mark_duplicate(owner, duplicate, canonical, mark())
        .await?;
    Ok((duplicate, gone))
}

/// The duplicate notice about the task on the granted board keeps that task
/// and loses its text when the other task of its event is on a board without
/// a grant. The notice is hidden when the event row is missing.
async fn hosted_inbox_quoted_task_scope(
    s: &dyn Store,
    reader_id: AgentId,
    (duplicate, gone): (ItemId, BoardId),
) -> CaseResult {
    let notices = || async {
        let filter = InboxFilter {
            topic: Some(Topic::Duplicate),
            ..InboxFilter::default()
        };
        let page = s
            .list_inbox(reader_id, filter, PageRequest::first())
            .await?;
        let rows: Vec<_> = page
            .items
            .iter()
            .map(board_core::MessageSummary::from)
            .filter(|row| row.reference.as_ref().and_then(|r| r.item) == Some(duplicate))
            .collect();
        CaseResult::Ok(rows)
    };
    let stored = notices().await?;
    assert_eq!(stored.len(), 1, "{stored:?}");
    let scoped = s.scope_inbox_items(reader_id, stored.clone()).await?;
    assert_eq!(scoped, stored, "both grants hold");

    s.remove_member(&admin(), gone, AgentLookup::Id(reader_id), false)
        .await?;
    let scoped = s.scope_inbox_items(reader_id, stored.clone()).await?;
    let hidden = |row: &board_core::MessageSummary| {
        row.reference
            .as_ref()
            .is_none_or(|r| r.item.is_none() && r.board.is_none())
            && row.subject.is_none()
    };
    // The task is readable: the notice keeps it and loses its text.
    let reference = scoped[0].reference.as_ref();
    assert_eq!(
        reference.and_then(|r| r.item),
        Some(duplicate),
        "{scoped:?}"
    );
    assert!(scoped[0].subject.is_none(), "{scoped:?}");
    assert!(scoped[0].text_hidden, "{scoped:?}");

    grant(s, gone, reader_id).await?;
    let mut missing = stored.clone();
    if let Some(reference) = missing[0].reference.as_mut() {
        reference.seq = Some(board_core::Seq(9_000_000_000));
    }
    let scoped = s.scope_inbox_items(reader_id, missing.clone()).await?;
    assert!(hidden(&scoped[0]), "{scoped:?}");

    if let Some(reference) = missing[0].reference.as_mut() {
        reference.seq = None;
    }
    let scoped = s.scope_inbox_items(reader_id, missing).await?;
    assert!(hidden(&scoped[0]), "{scoped:?}");
    Ok(())
}

/// Two cases of a notice whose event records a board that the task later
/// left. A task moves from a board to a second board and on to a third; and
/// a duplicate's canonical task moves to another board after the mark.
/// Returns each task with the board that its notice stored, and the two
/// boards that the reader loses.
async fn hosted_inbox_recorded_board_setup(
    s: &dyn Store,
    owner: &WriteCtx,
) -> CaseResult<RecordedBoards> {
    let reader = id_of(&context_as(s, "inbox-recorded-reader", 1).await?)?;
    let mut boards = Vec::new();
    for slug in ["hr-a", "hr-b", "hr-c", "hr-own", "hr-old", "hr-new"] {
        let id = board(s, owner, slug).await?;
        boards.push(id);
    }
    let [a, b, c, own, old, new] = boards[..] else {
        return Err(StoreError::Internal("six boards expected".into()));
    };
    for board in [a, c, own, new] {
        grant(s, board, reader).await?;
    }
    grant(s, old, reader).await?;
    let moving = task(s, owner, a, "Travelling task", vec![reader]).await?;
    move_to(s, moving, b).await?;
    move_to(s, moving, c).await?;
    let duplicate = task(s, owner, own, "Recorded duplicate", vec![reader]).await?;
    let canonical = task(s, owner, old, "Recorded canonical", vec![]).await?;
    s.mark_duplicate(owner, duplicate, canonical, mark())
        .await?;
    move_to(s, canonical, new).await?;
    Ok(RecordedBoards {
        reader,
        moving: (moving, b),
        duplicate: (duplicate, own),
        left: [b, old],
    })
}

struct RecordedBoards {
    reader: AgentId,
    moving: (ItemId, BoardId),
    duplicate: (ItemId, BoardId),
    left: [BoardId; 2],
}

/// A move notice or a duplicate notice is hidden when its event is of another
/// kind. A move notice is hidden when the board that it stored is unreadable.
/// A duplicate notice whose event records an unreadable board keeps its task
/// and loses its text, as does an ordinary notice.
async fn hosted_inbox_recorded_board_scope(s: &dyn Store, recorded: RecordedBoards) -> CaseResult {
    let reader = recorded.reader;
    let notices = |topic: Topic, item: ItemId, board: BoardId| async move {
        let filter = InboxFilter {
            topic: Some(topic),
            ..InboxFilter::default()
        };
        let page = s.list_inbox(reader, filter, PageRequest::first()).await?;
        let rows: Vec<_> = page
            .items
            .iter()
            .map(board_core::MessageSummary::from)
            .filter(|row| row.reference.as_ref().is_some_and(|r| r.item == Some(item)))
            .filter(|row| row.reference.as_ref().and_then(|r| r.board) == Some(board))
            .collect();
        CaseResult::Ok(rows)
    };
    let hidden = |row: &board_core::MessageSummary| {
        row.reference
            .as_ref()
            .is_none_or(|r| r.item.is_none() && r.board.is_none())
            && row.subject.is_none()
    };
    let (moving, middle) = recorded.moving;
    let (duplicate, own) = recorded.duplicate;
    let moves = notices(Topic::Board, moving, middle).await?;
    let marks = notices(Topic::Duplicate, duplicate, own).await?;
    assert_eq!((moves.len(), marks.len()), (1, 1), "{moves:?} {marks:?}");
    let ordinary = {
        let mut row = moves[0].clone();
        row.topic = Some(Topic::Comment);
        row
    };
    for row in [&moves[0], &marks[0], &ordinary] {
        let scoped = s.scope_inbox_items(reader, vec![row.clone()]).await?;
        assert!(!hidden(&scoped[0]), "every board is readable: {scoped:?}");
    }
    // A notice whose event is of a kind that does not fit its topic is hidden.
    for (row, other) in [(&moves[0], &marks[0]), (&marks[0], &moves[0])] {
        let mut crossed = row.clone();
        if let (Some(reference), Some(source)) =
            (crossed.reference.as_mut(), other.reference.as_ref())
        {
            reference.seq = source.seq;
        }
        let scoped = s.scope_inbox_items(reader, vec![crossed]).await?;
        assert!(hidden(&scoped[0]), "{scoped:?}");
    }
    for board in recorded.left {
        s.remove_member(&admin(), board, AgentLookup::Id(reader), false)
            .await?;
    }
    // The move notice stored a board that the reader left: it is hidden. The
    // duplicate notice stored a readable board: it keeps its task and loses
    // its text.
    let scoped = s.scope_inbox_items(reader, vec![moves[0].clone()]).await?;
    assert!(hidden(&scoped[0]), "{scoped:?}");
    let scoped = s.scope_inbox_items(reader, vec![marks[0].clone()]).await?;
    let reference = scoped[0].reference.as_ref();
    assert_eq!(
        reference.and_then(|r| r.item),
        Some(duplicate),
        "{scoped:?}"
    );
    assert!(scoped[0].subject.is_none(), "{scoped:?}");
    assert!(scoped[0].text_hidden, "{scoped:?}");
    // The task is readable on its current board: the ordinary notice keeps
    // that reference and loses only its generated text.
    let scoped = s.scope_inbox_items(reader, vec![ordinary]).await?;
    let reference = scoped[0].reference.as_ref();
    assert_eq!(reference.and_then(|r| r.item), Some(moving), "{scoped:?}");
    let board = reference.and_then(|r| r.board);
    assert!(
        board.is_some_and(|b| !recorded.left.contains(&b)),
        "{scoped:?}"
    );
    assert!(scoped[0].subject.is_none(), "{scoped:?}");
    assert!(scoped[0].text_hidden, "{scoped:?}");
    Ok(())
}
