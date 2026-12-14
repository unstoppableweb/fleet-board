//! Duplicate and symmetric task relations, including their compound effects.

use super::{
    AgentId, Arc, CaseResult, ConflictReason, EventBody, PageRequest, Position, Precondition,
    StatusCategory, Store, StoreError, WriteCtx, context, context_as, item_input, make_board,
    make_item,
};
use crate::InboxFilter;
use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, Fingerprint, HandOffReason, IdempotencyKey,
    ItemChange, ItemKind, RelationChangeReason, RelationKind, RelationRecordKind, StatusId,
    StatusRole, SubscriptionLevel, Topic, WaitingQuestion,
    input::{
        BoardPatch, ClaimItem, ItemPatch, MarkDuplicate, MoveTo, NewBoard, NewStatus, ReleaseItem,
        SetOwner, SetWaiting, StatusPatch,
    },
};

fn agent_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

fn status_id(board: &super::BoardWithStatuses, category: StatusCategory) -> CaseResult<StatusId> {
    board
        .task_statuses
        .iter()
        .find(|status| status.category == category)
        .map(|status| status.id)
        .ok_or_else(|| StoreError::Internal(format!("missing {category:?} status fixture")))
}

async fn unread_count(store: &dyn Store, agent: AgentId, topic: Topic) -> CaseResult<usize> {
    Ok(store
        .list_inbox(
            agent,
            InboxFilter {
                topic: Some(topic),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .len())
}

/// Marks a duplicate atomically, copies subscriber levels and emits the
/// relation, release and addressed wait-clear notices.
#[doc(hidden)]
pub async fn duplicate_mark_and_reopen_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "relations-mark", 2).await?;
    assert!(
        board
            .task_statuses
            .iter()
            .all(|status| status.role.is_none())
    );
    let owner = context_as(store.as_ref(), "relations-former-owner", 3).await?;
    let all = context_as(store.as_ref(), "relations-all", 4).await?;
    let status = context_as(store.as_ref(), "relations-status", 5).await?;
    let muted = context_as(store.as_ref(), "relations-muted", 6).await?;
    let waiter = context_as(store.as_ref(), "relations-waiter", 7).await?;
    let canonical_owner = context_as(store.as_ref(), "relations-canonical-owner", 8).await?;
    let inactive = context_as(store.as_ref(), "relations-inactive-subscriber", 9).await?;
    let same_board_nonmember =
        context_as(store.as_ref(), "relations-same-board-nonmember", 10).await?;
    let owner_id = agent_id(&owner)?;
    let all_id = agent_id(&all)?;
    let status_subscriber_id = agent_id(&status)?;
    let muted_id = agent_id(&muted)?;
    let waiter_id = agent_id(&waiter)?;
    let canonical_owner_id = agent_id(&canonical_owner)?;
    let inactive_id = agent_id(&inactive)?;
    let same_board_nonmember_id = agent_id(&same_board_nonmember)?;
    for member in [
        &owner,
        &all,
        &status,
        &muted,
        &waiter,
        &canonical_owner,
        &inactive,
    ] {
        store.join_board(member, board.board.id).await?;
    }
    let duplicate = make_item(&store, board.board.id, None, "Duplicate work", 9)
        .await?
        .item;
    let canonical = make_item(&store, board.board.id, None, "Canonical work", 10)
        .await?
        .item;
    store
        .set_owner(
            &actor,
            duplicate.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .set_owner(
            &actor,
            canonical.id,
            SetOwner {
                owner: Some(canonical_owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    for (ctx, level) in [
        (&all, SubscriptionLevel::All),
        (&status, SubscriptionLevel::Status),
        (&muted, SubscriptionLevel::None),
        (&canonical_owner, SubscriptionLevel::None),
        (&inactive, SubscriptionLevel::All),
        (&same_board_nonmember, SubscriptionLevel::All),
    ] {
        store
            .add_subscribers(
                &actor,
                duplicate.id,
                vec![agent_id(ctx)?],
                Some(level),
                Precondition::default(),
            )
            .await?;
    }
    store
        .leave_board(&same_board_nonmember, board.board.id)
        .await?;
    // An existing canonical subscription keeps its level even when the
    // duplicate's corresponding level is higher.
    store
        .add_subscribers(
            &actor,
            canonical.id,
            vec![all_id],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    store
        .set_waiting(
            &actor,
            duplicate.id,
            SetWaiting {
                agent: waiter_id,
                question: WaitingQuestion::parse("Please check this task")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    for recipient in [&owner, &all, &status, &muted, &waiter, &canonical_owner] {
        store.mark_read(recipient, None).await?;
    }
    store
        .disable_agent(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now: actor.now,
                idempotency: None,
                surface: None,
            },
            inactive_id,
        )
        .await?;

    let marked = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let statuses = store
        .list_statuses(board.board.id, ItemKind::Task)
        .await?
        .value;
    let role = statuses
        .iter()
        .find(|candidate| candidate.role == Some(StatusRole::Duplicate))
        .cloned()
        .ok_or_else(|| StoreError::Internal("mark did not seed Duplicate role".into()))?;
    assert_eq!(
        usize::try_from(role.position).ok(),
        Some(statuses.len() - 1)
    );
    assert_eq!(marked.value.item.status_id, role.id);
    assert_eq!(
        marked.value.item.status_category,
        Some(StatusCategory::Done)
    );
    assert_eq!(marked.value.item.owner, None);
    assert_eq!(marked.value.item.claimed_at, None);
    assert_eq!(marked.value.item.owner_active_at, None);
    assert_eq!(marked.value.item.waiting_on, None);
    assert_eq!(
        marked.value.item.duplicate_of.map(|of| of.id),
        Some(canonical.id)
    );
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::StatusCreated { status } if status.id == role.id && status.role == Some(StatusRole::Duplicate)
    )));
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased {
            item,
            previous_owner,
            reason: Some(HandOffReason::MarkedDuplicate),
            changes: Some(changes),
            ..
        } if item.id == duplicate.id
            && previous_owner.id == owner_id
            && changes.iter().any(|change| matches!(change, ItemChange::Status { from, to } if from.id == duplicate.status_id && to.id == role.id))
            && changes.iter().any(|change| matches!(change, ItemChange::Owner { from: Some(from), to: None } if from.id == owner_id))
            && changes.iter().any(|change| matches!(change, ItemChange::WaitingOn { from: Some(_), to: None, .. }))
            && changes.iter().any(|change| matches!(change, ItemChange::Relations { added, .. } if added.iter().any(|relation| relation.kind == RelationKind::Duplicates && relation.item.id == canonical.id)))
    )));
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged {
            item_id,
            reason: RelationChangeReason::Marked,
            derived: false,
            added,
            ..
        } if *item_id == canonical.id && added.iter().any(|relation| relation.kind == RelationKind::DuplicatedBy && relation.item.id == duplicate.id)
    )));
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::SubscribersChanged { item, added, .. }
            if item.id == canonical.id
                && added.iter().any(|agent| agent.id == owner_id)
                && added.iter().any(|agent| agent.id == status_subscriber_id)
                && added.iter().any(|agent| agent.id == muted_id)
    )));
    let canonical_detail = store.get_item(canonical.id).await?.value;
    assert_eq!(canonical_detail.relations.duplicates.len(), 1);
    assert_eq!(canonical_detail.relations.duplicates[0].id, duplicate.id);
    assert!(
        marked
            .value
            .subscribed
            .iter()
            .any(|agent| agent.id == owner_id)
    );
    assert!(
        marked
            .value
            .subscribed
            .iter()
            .any(|agent| agent.id == status_subscriber_id)
    );
    assert!(
        marked
            .value
            .subscribed
            .iter()
            .any(|agent| agent.id == muted_id)
    );
    assert!(
        !marked
            .value
            .subscribed
            .iter()
            .any(|agent| agent.id == all_id)
    );
    assert!(
        !marked
            .value
            .subscribed
            .iter()
            .any(|agent| agent.id == canonical_owner_id)
    );
    assert!(
        !marked
            .value
            .not_subscribed
            .iter()
            .any(|entry| entry.agent.id == canonical_owner_id)
    );
    assert!(marked.value.not_subscribed.iter().any(|entry| {
        entry.agent.id == inactive_id
            && entry.reason == board_core::RelationSubscriberReason::Inactive
    }));
    assert!(marked.value.not_subscribed.iter().any(|entry| {
        entry.agent.id == same_board_nonmember_id
            && entry.reason == board_core::RelationSubscriberReason::NotAMember
    }));
    assert!(
        !store
            .list_members(board.board.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|member| member.agent.id == same_board_nonmember_id)
    );
    let canonical_subscriptions = store.get_item(canonical.id).await?.value.subscribers;
    assert_eq!(
        canonical_subscriptions
            .iter()
            .find(|subscription| subscription.agent.id == all_id)
            .map(|subscription| subscription.level),
        Some(SubscriptionLevel::None)
    );
    assert!(
        !canonical_subscriptions
            .iter()
            .any(|subscription| subscription.agent.id == canonical_owner_id)
    );
    assert!(canonical_subscriptions.iter().any(|subscription| {
        subscription.agent.id == owner_id && subscription.level == SubscriptionLevel::Status
    }));

    assert_eq!(
        unread_count(store.as_ref(), owner_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), all_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), status_subscriber_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), muted_id, Topic::Duplicate).await?,
        0
    );
    assert_eq!(
        unread_count(store.as_ref(), waiter_id, Topic::WaitingOn).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), canonical_owner_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), agent_id(&actor)?, Topic::Duplicate).await?,
        0
    );
    let owner_notice = store
        .list_inbox(
            owner_id,
            InboxFilter {
                topic: Some(Topic::Duplicate),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        owner_notice.items[0].body.as_str(),
        "relations-mark#1 Duplicate work was marked as a duplicate of relations-mark#2 Canonical work."
    );
    let canonical_owner_notice = store
        .list_inbox(
            canonical_owner_id,
            InboxFilter {
                topic: Some(Topic::Duplicate),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        canonical_owner_notice.items[0].body.as_str(),
        "relations-mark#1 Duplicate work is now a duplicate of your relations-mark#2 Canonical work."
    );
    let wait_clear_notice = store
        .list_inbox(
            waiter_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        wait_clear_notice.items[0]
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some("relations-mark#1 Duplicate work: No longer waiting on you")
    );
    assert_eq!(
        wait_clear_notice.items[0].body.as_str(),
        "@board-store-conformance cleared the wait for @relations-waiter."
    );

    let duplicate_again = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(!duplicate_again.replayed);
    assert_eq!(duplicate_again.events.len(), 0);

    for recipient in [&owner, &all, &status, &muted, &canonical_owner] {
        store.mark_read(recipient, None).await?;
    }
    // A newly assigned owner makes a repeated mark a real transition instead
    // of a no-op; that claim is released as part of the compound event.
    store
        .set_owner(
            &actor,
            duplicate.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let remarked = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_ne!(remarked.events.len(), 0);
    assert!(remarked.value.item.owner.is_none());
    assert!(remarked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased {
            reason: Some(HandOffReason::MarkedDuplicate),
            previous_owner,
            ..
        } if previous_owner.id == owner_id
    )));
    assert_eq!(
        unread_count(store.as_ref(), owner_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), all_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), status_subscriber_id, Topic::Duplicate).await?,
        1
    );
    assert_eq!(
        unread_count(store.as_ref(), muted_id, Topic::Duplicate).await?,
        0
    );
    assert_eq!(
        unread_count(store.as_ref(), canonical_owner_id, Topic::Duplicate).await?,
        1
    );

    let actor_id = agent_id(&actor)?;
    let reopened = store
        .move_item(
            &actor,
            duplicate.id,
            MoveTo {
                status: status_id(&board, StatusCategory::Backlog)?,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        reopened
            .value
            .cleared_relation
            .as_ref()
            .map(|cleared| cleared.canonical.id),
        Some(canonical.id)
    );
    assert!(
        matches!(reopened.events.iter().find(|event| matches!(event.body, EventBody::ItemMoved { .. })).map(|event| &event.body), Some(EventBody::ItemMoved { cleared_relation: Some(cleared), .. }) if cleared.canonical.id == canonical.id)
    );
    assert!(reopened.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged { item_id, reason: RelationChangeReason::Reopened, derived: true, .. }
            if *item_id == canonical.id
    )));
    assert!(
        store
            .get_item(duplicate.id)
            .await?
            .value
            .card
            .duplicate_of
            .is_none()
    );
    assert_eq!(
        store
            .get_item(canonical.id)
            .await?
            .value
            .relations
            .duplicates
            .len(),
        0
    );

    let claim_duplicate = make_item(&store, board.board.id, None, "Claim reopen", 12)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            claim_duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let claimed = store
        .claim_item(
            &actor,
            claim_duplicate.id,
            ClaimItem {
                owner: actor_id,
                to_status: Some(status_id(&board, StatusCategory::Active)?),
                message: None,
                steal: false,
                reopen: true,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        claimed
            .value
            .cleared_relation
            .as_ref()
            .map(|cleared| cleared.canonical.id),
        Some(canonical.id)
    );
    assert!(claimed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemClaimed { cleared_relation: Some(cleared), .. }
            if cleared.canonical.id == canonical.id
    )));

    let release_duplicate = make_item(&store, board.board.id, None, "Release reopen", 13)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            release_duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store
        .set_owner(
            &actor,
            release_duplicate.id,
            SetOwner {
                owner: Some(actor_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let released = store
        .release_item(
            &actor,
            release_duplicate.id,
            ReleaseItem {
                to_status: Some(status_id(&board, StatusCategory::Backlog)?),
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        released
            .value
            .cleared_relation
            .as_ref()
            .map(|cleared| cleared.canonical.id),
        Some(canonical.id)
    );
    assert!(released.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased { cleared_relation: Some(cleared), .. }
            if cleared.canonical.id == canonical.id
    )));

    // A done-to-done move keeps the relation. Reclassifying that ordinary
    // done status out of the done category clears it.
    let second_duplicate = make_item(&store, board.board.id, None, "Reclassification", 11)
        .await?
        .item;
    let second_mark = store
        .mark_duplicate(
            &actor,
            second_duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(second_mark.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemMoved {
            item,
            reason: board_core::MoveReason::MarkedDuplicate,
            changes: Some(changes),
            ..
        } if item.id == second_duplicate.id
            && changes.iter().any(|change| matches!(change, ItemChange::Relations { added, .. } if added.iter().any(|relation| relation.kind == RelationKind::Duplicates && relation.item.id == canonical.id)))
    )));
    let ordinary_done = status_id(&board, StatusCategory::Done)?;
    store
        .move_item(
            &actor,
            second_duplicate.id,
            MoveTo {
                status: ordinary_done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .get_item(second_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of
            .map(|of| of.id),
        Some(canonical.id)
    );
    let reclassified = store
        .update_status(
            &actor,
            ordinary_done,
            StatusPatch {
                category: Some(StatusCategory::Active),
                ..StatusPatch::default()
            },
        )
        .await?;
    assert!(reclassified.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged {
            item_id,
            reason: RelationChangeReason::Reopened,
            derived: true,
            ..
        } if *item_id == canonical.id
    )));
    assert!(
        store
            .get_item(second_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of
            .is_none()
    );

    let cap_board = make_board(&store, "relations-subscriber-cap", 14).await?;
    let cap_duplicate = make_item(&store, cap_board.board.id, None, "cap duplicate", 15)
        .await?
        .item;
    let cap_canonical = make_item(&store, cap_board.board.id, None, "cap canonical", 16)
        .await?
        .item;
    let mut existing_ids = Vec::new();
    for index in 0..63 {
        let member = context_as(
            store.as_ref(),
            &format!("relations-cap-existing-{index}"),
            17 + index,
        )
        .await?;
        store.join_board(&member, cap_board.board.id).await?;
        existing_ids.push(agent_id(&member)?);
    }
    store
        .add_subscribers(
            &actor,
            cap_canonical.id,
            existing_ids,
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let cap_owner = context_as(store.as_ref(), "relations-cap-owner", 81).await?;
    store.join_board(&cap_owner, cap_board.board.id).await?;
    let cap_owner_id = agent_id(&cap_owner)?;
    store
        .set_owner(
            &actor,
            cap_duplicate.id,
            SetOwner {
                owner: Some(cap_owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let mut duplicate_subscriber_ids = Vec::new();
    for index in 0..64 {
        let subscriber = context_as(
            store.as_ref(),
            &format!("relations-cap-subscriber-{index}"),
            82 + index,
        )
        .await?;
        store.join_board(&subscriber, cap_board.board.id).await?;
        duplicate_subscriber_ids.push(agent_id(&subscriber)?);
    }
    store
        .add_subscribers(
            &actor,
            cap_duplicate.id,
            duplicate_subscriber_ids,
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let cap_mark = store
        .mark_duplicate(
            &actor,
            cap_duplicate.id,
            cap_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(
        cap_mark
            .value
            .subscribed
            .iter()
            .map(|agent| agent.id)
            .collect::<Vec<_>>(),
        [cap_owner_id]
    );
    assert_eq!(cap_mark.value.not_subscribed.len(), 64);
    assert!(
        cap_mark
            .value
            .not_subscribed
            .iter()
            .all(|entry| entry.reason == board_core::RelationSubscriberReason::Limit)
    );
    assert_eq!(
        cap_mark.value.subscribed.len() + cap_mark.value.not_subscribed.len(),
        65
    );
    Ok(())
}

/// Exercises the entry guard, status role adoption/suffixing and protection.
#[doc(hidden)]
pub async fn duplicate_status_role_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 20).await?;
    let member_board = make_board(&store, "relations-status-role-member", 20).await?;
    let member = context_as(store.as_ref(), "relations-status-role-member-agent", 20).await?;
    store.join_board(&member, member_board.board.id).await?;
    let member_duplicate = make_item(
        &store,
        member_board.board.id,
        None,
        "member first duplicate",
        20,
    )
    .await?
    .item;
    let member_canonical = make_item(
        &store,
        member_board.board.id,
        None,
        "member first canonical",
        20,
    )
    .await?
    .item;
    let member_mark = store
        .mark_duplicate(
            &member,
            member_duplicate.id,
            member_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(member_mark.events.iter().any(|event| matches!(
        &event.body,
        EventBody::StatusCreated { status }
            if status.role == Some(StatusRole::Duplicate)
    )));

    let board = make_board(&store, "relations-status-role", 21).await?;
    let duplicate = make_item(&store, board.board.id, None, "first mark", 22)
        .await?
        .item;
    let canonical = make_item(&store, board.board.id, None, "canonical", 23)
        .await?
        .item;
    let backlog = status_id(&board, StatusCategory::Backlog)?;
    let ordinary_done = status_id(&board, StatusCategory::Done)?;
    let adopted = store
        .create_status(
            &actor,
            board.board.id,
            ItemKind::Task,
            NewStatus {
                name: "Duplicate".parse()?,
                category: StatusCategory::Done,
                color: None,
            },
            None,
        )
        .await?
        .value;
    assert_ne!(adopted.id, ordinary_done);
    let marked = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let adopted_role = store
        .list_statuses(board.board.id, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
        .ok_or_else(|| StoreError::Internal("existing Duplicate status was not adopted".into()))?;
    assert_eq!(adopted_role.id, adopted.id);
    assert_eq!(adopted_role.position, adopted.position);
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::StatusUpdated { status } if status.id == adopted.id && status.role == Some(StatusRole::Duplicate)
    )));
    assert!(
        !marked
            .events
            .iter()
            .any(|event| matches!(event.body, EventBody::StatusCreated { .. }))
    );
    assert!(matches!(
        store.delete_status(&actor, adopted_role.id, None).await,
        Err(StoreError::Conflict(ConflictReason::DuplicateStatus))
    ));
    assert!(matches!(
        store
            .update_status(
                &actor,
                adopted_role.id,
                StatusPatch {
                    category: Some(StatusCategory::Active),
                    ..StatusPatch::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::DuplicateStatus))
    ));

    let actor_id = agent_id(&actor)?;
    let claim_target = make_item(&store, board.board.id, None, "claim guard", 25)
        .await?
        .item;
    assert!(matches!(
        store
            .claim_item(
                &actor,
                claim_target.id,
                ClaimItem {
                    owner: actor_id,
                    to_status: Some(adopted_role.id),
                    message: None,
                    steal: false,
                    reopen: false,
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status })) if status == adopted_role.id
    ));

    let release_target = make_item(&store, board.board.id, None, "release guard", 26)
        .await?
        .item;
    store
        .set_owner(
            &actor,
            release_target.id,
            SetOwner {
                owner: Some(actor_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .release_item(
                &actor,
                release_target.id,
                ReleaseItem {
                    to_status: Some(adopted_role.id),
                    ..ReleaseItem::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status })) if status == adopted_role.id
    ));

    let move_source = store
        .create_status(
            &actor,
            board.board.id,
            ItemKind::Task,
            NewStatus {
                name: "Move into Duplicate".parse()?,
                category: StatusCategory::Backlog,
                color: None,
            },
            None,
        )
        .await?
        .value;
    store
        .create_item(
            &actor,
            item_input(
                board.board.id,
                Some(move_source.id),
                "delete status guard",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?;
    assert!(matches!(
        store
            .delete_status(&actor, move_source.id, Some(adopted_role.id))
            .await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status })) if status == adopted_role.id
    ));

    let existing_duplicate = make_item(&store, board.board.id, None, "role exception", 27)
        .await?
        .item;
    let canonical = make_item(&store, board.board.id, None, "role exception canonical", 28)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            existing_duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let ordinary_done = status_id(&board, StatusCategory::Done)?;
    store
        .move_item(
            &actor,
            existing_duplicate.id,
            MoveTo {
                status: ordinary_done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    store
        .move_item(
            &actor,
            existing_duplicate.id,
            MoveTo {
                status: adopted_role.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .get_item(existing_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of
            .map(|of| of.id),
        Some(canonical.id)
    );

    let guarded = make_item(&store, board.board.id, None, "guarded move", 24)
        .await?
        .item;
    assert!(matches!(
        store
            .move_item(
                &actor,
                guarded.id,
                MoveTo { status: adopted_role.id, position: Position::Bottom },
                None,
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status })) if status == adopted_role.id
    ));
    let explicit_role_item = item_input(
        board.board.id,
        Some(adopted_role.id),
        "explicit role entry",
        Position::Bottom,
        None,
        None,
    )?;
    assert!(matches!(
        store.create_item(&actor, explicit_role_item, None).await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status })) if status == adopted_role.id
    ));
    assert_eq!(
        store
            .create_item(
                &actor,
                item_input(
                    board.board.id,
                    None,
                    "default skips role",
                    Position::Bottom,
                    None,
                    None
                )?,
                None,
            )
            .await?
            .value
            .item
            .status_id,
        backlog
    );

    // A non-Done name collision uses the first free closed-name suffix.
    let suffix_board = make_board(&store, "relations-status-suffix", 29).await?;
    for name in ["Duplicate", "Duplicate (closed)"] {
        store
            .create_status(
                &actor,
                suffix_board.board.id,
                ItemKind::Task,
                NewStatus {
                    name: name.parse()?,
                    category: StatusCategory::Active,
                    color: None,
                },
                None,
            )
            .await?;
    }
    let suffix_duplicate = make_item(&store, suffix_board.board.id, None, "suffix duplicate", 30)
        .await?
        .item;
    let suffix_canonical = make_item(&store, suffix_board.board.id, None, "suffix canonical", 31)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            suffix_duplicate.id,
            suffix_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let suffix_role = store
        .list_statuses(suffix_board.board.id, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
        .ok_or_else(|| StoreError::Internal("suffix role was not seeded".into()))?;
    assert_eq!(suffix_role.name.as_str(), "Duplicate (closed) 2");

    // A board whose only status is a done one named Duplicate keeps it
    // ordinary (the role gets a suffixed name), so tasks can still be
    // created; and the last ordinary status cannot be deleted while the role
    // status remains.
    let sole_board = store
        .create_board(
            &actor,
            super::board_input(
                "relations-status-sole",
                Some(vec![NewStatus {
                    name: "Duplicate".parse()?,
                    category: StatusCategory::Done,
                    color: None,
                }]),
            )?,
        )
        .await?
        .value;
    let sole_status = status_id(&sole_board, StatusCategory::Done)?;
    let sole_duplicate = make_item(&store, sole_board.board.id, None, "sole duplicate", 30)
        .await?
        .item;
    let sole_canonical = make_item(&store, sole_board.board.id, None, "sole canonical", 31)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            sole_duplicate.id,
            sole_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let sole_statuses = store
        .list_statuses(sole_board.board.id, ItemKind::Task)
        .await?
        .value;
    let sole_kept = sole_statuses
        .iter()
        .find(|status| status.id == sole_status)
        .ok_or_else(|| StoreError::Internal("the sole status was removed".into()))?;
    assert_eq!(sole_kept.role, None);
    let sole_role = sole_statuses
        .iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
        .ok_or_else(|| StoreError::Internal("sole board role was not seeded".into()))?;
    assert_ne!(sole_role.id, sole_status);
    assert_eq!(sole_role.name.as_str(), "Duplicate (closed)");
    assert_eq!(
        make_item(&store, sole_board.board.id, None, "after the mark", 31)
            .await?
            .item
            .status_id,
        sole_status
    );
    assert!(matches!(
        store.delete_status(&actor, sole_status, None).await,
        Err(StoreError::Conflict(ConflictReason::LastStatus))
    ));

    // The system role is additional to the 32 ordinary task columns.
    let full_board = make_board(&store, "relations-status-cap", 32).await?;
    for index in 0..26 {
        store
            .create_status(
                &actor,
                full_board.board.id,
                ItemKind::Task,
                NewStatus {
                    name: format!("Stage {index}").parse()?,
                    category: StatusCategory::Backlog,
                    color: None,
                },
                None,
            )
            .await?;
    }
    assert_eq!(
        store
            .list_statuses(full_board.board.id, ItemKind::Task)
            .await?
            .value
            .len(),
        32
    );
    let full_duplicate = make_item(&store, full_board.board.id, None, "full duplicate", 33)
        .await?
        .item;
    let full_canonical = make_item(&store, full_board.board.id, None, "full canonical", 34)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            full_duplicate.id,
            full_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let full_statuses = store
        .list_statuses(full_board.board.id, ItemKind::Task)
        .await?
        .value;
    assert_eq!(full_statuses.len(), 33);
    assert_eq!(
        full_statuses
            .iter()
            .filter(|status| status.role != Some(StatusRole::Duplicate))
            .count(),
        32
    );
    assert!(matches!(
        store
            .create_status(
                &actor,
                full_board.board.id,
                ItemKind::Task,
                NewStatus {
                    name: "Stage overflow".parse()?,
                    category: StatusCategory::Backlog,
                    color: None,
                },
                None,
            )
            .await,
        Err(StoreError::Invalid(_))
    ));

    // A failed first mark does not seed a role; when marking wins a name
    // race, a later explicit status creation cannot add a second role.
    let first_mark_board = make_board(&store, "relations-status-mark-first", 35).await?;
    let first_duplicate = make_item(&store, first_mark_board.board.id, None, "mark first", 36)
        .await?
        .item;
    let first_canonical = make_item(
        &store,
        first_mark_board.board.id,
        None,
        "mark canonical",
        37,
    )
    .await?
    .item;
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                first_duplicate.id,
                first_duplicate.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(
        store
            .list_statuses(first_mark_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .all(|status| status.role.is_none())
    );
    store
        .mark_duplicate(
            &actor,
            first_duplicate.id,
            first_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let after_mark = store.head().await?;
    assert!(matches!(
        store
            .create_status(
                &actor,
                first_mark_board.board.id,
                ItemKind::Task,
                NewStatus {
                    name: "Duplicate".parse()?,
                    category: StatusCategory::Done,
                    color: None,
                },
                None,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    assert_eq!(store.head().await?, after_mark);
    assert_eq!(
        store
            .list_statuses(first_mark_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .filter(|status| status.role == Some(StatusRole::Duplicate))
            .count(),
        1
    );

    let deletion_board = make_board(&store, "relations-status-delete-reopen", 38).await?;
    let deletion_duplicate = make_item(
        &store,
        deletion_board.board.id,
        None,
        "status-delete duplicate",
        39,
    )
    .await?
    .item;
    let deletion_canonical = make_item(
        &store,
        deletion_board.board.id,
        None,
        "status-delete canonical",
        40,
    )
    .await?
    .item;
    store
        .mark_duplicate(
            &actor,
            deletion_duplicate.id,
            deletion_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let role_status = store
        .list_statuses(deletion_board.board.id, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
        .ok_or_else(|| StoreError::Internal("delete reopen role missing".into()))?;
    let ordinary_done = status_id(&deletion_board, StatusCategory::Done)?;
    store
        .move_item(
            &actor,
            deletion_duplicate.id,
            MoveTo {
                status: ordinary_done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let deleted = store
        .delete_status(
            &actor,
            ordinary_done,
            Some(status_id(&deletion_board, StatusCategory::Backlog)?),
        )
        .await?;
    assert!(deleted.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemMoved {
            item,
            reason: board_core::MoveReason::StatusDeleted,
            cleared_relation: Some(cleared),
            ..
        } if item.id == deletion_duplicate.id && cleared.canonical.id == deletion_canonical.id
    )));
    assert!(
        store
            .get_item(deletion_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of
            .is_none()
    );
    assert!(
        store
            .list_statuses(deletion_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .any(|status| status.id == role_status.id)
    );
    Ok(())
}

/// Relation rows are symmetric and idempotent; membership and task-only rules
/// apply to both boards.
#[doc(hidden)]
pub async fn related_items_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 30).await?;
    let board = make_board(&store, "related-items", 31).await?;
    let other_owner = context_as(store.as_ref(), "related-items-other-owner", 32).await?;
    let other = store
        .create_board(
            &other_owner,
            NewBoard {
                slug: "related-items-other".parse()?,
                name: "related-items-other".into(),
                description: String::new(),
                task_statuses: None,
                project_statuses: None,
                instructions: board_core::Instructions::empty(),
            },
        )
        .await?
        .value;
    let a = make_item(&store, board.board.id, None, "related A", 33)
        .await?
        .item;
    let mut project_input = item_input(
        board.board.id,
        None,
        "project cannot be related",
        Position::Bottom,
        None,
        None,
    )?;
    project_input.kind = ItemKind::Project;
    let project = store
        .create_item(&actor, project_input, None)
        .await?
        .value
        .item;
    assert!(matches!(
        store.relate_items(&actor, project.id, a.id).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store.unrelate_items(&actor, a.id, project.id).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store.relate_items(&actor, a.id, project.id).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                project.id,
                a.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                a.id,
                project.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    let b = store
        .create_item(
            &other_owner,
            item_input(
                other.board.id,
                None,
                "related B",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    assert!(matches!(
        store.relate_items(&actor, a.id, b.id).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied })) if denied == other.board.id
    ));
    store.join_board(&actor, other.board.id).await?;
    assert!(
        store
            .list_members(other.board.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|member| Some(member.agent.id) == actor.actor.id())
    );
    let first = store.relate_items(&actor, a.id, b.id).await?;
    assert_eq!(first.events.len(), 2);
    assert_eq!(first.value.kind, RelationRecordKind::Related);
    assert!(first.value.a.to_string() < first.value.b.to_string());
    let reverse = store.relate_items(&actor, b.id, a.id).await?;
    assert_eq!(reverse.events.len(), 0);
    assert_eq!(reverse.value, first.value);
    assert_eq!(
        store.get_item(a.id).await?.value.relations.related[0].id,
        b.id
    );
    assert_eq!(
        store.get_item(b.id).await?.value.relations.related[0].id,
        a.id
    );
    assert!(matches!(
        store.relate_items(&actor, a.id, a.id).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.unrelate_items(&actor, a.id, b.id).await?.value, None);
    assert_eq!(store.get_item(a.id).await?.value.relations.related.len(), 0);
    assert_eq!(
        store.unrelate_items(&actor, a.id, b.id).await?.events.len(),
        0
    );
    let missing = make_item(&store, board.board.id, None, "not related", 35)
        .await?
        .item;
    assert_eq!(
        store.unrelate_items(&actor, a.id, missing.id).await?.value,
        None
    );
    assert!(matches!(
        store
            .activity(
                ActivityQuery {
                    scope: ActivityScope::Item(a.id),
                    kinds: vec![ActivityKind::Relations],
                    since: None,
                },
                PageRequest::first(),
            )
            .await?
            .items
            .iter()
            .find(|event| matches!(
                event.body,
                EventBody::RelationsChanged {
                    reason: RelationChangeReason::Related,
                    ..
                }
            ))
            .map(|event| &event.body),
        Some(EventBody::RelationsChanged { .. })
    ));
    Ok(())
}

/// Dependency repoints are calculated after the duplicate closes and retain
/// real add/remove deltas and the durable transfer record.
#[doc(hidden)]
pub async fn duplicate_dependency_repoint_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 40).await?;
    let board = make_board(&store, "duplicate-dependencies", 41).await?;
    let duplicate = make_item(&store, board.board.id, None, "duplicate blocker", 42)
        .await?
        .item;
    let canonical = make_item(&store, board.board.id, None, "open canonical", 43)
        .await?
        .item;
    let mut dependent_input = item_input(
        board.board.id,
        None,
        "dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input
        .dependencies
        .push(super::task_id(duplicate.id)?);
    let dependent = store
        .create_item(&actor, dependent_input, None)
        .await?
        .value
        .item;
    assert_eq!(dependent.open_deps, Some(1));
    let reblocked_subscriber =
        context_as(store.as_ref(), "dependency-reblocked-subscriber", 47).await?;
    store
        .join_board(&reblocked_subscriber, board.board.id)
        .await?;
    let reblocked_subscriber_id = agent_id(&reblocked_subscriber)?;
    store
        .add_subscribers(
            &actor,
            dependent.id,
            vec![reblocked_subscriber_id],
            Some(SubscriptionLevel::Status),
            Precondition::default(),
        )
        .await?;
    store.mark_read(&reblocked_subscriber, None).await?;
    let marked = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(marked.value.repointed.len(), 1);
    assert_eq!(marked.value.repointed[0].id, dependent.id);
    let detail = store.get_item(dependent.id).await?.value;
    assert_eq!(detail.dependencies.len(), 1);
    assert_eq!(detail.dependencies[0].id, super::task_id(canonical.id)?);
    assert_eq!(detail.card.open_deps, Some(1));
    assert_eq!(detail.card.dep_count, Some(1));
    assert_eq!(
        unread_count(store.as_ref(), reblocked_subscriber_id, Topic::DepsCleared).await?,
        0,
        "the open canonical keeps the dependent blocked after the complete mark"
    );
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == dependent.id
                && fields.contains(&"dependencies".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.len() == 1 && added[0].id == canonical.id
                            && removed.len() == 1 && removed[0].id == duplicate.id))
    )));
    assert!(marked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemMoved {
            item,
            changes: Some(changes),
            ..
        } if item.id == duplicate.id
            && changes.iter().any(|change| matches!(change,
                ItemChange::Relations { repointed, .. }
                    if repointed.len() == 1 && repointed[0].id == dependent.id))
    )));
    // The same canonical can be marked again when a new dependency has
    // appeared; its transfer history accumulates until reopening.
    let mut second_dependent_input = item_input(
        board.board.id,
        None,
        "second dependent",
        Position::Bottom,
        None,
        None,
    )?;
    second_dependent_input
        .dependencies
        .push(super::task_id(duplicate.id)?);
    let second_dependent = store
        .create_item(&actor, second_dependent_input, None)
        .await?
        .value
        .item;
    let remarked = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(remarked.value.repointed.len(), 1);
    assert_eq!(remarked.value.repointed[0].id, second_dependent.id);
    let reopened = store
        .move_item(
            &actor,
            duplicate.id,
            MoveTo {
                status: status_id(&board, StatusCategory::Backlog)?,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let cleared = reopened
        .value
        .cleared_relation
        .ok_or_else(|| StoreError::Internal("missing cleared transfer record".into()))?;
    assert_eq!(cleared.canonical.id, canonical.id);
    assert_eq!(cleared.repointed.len(), 2);
    assert!(cleared
        .repointed
        .iter()
        .any(|transfer| transfer.dependent.id == dependent.id && transfer.to.id == canonical.id));
    assert!(cleared.repointed.iter().any(|transfer| {
        transfer.dependent.id == second_dependent.id && transfer.to.id == canonical.id
    }));

    // A dependent already pointing at the canonical loses only the duplicate
    // edge; a cycle candidate remains on the duplicate with no false add.
    let duplicate2 = make_item(&store, board.board.id, None, "dedupe blocker", 44)
        .await?
        .item;
    let canonical2 = make_item(&store, board.board.id, None, "dedupe canonical", 45)
        .await?
        .item;
    let mut dedupe_input = item_input(
        board.board.id,
        None,
        "dedupe dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dedupe_input.dependencies.extend([
        super::task_id(duplicate2.id)?,
        super::task_id(canonical2.id)?,
    ]);
    let dedupe = store
        .create_item(&actor, dedupe_input, None)
        .await?
        .value
        .item;
    let dedupe_result = store
        .mark_duplicate(
            &actor,
            duplicate2.id,
            canonical2.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(dedupe_result.value.repointed.len(), 0);
    assert_eq!(store.get_item(dedupe.id).await?.value.dependencies.len(), 1);
    assert!(dedupe_result.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == dedupe.id && fields.contains(&"dependencies".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty() && removed.len() == 1 && removed[0].id == duplicate2.id))
    )));

    let duplicate3 = make_item(&store, board.board.id, None, "cycle duplicate", 46)
        .await?
        .item;
    let mut cycle_input = item_input(
        board.board.id,
        None,
        "cycle dependent",
        Position::Bottom,
        None,
        None,
    )?;
    cycle_input
        .dependencies
        .push(super::task_id(duplicate3.id)?);
    let cycle_dependent = store
        .create_item(&actor, cycle_input, None)
        .await?
        .value
        .item;
    let mut canonical_input = item_input(
        board.board.id,
        None,
        "canonical depends on dependent",
        Position::Bottom,
        None,
        None,
    )?;
    canonical_input
        .dependencies
        .push(super::task_id(cycle_dependent.id)?);
    let canonical3 = store
        .create_item(&actor, canonical_input, None)
        .await?
        .value
        .item;
    let cycle = store
        .mark_duplicate(
            &actor,
            duplicate3.id,
            canonical3.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(cycle.value.repointed.len(), 0);
    assert_eq!(cycle.value.not_repointed.len(), 1);
    assert_eq!(cycle.value.not_repointed[0].item.id, cycle_dependent.id);
    assert_eq!(
        cycle.value.not_repointed[0].reason,
        board_core::RepointReason::Cycle
    );
    assert_eq!(
        store.get_item(cycle_dependent.id).await?.value.dependencies[0].id,
        super::task_id(duplicate3.id)?
    );
    assert!(!cycle.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, changes: Some(changes), .. }
            if item.id == cycle_dependent.id
                && changes.iter().any(|change| matches!(
                    change,
                    ItemChange::Dependencies { added, removed }
                        if !added.is_empty() || !removed.is_empty()
                ))
    )));

    // A canonical that depends on the duplicate is cycle-skipped, but its
    // dependency counter still changes when the duplicate closes. The same
    // canonical also receives the duplicate's subscriber, and the child
    // duplicate is reparented while its dependency moves.
    let stale_duplicate = make_item(&store, board.board.id, None, "stale-save duplicate", 90)
        .await?
        .item;
    let mut dependent_canonical_input = item_input(
        board.board.id,
        None,
        "stale-save canonical",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_canonical_input
        .dependencies
        .push(super::task_id(stale_duplicate.id)?);
    let dependent_canonical = store
        .create_item(&actor, dependent_canonical_input, None)
        .await?
        .value
        .item;
    let mut child_duplicate_input = item_input(
        board.board.id,
        None,
        "stale-save child duplicate",
        Position::Bottom,
        None,
        None,
    )?;
    child_duplicate_input
        .dependencies
        .push(super::task_id(stale_duplicate.id)?);
    let child_duplicate = store
        .create_item(&actor, child_duplicate_input, None)
        .await?
        .value
        .item;
    store
        .mark_duplicate(
            &actor,
            child_duplicate.id,
            stale_duplicate.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store
        .add_subscribers(
            &actor,
            stale_duplicate.id,
            vec![reblocked_subscriber_id],
            Some(SubscriptionLevel::Status),
            Precondition::default(),
        )
        .await?;
    let canonical_before = store.get_item(dependent_canonical.id).await?.value.card;
    let child_before = store.get_item(child_duplicate.id).await?.value.card;
    let compound = store
        .mark_duplicate(
            &actor,
            stale_duplicate.id,
            dependent_canonical.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let canonical_after = store.get_item(dependent_canonical.id).await?.value;
    assert!(
        canonical_after
            .subscribers
            .iter()
            .any(|subscription| subscription.agent.id == reblocked_subscriber_id)
    );
    assert!(compound.events.iter().any(|event| matches!(
        &event.body,
        EventBody::SubscribersChanged { item, added, .. }
            if item.id == dependent_canonical.id
                && item.subscriber_ids.contains(&reblocked_subscriber_id)
                && added.iter().any(|agent| agent.id == reblocked_subscriber_id)
    )));
    let canonical_update_versions = compound
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemUpdated { item, .. } if item.id == dependent_canonical.id => {
                Some(item.version)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        canonical_update_versions,
        [
            canonical_before.version + 1,
            canonical_before.version + 2,
            canonical_before.version + 3,
        ]
    );
    assert_eq!(canonical_after.card.version, canonical_before.version + 3);
    let child_after = store.get_item(child_duplicate.id).await?.value;
    assert_eq!(
        child_after.card.duplicate_of.map(|of| of.id),
        Some(dependent_canonical.id)
    );
    assert_eq!(child_after.card.version, child_before.version + 2);
    let child_update_versions = compound
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemUpdated { item, .. } if item.id == child_duplicate.id => {
                Some(item.version)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(child_update_versions, [child_before.version + 2]);
    // The result's cards are the committed ones, not copies from before the
    // canonical's dependency recount.
    assert_eq!(compound.value.canonical, canonical_after.card);
    assert_eq!(
        compound.value.item,
        store.get_item(stale_duplicate.id).await?.value.card
    );

    // The same without --repoint-deps: the recount of the duplicate's
    // dependents still updates a canonical that depends on it.
    let plain_duplicate = make_item(&store, board.board.id, None, "plain recount duplicate", 47)
        .await?
        .item;
    let mut plain_canonical_input = item_input(
        board.board.id,
        None,
        "plain recount canonical",
        Position::Bottom,
        None,
        None,
    )?;
    plain_canonical_input
        .dependencies
        .push(super::task_id(plain_duplicate.id)?);
    let plain_canonical = store
        .create_item(&actor, plain_canonical_input, None)
        .await?
        .value
        .item;
    let plain = store
        .mark_duplicate(
            &actor,
            plain_duplicate.id,
            plain_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let plain_canonical_after = store.get_item(plain_canonical.id).await?.value.card;
    assert_eq!(plain_canonical_after.open_deps, Some(0));
    assert_eq!(plain.value.canonical, plain_canonical_after);
    assert_eq!(
        plain.value.item,
        store.get_item(plain_duplicate.id).await?.value.card
    );

    let default_duplicate = make_item(&store, board.board.id, None, "default blocker", 48)
        .await?
        .item;
    let mut default_dependent_input = item_input(
        board.board.id,
        None,
        "default dependent",
        Position::Bottom,
        None,
        None,
    )?;
    default_dependent_input
        .dependencies
        .push(super::task_id(default_duplicate.id)?);
    let default_dependent = store
        .create_item(&actor, default_dependent_input, None)
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &actor,
            default_dependent.id,
            vec![reblocked_subscriber_id],
            Some(SubscriptionLevel::Status),
            Precondition::default(),
        )
        .await?;
    store.mark_read(&reblocked_subscriber, None).await?;
    store
        .mark_duplicate(
            &actor,
            default_duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(
        store
            .get_item(default_dependent.id)
            .await?
            .value
            .card
            .open_deps,
        Some(0)
    );
    assert_eq!(
        unread_count(store.as_ref(), reblocked_subscriber_id, Topic::DepsCleared).await?,
        1
    );

    let cross_board = make_board(&store, "duplicate-dependency-cross-board", 49).await?;
    let cross_canonical = make_item(
        &store,
        cross_board.board.id,
        None,
        "cross-board canonical",
        50,
    )
    .await?
    .item;
    let cross_duplicate = make_item(&store, board.board.id, None, "cross-board duplicate", 51)
        .await?
        .item;
    store
        .move_item(
            &actor,
            cross_duplicate.id,
            MoveTo {
                status: status_id(&board, StatusCategory::Done)?,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let mut cross_dependent_input = item_input(
        board.board.id,
        None,
        "cross-board repointed dependent",
        Position::Bottom,
        None,
        None,
    )?;
    cross_dependent_input
        .dependencies
        .push(super::task_id(cross_duplicate.id)?);
    let cross_dependent = store
        .create_item(&actor, cross_dependent_input, None)
        .await?
        .value
        .item;
    let outsider = context_as(store.as_ref(), "duplicate-repoint-outsider", 52).await?;
    let outsider_board = store
        .create_board(
            &outsider,
            super::board_input("duplicate-repoint-outsider", None)?,
        )
        .await?
        .value;
    let mut outsider_dependent_input = item_input(
        outsider_board.board.id,
        None,
        "unjoined dependent",
        Position::Bottom,
        None,
        None,
    )?;
    outsider_dependent_input
        .dependencies
        .push(super::task_id(cross_duplicate.id)?);
    let outsider_dependent = store
        .create_item(&outsider, outsider_dependent_input, None)
        .await?
        .value
        .item;
    let cross_repointed = store
        .mark_duplicate(
            &actor,
            cross_duplicate.id,
            cross_canonical.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(cross_repointed.value.repointed.len(), 1);
    assert_eq!(cross_repointed.value.repointed[0].id, cross_dependent.id);
    assert_eq!(cross_repointed.value.not_repointed.len(), 1);
    assert_eq!(
        cross_repointed.value.not_repointed[0].item.id,
        outsider_dependent.id
    );
    assert_eq!(
        cross_repointed.value.not_repointed[0].reason,
        board_core::RepointReason::NotAMember
    );
    assert!(
        !cross_repointed
            .events
            .iter()
            .any(|event| event.board == Some(outsider_board.board.id))
    );
    let cross_detail = store.get_item(cross_dependent.id).await?.value;
    assert_eq!(cross_detail.dependencies.len(), 1);
    assert_eq!(
        cross_detail.dependencies[0].id,
        super::task_id(cross_canonical.id)?
    );
    assert_eq!(
        cross_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| board.slug.as_str()),
        Some("duplicate-dependency-cross-board")
    );
    let outsider_detail = store.get_item(outsider_dependent.id).await?.value;
    assert_eq!(outsider_detail.dependencies.len(), 1);
    assert_eq!(
        outsider_detail.dependencies[0].id,
        super::task_id(cross_duplicate.id)?
    );

    let cap_board = make_board(&store, "duplicate-dependency-cap", 52).await?;
    let cap_duplicate = make_item(&store, cap_board.board.id, None, "dependency cap", 53)
        .await?
        .item;
    let cap_canonical = make_item(
        &store,
        cap_board.board.id,
        None,
        "dependency cap target",
        54,
    )
    .await?
    .item;
    for index in 0..65 {
        let mut input = item_input(
            cap_board.board.id,
            None,
            &format!("dependent {index}"),
            Position::Bottom,
            None,
            None,
        )?;
        input.dependencies.push(super::task_id(cap_duplicate.id)?);
        store.create_item(&actor, input, None).await?;
    }
    let before_refusal = store.head().await?;
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                cap_duplicate.id,
                cap_canonical.id,
                MarkDuplicate {
                    repoint_deps: true,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::TooManyRelations {
            limit: 64
        }))
    ));
    assert_eq!(store.head().await?, before_refusal);
    assert_eq!(
        store
            .get_item(cap_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of,
        None
    );
    assert!(
        store
            .list_statuses(cap_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .all(|status| status.role.is_none())
    );
    Ok(())
}

/// Permission checks, no-chain rules and concurrent relation writes stay
/// serialized by the store's single writer transaction.
#[doc(hidden)]
pub async fn duplicate_permission_and_races_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 50).await?;
    let board = make_board(&store, "duplicate-races", 51).await?;
    let member = context_as(store.as_ref(), "duplicate-policy-member", 51).await?;
    store.join_board(&member, board.board.id).await?;
    store
        .update_board(
            &actor,
            board.board.id,
            BoardPatch {
                move_policy: Some(board_core::MovePolicy::Owner),
                ..BoardPatch::default()
            },
        )
        .await?;
    let policy_duplicate = make_item(&store, board.board.id, None, "policy duplicate", 51)
        .await?
        .item;
    let policy_canonical = make_item(&store, board.board.id, None, "policy canonical", 51)
        .await?
        .item;
    assert!(matches!(
        store
            .mark_duplicate(
                &member,
                policy_duplicate.id,
                policy_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::OwnerOnly {
            owner: None
        }))
    ));
    let member_id = agent_id(&member)?;
    store
        .set_owner(
            &actor,
            policy_duplicate.id,
            SetOwner {
                owner: Some(member_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .mark_duplicate(
            &member,
            policy_duplicate.id,
            policy_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;

    let source_board = make_board(&store, "duplicate-subscriber-source", 52).await?;
    let canonical_owner = context_as(store.as_ref(), "duplicate-cross-board-owner", 53).await?;
    let canonical_board = store
        .create_board(
            &canonical_owner,
            super::board_input("duplicate-subscriber-target", None)?,
        )
        .await?
        .value;
    let source_duplicate = make_item(&store, source_board.board.id, None, "source duplicate", 54)
        .await?
        .item;
    let target_canonical = store
        .create_item(
            &canonical_owner,
            item_input(
                canonical_board.board.id,
                None,
                "target canonical",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let candidate = context_as(store.as_ref(), "not-canonical-member", 55).await?;
    let candidate_id = agent_id(&candidate)?;
    store
        .add_subscribers(
            &actor,
            source_duplicate.id,
            vec![candidate_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                source_duplicate.id,
                target_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if denied == canonical_board.board.id
    ));
    // The local administrator acting for a nonmember of the canonical's
    // board is refused as that agent.
    let attributed = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: actor
                .actor
                .as_agent()
                .ok_or(StoreError::Unauthorized)?
                .clone(),
        },
        ..actor.clone()
    };
    let unmarked = MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: Precondition::default(),
    };
    assert!(matches!(
        store
            .mark_duplicate(&attributed, source_duplicate.id, target_canonical.id, unmarked)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if denied == canonical_board.board.id
    ));
    store.join_board(&actor, canonical_board.board.id).await?;
    let mark = store
        .mark_duplicate(
            &actor,
            source_duplicate.id,
            target_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(mark.value.not_subscribed.iter().any(|not_subscribed| {
        not_subscribed.agent.id == candidate_id
            && not_subscribed.reason == board_core::RelationSubscriberReason::NotAMember
    }));
    assert!(
        !store
            .list_members(canonical_board.board.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|entry| entry.agent.id == candidate_id)
    );

    let nonmember_owner = context_as(store.as_ref(), "duplicate-non-source-owner", 56).await?;
    let nonmember_board = store
        .create_board(
            &nonmember_owner,
            super::board_input("duplicate-non-source", None)?,
        )
        .await?
        .value;
    let nonmember_duplicate = store
        .create_item(
            &nonmember_owner,
            item_input(
                nonmember_board.board.id,
                None,
                "duplicate outside member board",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                nonmember_duplicate.id,
                target_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if denied == nonmember_board.board.id
    ));

    let x = make_item(&store, board.board.id, None, "X", 52).await?.item;
    let c = make_item(&store, board.board.id, None, "C", 53).await?.item;
    let ctx = actor.clone();
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let first = tokio::spawn(async move {
        b1.wait().await;
        s1.mark_duplicate(
            &ctx,
            x.id,
            c.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let ctx = actor.clone();
    let second = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            c.id,
            x.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let (left, right) =
        tokio::try_join!(first, second).map_err(|error| StoreError::Internal(error.to_string()))?;
    let successes = usize::from(left.is_ok()) + usize::from(right.is_ok());
    assert_eq!(successes, 1);
    let failure = if let Err(error) = left {
        error
    } else {
        right
            .err()
            .ok_or_else(|| StoreError::Internal("race has no loser".into()))?
    };
    assert!(matches!(
        failure,
        StoreError::Conflict(ConflictReason::DuplicateChain { .. })
    ));
    let x_after = store.get_item(x.id).await?.value;
    let c_after = store.get_item(c.id).await?.value;
    assert!(!(x_after.card.duplicate_of.is_some() && c_after.card.duplicate_of.is_some()));

    let x2 = make_item(&store, board.board.id, None, "X to C", 56)
        .await?
        .item;
    let c2 = make_item(&store, board.board.id, None, "C to D", 57)
        .await?
        .item;
    let d2 = make_item(&store, board.board.id, None, "D", 58).await?.item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let x_to_c = tokio::spawn(async move {
        b1.wait().await;
        s1.mark_duplicate(
            &ctx,
            x2.id,
            c2.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let ctx = actor.clone();
    let c_to_d = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            c2.id,
            d2.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let (x_to_c, c_to_d) = tokio::try_join!(x_to_c, c_to_d)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(c_to_d.is_ok());
    assert!(matches!(
        x_to_c,
        Ok(_) | Err(StoreError::Conflict(ConflictReason::DuplicateChain { .. }))
    ));
    assert_eq!(
        store
            .get_item(c2.id)
            .await?
            .value
            .card
            .duplicate_of
            .map(|of| of.id),
        Some(d2.id)
    );
    let x2_parent = store
        .get_item(x2.id)
        .await?
        .value
        .card
        .duplicate_of
        .map(|of| of.id);
    assert!(x2_parent.is_none() || x2_parent == Some(d2.id));

    let a = make_item(&store, board.board.id, None, "relate A", 54)
        .await?
        .item;
    let b = make_item(&store, board.board.id, None, "relate B", 55)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let left = tokio::spawn(async move {
        b1.wait().await;
        s1.relate_items(&ctx, a.id, b.id).await
    });
    let ctx = actor.clone();
    let right = tokio::spawn(async move {
        b2.wait().await;
        s2.relate_items(&ctx, b.id, a.id).await
    });
    let (left, right) =
        tokio::try_join!(left, right).map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(left?.value, right?.value);
    assert_eq!(store.get_item(a.id).await?.value.relations.related.len(), 1);

    let seed_board = make_board(&store, "duplicate-seed-race", 59).await?;
    let seed_a = make_item(&store, seed_board.board.id, None, "seed A", 60)
        .await?
        .item;
    let seed_b = make_item(&store, seed_board.board.id, None, "seed B", 61)
        .await?
        .item;
    let canonical_a = make_item(&store, seed_board.board.id, None, "seed canonical A", 62)
        .await?
        .item;
    let canonical_b = make_item(&store, seed_board.board.id, None, "seed canonical B", 63)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let first = tokio::spawn(async move {
        b1.wait().await;
        s1.mark_duplicate(
            &ctx,
            seed_a.id,
            canonical_a.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let ctx = actor.clone();
    let second = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            seed_b.id,
            canonical_b.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let (first, second) =
        tokio::try_join!(first, second).map_err(|error| StoreError::Internal(error.to_string()))?;
    let first = first?;
    let second = second?;
    assert_eq!(
        first
            .events
            .iter()
            .chain(&second.events)
            .filter(|event| matches!(&event.body, EventBody::StatusCreated { status } if status.role == Some(StatusRole::Duplicate)))
            .count(),
        1
    );
    assert_eq!(
        store
            .list_statuses(seed_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .filter(|status| status.role == Some(StatusRole::Duplicate))
            .count(),
        1
    );

    // Race an ordinary status creation with the first mark. Either the
    // ordinary status is adopted, or the mark wins the name and the later
    // creation receives NameTaken; both serializations leave one role.
    let race_board = make_board(&store, "duplicate-status-name-race", 64).await?;
    let race_duplicate = make_item(&store, race_board.board.id, None, "race duplicate", 65)
        .await?
        .item;
    let race_canonical = make_item(&store, race_board.board.id, None, "race canonical", 66)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let create = tokio::spawn(async move {
        b1.wait().await;
        s1.create_status(
            &ctx,
            race_board.board.id,
            ItemKind::Task,
            board_core::input::NewStatus {
                name: "Duplicate".parse()?,
                category: StatusCategory::Done,
                color: None,
            },
            None,
        )
        .await
    });
    let ctx = actor.clone();
    let mark = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            race_duplicate.id,
            race_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let (create, mark) =
        tokio::try_join!(create, mark).map_err(|error| StoreError::Internal(error.to_string()))?;
    let mark = mark?;
    assert!(
        create.is_ok() || matches!(create, Err(StoreError::Conflict(ConflictReason::NameTaken)))
    );
    assert_eq!(
        store
            .list_statuses(race_board.board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .filter(|status| status.role == Some(StatusRole::Duplicate))
            .count(),
        1
    );
    assert!(mark.events.iter().any(|event| matches!(
        &event.body,
        EventBody::StatusCreated { status } | EventBody::StatusUpdated { status }
            if status.role == Some(StatusRole::Duplicate)
    )));

    let cap_board = make_board(&store, "duplicate-cap-race", 67).await?;
    let cap_canonical = make_item(&store, cap_board.board.id, None, "cap canonical", 68)
        .await?
        .item;
    for index in 0..63 {
        let duplicate = make_item(
            &store,
            cap_board.board.id,
            None,
            &format!("cap duplicate {index}"),
            69 + index,
        )
        .await?
        .item;
        store
            .mark_duplicate(
                &actor,
                duplicate.id,
                cap_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await?;
    }
    let cap_a = make_item(&store, cap_board.board.id, None, "cap race A", 132)
        .await?
        .item;
    let cap_b = make_item(&store, cap_board.board.id, None, "cap race B", 133)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let mark_a = tokio::spawn(async move {
        b1.wait().await;
        s1.mark_duplicate(
            &ctx,
            cap_a.id,
            cap_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let ctx = actor.clone();
    let mark_b = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            cap_b.id,
            cap_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await
    });
    let (mark_a, mark_b) = tokio::try_join!(mark_a, mark_b)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let successes = usize::from(mark_a.is_ok()) + usize::from(mark_b.is_ok());
    assert_eq!(successes, 1);
    let failure = if let Err(error) = mark_a {
        error
    } else {
        mark_b
            .err()
            .ok_or_else(|| StoreError::Internal("duplicate cap had no loser".into()))?
    };
    assert!(matches!(
        failure,
        StoreError::Conflict(ConflictReason::TooManyRelations { limit: 64 })
    ));
    assert_eq!(
        store
            .get_item(cap_canonical.id)
            .await?
            .value
            .relations
            .duplicates
            .len(),
        64
    );

    let final_set_board = make_board(&store, "duplicate-final-set-cap", 134).await?;
    let final_set_canonical = make_item(
        &store,
        final_set_board.board.id,
        None,
        "final set canonical",
        135,
    )
    .await?
    .item;
    for index in 0..63 {
        let duplicate = make_item(
            &store,
            final_set_board.board.id,
            None,
            &format!("final set existing {index}"),
            136 + index,
        )
        .await?
        .item;
        store
            .mark_duplicate(
                &actor,
                duplicate.id,
                final_set_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await?;
    }
    let final_set_duplicate = make_item(
        &store,
        final_set_board.board.id,
        None,
        "final set duplicate",
        199,
    )
    .await?
    .item;
    let final_set_child = make_item(
        &store,
        final_set_board.board.id,
        None,
        "final set child",
        200,
    )
    .await?
    .item;
    store
        .mark_duplicate(
            &actor,
            final_set_child.id,
            final_set_duplicate.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let before_refused_mark = store.head().await?;
    assert!(matches!(
        store
            .mark_duplicate(
                &actor,
                final_set_duplicate.id,
                final_set_canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::TooManyRelations {
            limit: 64
        }))
    ));
    assert_eq!(store.head().await?, before_refused_mark);
    assert_eq!(
        store
            .get_item(final_set_canonical.id)
            .await?
            .value
            .relations
            .duplicates
            .len(),
        63
    );
    assert_eq!(
        store
            .get_item(final_set_duplicate.id)
            .await?
            .value
            .card
            .duplicate_of,
        None
    );
    assert_eq!(
        store
            .get_item(final_set_child.id)
            .await?
            .value
            .card
            .duplicate_of
            .map(|of| of.id),
        Some(final_set_duplicate.id)
    );

    let related_board = make_board(&store, "related-cap-race", 201).await?;
    let related_anchor = make_item(&store, related_board.board.id, None, "related anchor", 202)
        .await?
        .item;
    for index in 0..63 {
        let related = make_item(
            &store,
            related_board.board.id,
            None,
            &format!("related {index}"),
            203 + index,
        )
        .await?
        .item;
        store
            .relate_items(&actor, related_anchor.id, related.id)
            .await?;
    }
    let related_a = make_item(&store, related_board.board.id, None, "related race A", 266)
        .await?
        .item;
    let related_b = make_item(&store, related_board.board.id, None, "related race B", 267)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let relate_a = tokio::spawn(async move {
        b1.wait().await;
        s1.relate_items(&ctx, related_anchor.id, related_a.id).await
    });
    let ctx = actor.clone();
    let relate_b = tokio::spawn(async move {
        b2.wait().await;
        s2.relate_items(&ctx, related_anchor.id, related_b.id).await
    });
    let (relate_a, relate_b) = tokio::try_join!(relate_a, relate_b)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let successes = usize::from(relate_a.is_ok()) + usize::from(relate_b.is_ok());
    assert_eq!(successes, 1);
    let failure = if let Err(error) = relate_a {
        error
    } else {
        relate_b
            .err()
            .ok_or_else(|| StoreError::Internal("related cap had no loser".into()))?
    };
    assert!(matches!(
        failure,
        StoreError::Conflict(ConflictReason::TooManyRelations { limit: 64 })
    ));
    assert_eq!(
        store
            .get_item(related_anchor.id)
            .await?
            .value
            .relations
            .related
            .len(),
        64
    );

    let guarded_board = make_board(&store, "duplicate-guard-race", 201).await?;
    let guarded_item = make_item(&store, guarded_board.board.id, None, "before edit", 202)
        .await?
        .item;
    let guarded_canonical = make_item(&store, guarded_board.board.id, None, "guard canonical", 203)
        .await?
        .item;
    let guarded_id = guarded_item.id;
    let guarded_version = guarded_item.version;
    let guarded_canonical_id = guarded_canonical.id;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let ctx = actor.clone();
    let edit = tokio::spawn(async move {
        b1.wait().await;
        s1.update_item(
            &ctx,
            guarded_id,
            ItemPatch {
                title: Some("edited first".parse()?),
                ..ItemPatch::default()
            },
            Precondition {
                if_version: Some(guarded_version),
                ..Precondition::default()
            },
        )
        .await
    });
    let ctx = actor.clone();
    let mark = tokio::spawn(async move {
        b2.wait().await;
        s2.mark_duplicate(
            &ctx,
            guarded_id,
            guarded_canonical_id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition {
                    if_version: Some(guarded_version),
                    ..Precondition::default()
                },
            },
        )
        .await
    });
    let (edit, mark) =
        tokio::try_join!(edit, mark).map_err(|error| StoreError::Internal(error.to_string()))?;
    let successes = usize::from(edit.is_ok()) + usize::from(mark.is_ok());
    assert_eq!(successes, 1);
    let failure = if let Err(error) = edit {
        error
    } else {
        mark.err()
            .ok_or_else(|| StoreError::Internal("guarded mark race had no loser".into()))?
    };
    assert!(matches!(
        failure,
        StoreError::Conflict(ConflictReason::VersionMismatch { .. })
    ));

    let keyed_actor = context_as(store.as_ref(), "relations-keyed", 204).await?;
    store
        .join_board(&keyed_actor, guarded_board.board.id)
        .await?;
    let keyed_duplicate = make_item(&store, guarded_board.board.id, None, "keyed duplicate", 205)
        .await?
        .item;
    let keyed_canonical = make_item(&store, guarded_board.board.id, None, "keyed canonical", 206)
        .await?
        .item;
    let mut keyed_ctx = keyed_actor;
    keyed_ctx.idempotency = Some(crate::Idempotency {
        key: IdempotencyKey::parse("duplicate-mark-retry")?,
        method: "mark_duplicate".to_owned(),
        fingerprint: Fingerprint::from_bytes([19; 32]),
    });
    let keyed_first = store
        .mark_duplicate(
            &keyed_ctx,
            keyed_duplicate.id,
            keyed_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let keyed_replay = store
        .mark_duplicate(
            &keyed_ctx,
            keyed_duplicate.id,
            keyed_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(keyed_replay.replayed);
    assert_eq!(keyed_replay.value, keyed_first.value);
    assert_eq!(keyed_replay.events.len(), 0);
    keyed_ctx
        .idempotency
        .as_mut()
        .ok_or_else(|| StoreError::Internal("missing mark idempotency context".into()))?
        .fingerprint = Fingerprint::from_bytes([20; 32]);
    assert!(matches!(
        store
            .mark_duplicate(
                &keyed_ctx,
                keyed_duplicate.id,
                guarded_canonical_id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    // The repoint bound counts the dependents that the caller may change:
    // 65 dependents on a board it does not hold do not count, and the held
    // ones move to the canonical.
    let held = make_board(&store, "duplicate-repoint-held", 58).await?;
    let hidden = make_board(&store, "duplicate-repoint-hidden", 58).await?;
    store.join_board(&member, held.board.id).await?;
    let dup = make_item(&store, held.board.id, None, "repoint dup", 58)
        .await?
        .item
        .id;
    let canon = make_item(&store, held.board.id, None, "repoint canon", 58)
        .await?
        .item
        .id;
    let mut kept = Vec::new();
    for n in 0..68 {
        let board = if n < 65 {
            hidden.board.id
        } else {
            held.board.id
        };
        let title = format!("dependent {n}");
        let mut input = item_input(board, None, &title, Position::Bottom, None, None)?;
        input.dependencies.push(super::task_id(dup)?);
        let id = store.create_item(&actor, input, None).await?.value.item.id;
        kept.extend((n >= 65).then_some(id));
    }
    #[rustfmt::skip]
    let repoint = MarkDuplicate { repoint_deps: true, message: None, precondition: Precondition::default() };
    let marked = store
        .mark_duplicate(&member, dup, canon, repoint)
        .await?
        .value;
    let hidden = marked.not_repointed.iter();
    let hidden = hidden.filter(|n| n.reason == board_core::RepointReason::NotAMember);
    assert_eq!(hidden.count(), 65);
    assert_eq!(
        marked.repointed.iter().map(|r| r.id).collect::<Vec<_>>(),
        kept
    );
    Ok(())
}

/// Replacing a duplicate updates both canonical endpoints, while existing
/// duplicates remain attached to their direct canonical; deletion cleanup
/// stays visible on surviving tasks.
#[doc(hidden)]
pub async fn duplicate_replacement_and_deletion_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 60).await?;
    let board = make_board(&store, "duplicate-delete", 61).await?;
    let first = make_item(&store, board.board.id, None, "first canonical", 62)
        .await?
        .item;
    let second = make_item(&store, board.board.id, None, "second canonical", 63)
        .await?
        .item;
    let duplicate = make_item(&store, board.board.id, None, "repointed duplicate", 64)
        .await?
        .item;
    let child = make_item(&store, board.board.id, None, "child duplicate", 65)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            child.id,
            duplicate.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let child_before_repoint = store.get_item(child.id).await?.value.card;
    let first_mark = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            first.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(
        store
            .get_item(child.id)
            .await?
            .value
            .card
            .duplicate_of
            .map(|of| of.id),
        Some(first.id)
    );
    assert!(first_mark.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged {
            item_id,
            reason: RelationChangeReason::Repointed,
            derived: true,
            item: Some(card),
            added,
            removed,
        } if *item_id == child.id
            && card.duplicate_of.map(|of| of.id) == Some(first.id)
            && added.iter().any(|relation| {
                relation.kind == RelationKind::Duplicates && relation.item.id == first.id
            })
            && removed.iter().any(|relation| {
                relation.kind == RelationKind::Duplicates && relation.item.id == duplicate.id
            })
    )));
    let replaced = store
        .mark_duplicate(
            &actor,
            duplicate.id,
            second.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let child_after_replace = store.get_item(child.id).await?.value;
    assert_eq!(
        child_after_replace.card.duplicate_of.map(|of| of.id),
        Some(first.id)
    );
    assert_eq!(
        child_after_replace.relations.duplicate_of.map(|of| of.id),
        Some(first.id)
    );
    assert!(child_after_replace.card.version > child_before_repoint.version);
    assert!(replaced.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged { item_id, reason: RelationChangeReason::Replaced, derived: true, .. }
            if *item_id == first.id
    )));
    assert!(replaced.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged { item_id, reason: RelationChangeReason::Marked, derived: false, .. }
            if *item_id == second.id
    )));
    assert!(matches!(
        store
            .mark_duplicate(&actor, second.id, child.id, MarkDuplicate { repoint_deps: false, message: None, precondition: Precondition::default() })
            .await,
        Err(StoreError::Conflict(ConflictReason::DuplicateChain { canonical })) if canonical == first.id
    ));

    let external_board = make_board(&store, "duplicate-external", 66).await?;
    let external = make_item(
        &store,
        external_board.board.id,
        None,
        "external duplicate",
        67,
    )
    .await?
    .item;
    store.join_board(&actor, external_board.board.id).await?;
    store
        .mark_duplicate(
            &actor,
            external.id,
            second.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store
        .delete_item(&actor, second.id, false, false, Precondition::default())
        .await?;
    let after = store.get_item(external.id).await?.value;
    assert!(after.card.duplicate_of.is_none());
    assert_eq!(after.card.status_category, Some(StatusCategory::Done));
    let history = store
        .item_history(external.id, PageRequest::first())
        .await?
        .items;
    assert!(history.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged { reason: RelationChangeReason::Deleted, derived: true, item: Some(card), .. }
            if card.id == external.id && card.duplicate_of.is_none()
    )));
    assert!(after.card.version > external.version);

    let survivor_canonical = make_item(&store, board.board.id, None, "survivor canonical", 67)
        .await?
        .item;
    let deleted_duplicate = make_item(&store, board.board.id, None, "deleted duplicate", 67)
        .await?
        .item;
    store
        .mark_duplicate(
            &actor,
            deleted_duplicate.id,
            survivor_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store
        .delete_item(
            &actor,
            deleted_duplicate.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .get_item(survivor_canonical.id)
            .await?
            .value
            .relations
            .duplicates,
        Vec::<board_core::RelatedItem>::new()
    );
    assert!(store
        .item_history(survivor_canonical.id, PageRequest::first())
        .await?
        .items
        .iter()
        .any(|event| matches!(
            &event.body,
            EventBody::RelationsChanged {
                reason: RelationChangeReason::Deleted,
                derived: true,
                removed,
                ..
            } if removed.iter().any(|relation| relation.kind == RelationKind::DuplicatedBy && relation.item.id == deleted_duplicate.id)
        )));

    // Reparenting a child's duplicate relation is derived bookkeeping: the
    // actor needs membership of the duplicate and new canonical boards, but
    // not the child's board.
    let child_board_owner = context_as(store.as_ref(), "duplicate-derived-child-owner", 68).await?;
    let child_board = store
        .create_board(
            &child_board_owner,
            super::board_input("duplicate-derived-child", None)?,
        )
        .await?
        .value;
    let parent_board = make_board(&store, "duplicate-derived-parent", 68).await?;
    let target_board = make_board(&store, "duplicate-derived-target", 68).await?;
    let derived_child = store
        .create_item(
            &child_board_owner,
            item_input(
                child_board.board.id,
                None,
                "derived child duplicate",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let derived_parent = make_item(
        &store,
        parent_board.board.id,
        None,
        "derived parent canonical",
        68,
    )
    .await?
    .item;
    let derived_target = make_item(
        &store,
        target_board.board.id,
        None,
        "derived final canonical",
        68,
    )
    .await?
    .item;
    store.join_board(&actor, child_board.board.id).await?;
    store
        .mark_duplicate(
            &actor,
            derived_child.id,
            derived_parent.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store.leave_board(&actor, child_board.board.id).await?;
    let derived_mark = store
        .mark_duplicate(
            &actor,
            derived_parent.id,
            derived_target.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert!(derived_mark.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged {
            item_id,
            reason: RelationChangeReason::Repointed,
            derived: true,
            item: Some(card),
            ..
        } if *item_id == derived_child.id
            && card.duplicate_of.map(|of| of.id) == Some(derived_target.id)
    )));

    let rel_a = make_item(&store, board.board.id, None, "delete relation A", 68)
        .await?
        .item;
    let rel_b = make_item(
        &store,
        external_board.board.id,
        None,
        "delete relation B",
        69,
    )
    .await?
    .item;
    store.relate_items(&actor, rel_a.id, rel_b.id).await?;
    let board_deleted_duplicate = make_item(
        &store,
        external_board.board.id,
        None,
        "duplicate whose canonical board is deleted",
        69,
    )
    .await?
    .item;
    let board_deleted_canonical = make_item(
        &store,
        board.board.id,
        None,
        "canonical on deleted board",
        69,
    )
    .await?
    .item;
    store
        .mark_duplicate(
            &actor,
            board_deleted_duplicate.id,
            board_deleted_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let board_deleted_duplicate_before =
        store.get_item(board_deleted_duplicate.id).await?.value.card;
    store.delete_board(&actor, board.board.id).await?;
    assert_eq!(
        store
            .get_item(rel_b.id)
            .await?
            .value
            .relations
            .related
            .len(),
        0
    );
    assert!(
        store
            .item_history(rel_b.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|event| matches!(
                &event.body,
                EventBody::RelationsChanged {
                    reason: RelationChangeReason::Deleted,
                    derived: true,
                    ..
                }
            ))
    );
    let board_deleted_duplicate_after = store.get_item(board_deleted_duplicate.id).await?.value;
    assert!(board_deleted_duplicate_after.card.duplicate_of.is_none());
    assert!(board_deleted_duplicate_after.card.version > board_deleted_duplicate_before.version);
    assert!(
        store
            .item_history(board_deleted_duplicate.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|event| matches!(
                &event.body,
                EventBody::RelationsChanged {
                    reason: RelationChangeReason::Deleted,
                    derived: true,
                    item: Some(card),
                    ..
                } if card.id == board_deleted_duplicate.id && card.duplicate_of.is_none()
            ))
    );
    Ok(())
}
