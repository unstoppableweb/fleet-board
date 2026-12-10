//! Owner authority, optimistic owner preconditions, and done-item claim rules.
use super::{
    AgentId, Arc, CaseResult, ClaimItem, ClaimNext, CommentBody, CommentKind, ConflictReason,
    EventBody, ItemId, ItemPatch, MoveTo, PageRequest, Position, Precondition, ReleaseItem,
    StatusCategory, Store, StoreError, WriteCtx, context, context_as, make_board, make_item,
};
use board_core::{
    Cursor, EventKind, HandOffReason, ItemCard, StatusId, StatusMessage, SubscriptionLevel,
    WaitingQuestion,
    input::{SetOwner, SetWaiting},
};

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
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

#[derive(Debug, Clone, Copy)]
enum Mutation {
    Update,
    Move,
    SetOwner,
    Claim,
    Release,
    AddSubscribers,
    SetSubscriptionLevel,
    RemoveSubscribers,
    SetWaiting,
    ClearWaiting,
    Comment,
    Delete,
}

impl Mutation {
    const ALL: [Self; 12] = [
        Self::Update,
        Self::Move,
        Self::SetOwner,
        Self::Claim,
        Self::Release,
        Self::AddSubscribers,
        Self::SetSubscriptionLevel,
        Self::RemoveSubscribers,
        Self::SetWaiting,
        Self::ClearWaiting,
        Self::Comment,
        Self::Delete,
    ];
}

async fn invoke(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    status: StatusId,
    mutation: Mutation,
    precondition: Precondition,
    assignment_agents: (AgentId, AgentId),
) -> Result<(), StoreError> {
    let (subscriber, waiting_agent) = assignment_agents;
    let owner = actor_id(ctx)?;
    match mutation {
        Mutation::Update => store
            .update_item(ctx, item, ItemPatch::default(), precondition)
            .await
            .map(|_| ()),
        Mutation::Move => store
            .move_item(
                ctx,
                item,
                MoveTo {
                    status,
                    position: Position::Bottom,
                },
                None,
                precondition,
            )
            .await
            .map(|_| ()),
        Mutation::SetOwner => store
            .set_owner(
                ctx,
                item,
                SetOwner {
                    owner: None,
                    ..SetOwner::default()
                },
                precondition,
            )
            .await
            .map(|_| ()),
        Mutation::Claim => store
            .claim_item(
                ctx,
                item,
                ClaimItem {
                    owner,
                    to_status: Some(status),
                    message: None,
                    steal: false,
                    reopen: false,
                },
                precondition,
            )
            .await
            .map(|_| ()),
        Mutation::Release => store
            .release_item(ctx, item, ReleaseItem::default(), precondition)
            .await
            .map(|_| ()),
        Mutation::AddSubscribers => store
            .add_subscribers(ctx, item, Vec::new(), None, precondition)
            .await
            .map(|_| ()),
        Mutation::SetSubscriptionLevel => store
            .set_subscription_level(ctx, item, subscriber, SubscriptionLevel::All, precondition)
            .await
            .map(|_| ()),
        Mutation::RemoveSubscribers => store
            .remove_subscribers(ctx, item, Vec::new(), precondition)
            .await
            .map(|_| ()),
        Mutation::SetWaiting => store
            .set_waiting(
                ctx,
                item,
                SetWaiting {
                    agent: waiting_agent,
                    question: WaitingQuestion::parse("waiting question fixture")?,
                    questions: None,
                },
                precondition,
            )
            .await
            .map(|_| ()),
        Mutation::ClearWaiting => store
            .clear_waiting(ctx, item, None, precondition)
            .await
            .map(|_| ()),
        Mutation::Comment => store
            .add_comment(
                ctx,
                item,
                CommentBody::parse("owner precondition fixture")?,
                CommentKind::Comment,
                None,
                precondition,
            )
            .await
            .map(|_| ()),
        Mutation::Delete => store
            .delete_item(ctx, item, false, false, precondition)
            .await
            .map(|_| ()),
    }
}

#[derive(Clone)]
struct NoWriteSnapshot {
    head: Cursor,
    card: ItemCard,
}

async fn no_write_snapshot(store: &dyn Store, item: ItemId) -> CaseResult<NoWriteSnapshot> {
    Ok(NoWriteSnapshot {
        head: store.head().await?,
        card: store.get_item(item).await?.value.card,
    })
}

async fn assert_rejected_without_write<T>(
    store: &dyn Store,
    item: ItemId,
    before: NoWriteSnapshot,
    result: Result<T, StoreError>,
    expected: impl FnOnce(&StoreError) -> bool,
) -> CaseResult {
    match result {
        Err(error) => assert!(expected(&error), "unexpected rejection: {error}"),
        Ok(_) => panic!("expected mutation to be rejected"),
    }
    assert_eq!(store.head().await?, before.head);
    assert_eq!(store.get_item(item).await?.value.card, before.card);
    Ok(())
}

/// Owner hand-offs, no-ops, steals, clears, and release movement are durable store behavior.
#[doc(hidden)]
pub async fn owner_transitions_and_release_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "owner-transitions", 1).await?;
    let creator = context(store.as_ref(), 2).await?;
    let first_owner = context_as(store.as_ref(), "owner-first", 3).await?;
    let second_owner = context_as(store.as_ref(), "owner-second", 4).await?;
    let bystander = context_as(store.as_ref(), "owner-bystander", 5).await?;
    for ctx in [&first_owner, &second_owner, &bystander] {
        store.join_board(ctx, board.board.id).await?;
    }
    let first_id = actor_id(&first_owner)?;
    let second_id = actor_id(&second_owner)?;
    let bystander_id = actor_id(&bystander)?;
    let creator_id = actor_id(&creator)?;

    let item = make_item(&store, board.board.id, None, "ownership handoff", 6)
        .await?
        .item;
    let assigned_message = StatusMessage::parse("initial assignment")?;
    store
        .set_owner(
            &creator,
            item.id,
            SetOwner {
                owner: Some(first_id),
                message: Some(assigned_message),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;

    let handoff_message = StatusMessage::parse("handing this to review")?;
    let handoff = store
        .set_owner(
            &first_owner,
            item.id,
            SetOwner {
                owner: Some(second_id),
                message: Some(handoff_message.clone()),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        handoff.value.owner.as_ref().map(|owner| owner.id),
        Some(second_id)
    );
    assert!(handoff.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            previous_owner: Some(previous),
            reason: Some(HandOffReason::Assigned),
            message: Some(message),
            ..
        } if previous.id == first_id && message == &handoff_message
    )));

    let before_noop = no_write_snapshot(store.as_ref(), item.id).await?;
    let repeated = store
        .set_owner(
            &bystander,
            item.id,
            SetOwner {
                owner: Some(second_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated.events.len(), 0);
    assert_eq!(repeated.cursor, before_noop.head);
    assert_eq!(repeated.value, before_noop.card);

    let before_refusal = no_write_snapshot(store.as_ref(), item.id).await?;
    let refused = store
        .set_owner(
            &bystander,
            item.id,
            SetOwner {
                owner: Some(bystander_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await;
    assert_rejected_without_write(store.as_ref(), item.id, before_refusal, refused, |error| {
        matches!(error, StoreError::Conflict(ConflictReason::AlreadyOwned { owner }) if owner.id == second_id)
    })
    .await?;

    let stolen_message = StatusMessage::parse("taking over after reassignment")?;
    let stolen = store
        .set_owner(
            &bystander,
            item.id,
            SetOwner {
                owner: Some(bystander_id),
                steal: true,
                message: Some(stolen_message.clone()),
            },
            Precondition::default(),
        )
        .await?;
    assert!(stolen.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            previous_owner: Some(previous),
            reason: Some(HandOffReason::Stolen),
            message: Some(message),
            ..
        } if previous.id == second_id && message == &stolen_message
    )));
    let stolen_history = store.item_history(item.id, PageRequest::first()).await?;
    assert!(stolen_history.items.iter().any(|event| {
        event.actor == Some(bystander_id)
            && matches!(
                &event.body,
                EventBody::OwnerChanged {
                    reason: Some(HandOffReason::Stolen),
                    message: Some(message),
                    ..
                } if message == &stolen_message
            )
    }));

    let before_clear_refusal = no_write_snapshot(store.as_ref(), item.id).await?;
    let refused_clear = store
        .set_owner(
            &creator,
            item.id,
            SetOwner::default(),
            Precondition::default(),
        )
        .await;
    assert_rejected_without_write(
        store.as_ref(),
        item.id,
        before_clear_refusal,
        refused_clear,
        |error| matches!(error, StoreError::Conflict(ConflictReason::AlreadyOwned { owner }) if owner.id == bystander_id),
    )
    .await?;
    let clear_message = StatusMessage::parse("clearing an abandoned assignment")?;
    let cleared = store
        .set_owner(
            &creator,
            item.id,
            SetOwner {
                steal: true,
                message: Some(clear_message.clone()),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(cleared.value.owner, None);
    assert!(cleared.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            previous_owner: Some(previous),
            reason: Some(HandOffReason::Stolen),
            message: Some(message),
            ..
        } if previous.id == bystander_id && message == &clear_message
    )));

    let release_item = make_item(&store, board.board.id, None, "release another owner", 7)
        .await?
        .item;
    store
        .set_owner(
            &creator,
            release_item.id,
            SetOwner {
                owner: Some(first_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let before_release_refusal = no_write_snapshot(store.as_ref(), release_item.id).await?;
    let refused_release = store
        .release_item(
            &creator,
            release_item.id,
            ReleaseItem::default(),
            Precondition::default(),
        )
        .await;
    assert_rejected_without_write(
        store.as_ref(),
        release_item.id,
        before_release_refusal,
        refused_release,
        |error| matches!(error, StoreError::Conflict(ConflictReason::AlreadyOwned { owner }) if owner.id == first_id),
    )
    .await?;
    let release_message = StatusMessage::parse("releasing someone else's assignment")?;
    let released = store
        .release_item(
            &creator,
            release_item.id,
            ReleaseItem {
                message: Some(release_message.clone()),
                steal: true,
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(released.value.owner, None);
    assert!(released.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased {
            previous_owner,
            reason: Some(HandOffReason::Stolen),
            message: Some(message),
            ..
        } if previous_owner.id == first_id && message == &release_message
    )));
    let release_history = store
        .item_history(release_item.id, PageRequest::first())
        .await?;
    assert!(release_history.items.iter().any(|event| {
        event.actor == Some(creator_id)
            && matches!(
                &event.body,
                EventBody::ItemReleased {
                    previous_owner,
                    reason: Some(HandOffReason::Stolen),
                    message: Some(message),
                    ..
                } if previous_owner.id == first_id && message == &release_message
            )
    }));

    let queued = status_id(&board, StatusCategory::Queued)?;
    let active = status_id(&board, StatusCategory::Active)?;
    let unowned = make_item(
        &store,
        board.board.id,
        Some(queued),
        "move unowned release",
        8,
    )
    .await?
    .item;
    let before_unowned_release = no_write_snapshot(store.as_ref(), unowned.id).await?;
    let unchanged = store
        .release_item(
            &creator,
            unowned.id,
            ReleaseItem::default(),
            Precondition::default(),
        )
        .await?;
    assert_eq!(unchanged.events.len(), 0);
    assert_eq!(unchanged.cursor, before_unowned_release.head);
    assert_eq!(unchanged.value, before_unowned_release.card);
    let moved = store
        .release_item(
            &creator,
            unowned.id,
            ReleaseItem {
                to_status: Some(active),
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(moved.value.owner, None);
    assert_eq!(moved.value.status_id, active);
    assert_eq!(moved.value.version, unowned.version + 1);
    assert_eq!(moved.events.len(), 1);
    assert_eq!(moved.events[0].body.kind(), EventKind::ItemMoved);

    let history = store.item_history(item.id, PageRequest::first()).await?;
    let owner_events = history
        .items
        .iter()
        .filter(|event| matches!(event.body, EventBody::OwnerChanged { .. }))
        .collect::<Vec<_>>();
    assert_eq!(owner_events.len(), 4);
    assert!(owner_events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            previous_owner: Some(previous),
            reason: Some(HandOffReason::Assigned),
            message: Some(message),
            ..
        } if previous.id == first_id && message == &handoff_message
    )));
    assert!(owner_events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            previous_owner: Some(previous),
            reason: Some(HandOffReason::Stolen),
            message: Some(message),
            ..
        } if previous.id == second_id && message == &stolen_message
    )));
    Ok(())
}

/// `set_subscription_level` needs an existing subscription: the item's
/// creator (never its owner in these cases) subscribes at `status` first.
async fn subscribe_for(
    store: &Arc<dyn Store>,
    creator: &WriteCtx,
    item: ItemId,
    mutation: Mutation,
) -> CaseResult {
    if matches!(mutation, Mutation::SetSubscriptionLevel) {
        store
            .add_subscribers(
                creator,
                item,
                vec![actor_id(creator)?],
                Some(SubscriptionLevel::Status),
                Precondition::default(),
            )
            .await?;
    }
    Ok(())
}

async fn exercise_mutation(
    store: &Arc<dyn Store>,
    board: &super::BoardWithStatuses,
    creator: &WriteCtx,
    owner: &WriteCtx,
    mutation: Mutation,
    pre: Precondition,
    waiting_agent: AgentId,
) -> CaseResult {
    let status = status_id(board, StatusCategory::Active)?;
    let creator_id = actor_id(creator)?;
    let item = make_item(
        store,
        board.board.id,
        Some(status),
        "owner precondition",
        100,
    )
    .await?
    .item;
    subscribe_for(store, creator, item.id, mutation).await?;
    let (ctx, expected_owner, precondition) = match pre.if_owner {
        None => (creator, None, Precondition::default()),
        Some(None) => (
            creator,
            None,
            Precondition {
                if_owner: Some(None),
                ..Precondition::default()
            },
        ),
        Some(Some(owner_id)) => {
            store
                .set_owner(
                    creator,
                    item.id,
                    SetOwner {
                        owner: Some(owner_id),
                        ..SetOwner::default()
                    },
                    Precondition::default(),
                )
                .await?;
            (
                owner,
                Some(owner_id),
                Precondition {
                    if_owner: Some(Some(owner_id)),
                    ..Precondition::default()
                },
            )
        }
    };
    assert_eq!(actor_id(ctx)?, expected_owner.unwrap_or(creator_id));
    invoke(
        store.as_ref(),
        ctx,
        item.id,
        status,
        mutation,
        precondition,
        (creator_id, waiting_agent),
    )
    .await
}

async fn assert_owner_mismatch_for(
    store: &Arc<dyn Store>,
    board: &super::BoardWithStatuses,
    contexts: (&WriteCtx, &WriteCtx),
    mutation: Mutation,
    precondition: Precondition,
    assign_owner: bool,
    assignment_agents: (AgentId, AgentId),
) -> CaseResult {
    let (creator, owner) = contexts;
    let status = status_id(board, StatusCategory::Active)?;
    let item = make_item(store, board.board.id, Some(status), "owner mismatch", 200)
        .await?
        .item;
    subscribe_for(store, creator, item.id, mutation).await?;
    if assign_owner {
        store
            .set_owner(
                creator,
                item.id,
                SetOwner {
                    owner: Some(actor_id(owner)?),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    let ctx = if assign_owner { owner } else { creator };
    let before = no_write_snapshot(store.as_ref(), item.id).await?;
    let expected_owner = before.card.owner.clone();
    let result = invoke(
        store.as_ref(),
        ctx,
        item.id,
        status,
        mutation,
        precondition,
        assignment_agents,
    )
    .await;
    assert_rejected_without_write(store.as_ref(), item.id, before, result, |error| {
        matches!(error, StoreError::Conflict(ConflictReason::OwnerMismatch { owner }) if owner == &expected_owner)
    })
    .await
}

/// All twelve item mutations enforce absent, null, and agent-valued owner preconditions first.
#[doc(hidden)]
pub async fn owner_preconditions_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "owner-preconditions", 1).await?;
    let creator = context(store.as_ref(), 2).await?;
    let owner = context_as(store.as_ref(), "precondition-owner", 3).await?;
    let other = context_as(store.as_ref(), "precondition-other", 4).await?;
    store.join_board(&owner, board.board.id).await?;
    store.join_board(&other, board.board.id).await?;
    let creator_id = actor_id(&creator)?;
    let owner_id = actor_id(&owner)?;
    let other_id = actor_id(&other)?;

    for mutation in Mutation::ALL {
        exercise_mutation(
            &store,
            &board,
            &creator,
            &owner,
            mutation,
            Precondition::default(),
            other_id,
        )
        .await?;
        exercise_mutation(
            &store,
            &board,
            &creator,
            &owner,
            mutation,
            Precondition {
                if_owner: Some(None),
                ..Precondition::default()
            },
            other_id,
        )
        .await?;
        exercise_mutation(
            &store,
            &board,
            &creator,
            &owner,
            mutation,
            Precondition {
                if_owner: Some(Some(owner_id)),
                ..Precondition::default()
            },
            other_id,
        )
        .await?;

        assert_owner_mismatch_for(
            &store,
            &board,
            (&creator, &owner),
            mutation,
            Precondition {
                if_owner: Some(None),
                ..Precondition::default()
            },
            true,
            (creator_id, other_id),
        )
        .await?;
        assert_owner_mismatch_for(
            &store,
            &board,
            (&creator, &owner),
            mutation,
            Precondition {
                if_owner: Some(Some(other_id)),
                ..Precondition::default()
            },
            true,
            (creator_id, other_id),
        )
        .await?;
        assert_owner_mismatch_for(
            &store,
            &board,
            (&creator, &owner),
            mutation,
            Precondition {
                if_owner: Some(Some(owner_id)),
                ..Precondition::default()
            },
            false,
            (creator_id, other_id),
        )
        .await?;
    }
    Ok(())
}

/// Done claims require reopen for both direct and next-item selection, and record it in history.
#[doc(hidden)]
pub async fn done_claim_reopen_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "done-claim-reopen", 1).await?;
    let creator = context(store.as_ref(), 2).await?;
    let owner = context_as(store.as_ref(), "done-owner", 3).await?;
    store.join_board(&owner, board.board.id).await?;
    let owner_id = actor_id(&owner)?;
    let done = status_id(&board, StatusCategory::Done)?;
    let active = status_id(&board, StatusCategory::Active)?;

    let item = make_item(&store, board.board.id, None, "same owner done claim", 4)
        .await?
        .item;
    store
        .set_owner(
            &creator,
            item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .move_item(
            &owner,
            item.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let before = no_write_snapshot(store.as_ref(), item.id).await?;
    let refused = store
        .claim_item(
            &owner,
            item.id,
            ClaimItem {
                owner: owner_id,
                to_status: Some(active),
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await;
    assert_rejected_without_write(store.as_ref(), item.id, before, refused, |error| {
        matches!(error, StoreError::Conflict(ConflictReason::ItemDone))
    })
    .await?;

    let reopen_message = StatusMessage::parse("resume the verified fix")?;
    let reopened = store
        .claim_item(
            &owner,
            item.id,
            ClaimItem {
                owner: owner_id,
                to_status: Some(active),
                message: Some(reopen_message.clone()),
                steal: false,
                reopen: true,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(reopened.value.status_id, active);
    assert!(reopened.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemClaimed {
            reason: Some(HandOffReason::Reopened),
            message: Some(message),
            ..
        } if message == &reopen_message
    )));

    let next_item = make_item(&store, board.board.id, Some(done), "claim next done", 5)
        .await?
        .item;
    let before_unowned_claim = no_write_snapshot(store.as_ref(), next_item.id).await?;
    let refused = store
        .claim_item(
            &creator,
            next_item.id,
            ClaimItem {
                owner: actor_id(&creator)?,
                to_status: Some(active),
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await;
    assert_rejected_without_write(
        store.as_ref(),
        next_item.id,
        before_unowned_claim,
        refused,
        |error| matches!(error, StoreError::Conflict(ConflictReason::ItemDone)),
    )
    .await?;
    let before_next = store.head().await?;
    let skipped = store
        .claim_next_task(
            &creator,
            ClaimNext {
                board: board.board.id,
                owner: board_core::ClaimNextOwner::Unowned(actor_id(&creator)?),
                from: vec![done],
                to_status: Some(active),
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: false,
            },
        )
        .await?;
    assert_eq!(skipped.value, None);
    assert_eq!(skipped.events.len(), 0);
    assert_eq!(store.head().await?, before_next);
    assert_eq!(
        store.get_item(next_item.id).await?.value.card.status_id,
        done
    );

    let selected = store
        .claim_next_task(
            &creator,
            ClaimNext {
                board: board.board.id,
                owner: board_core::ClaimNextOwner::Unowned(actor_id(&creator)?),
                from: vec![done],
                to_status: Some(active),
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: true,
            },
        )
        .await?;
    assert_eq!(
        selected.value.as_ref().map(|card| card.id),
        Some(next_item.id)
    );
    assert!(selected.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemClaimed {
            reason: Some(HandOffReason::Reopened),
            ..
        }
    )));
    let history = store.item_history(item.id, PageRequest::first()).await?;
    assert!(history.items.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemClaimed {
            reason: Some(HandOffReason::Reopened),
            message: Some(message),
            ..
        } if message == &reopen_message
    )));
    Ok(())
}

/// Concurrent set-owner-to-self calls elect one owner on an unowned item.
#[doc(hidden)]
pub async fn set_owner_to_self_race_contract(store: Arc<dyn Store>) -> CaseResult {
    const CLAIMERS: usize = 16;
    let board = make_board(&store, "owner-self-race", 1).await?;
    let mut contexts = Vec::with_capacity(CLAIMERS);
    for index in 0..CLAIMERS {
        let ctx = context_as(store.as_ref(), &format!("owner-racer-{index:02}"), 3).await?;
        store.join_board(&ctx, board.board.id).await?;
        contexts.push(ctx);
    }
    let item = make_item(&store, board.board.id, None, "competing owner", 4)
        .await?
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(CLAIMERS));
    let mut jobs = tokio::task::JoinSet::new();
    for ctx in contexts {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let item_id = item.id;
        jobs.spawn(async move {
            let owner = actor_id(&ctx)?;
            barrier.wait().await;
            let result = store
                .set_owner(
                    &ctx,
                    item_id,
                    SetOwner {
                        owner: Some(owner),
                        ..SetOwner::default()
                    },
                    Precondition::default(),
                )
                .await;
            Ok::<_, StoreError>((owner, result))
        });
    }

    let mut winner = None;
    let mut successes = 0;
    let mut already_owned = 0;
    let mut owner_event_count = 0;
    while let Some(result) = jobs.join_next().await {
        let (owner, result) = result.map_err(|error| StoreError::Internal(error.to_string()))??;
        match result {
            Ok(written) => {
                successes += 1;
                winner = Some(owner);
                owner_event_count += written
                    .events
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::OwnerChanged { .. }))
                    .count();
                assert_eq!(
                    written.value.owner.as_ref().map(|agent| agent.id),
                    Some(owner)
                );
            }
            Err(StoreError::Conflict(ConflictReason::AlreadyOwned { owner: current })) => {
                already_owned += 1;
                assert_eq!(winner.unwrap_or(current.id), current.id);
            }
            Err(error) => return Err(error),
        }
    }
    assert_eq!(successes, 1);
    assert_eq!(already_owned, CLAIMERS - 1);
    assert_eq!(owner_event_count, 1);
    let actual_owner = store
        .get_item(item.id)
        .await?
        .value
        .card
        .owner
        .ok_or_else(|| StoreError::Internal("owner race left item unowned".into()))?;
    assert_eq!(winner, Some(actual_owner.id));
    let history = store.item_history(item.id, PageRequest::first()).await?;
    assert_eq!(
        history
            .items
            .iter()
            .filter(|event| matches!(event.body, EventBody::OwnerChanged { .. }))
            .count(),
        1
    );
    Ok(())
}

/// An `if_owner` precondition is checked in the same transaction as the
/// write: comments guarded on the old owner race a hand-off, and every one
/// either lands before the hand-off or is refused naming the new owner.
pub async fn if_owner_handoff_race_contract(store: Arc<dyn Store>) -> CaseResult {
    const WRITERS: usize = 8;
    let board = make_board(&store, "if-owner-race", 1).await?;
    let first = context_as(store.as_ref(), "race-owner-a", 2).await?;
    let second = context_as(store.as_ref(), "race-owner-b", 2).await?;
    store.join_board(&first, board.board.id).await?;
    store.join_board(&second, board.board.id).await?;
    let mut writers = Vec::with_capacity(WRITERS);
    for index in 0..WRITERS {
        let ctx = context_as(store.as_ref(), &format!("race-writer-{index}"), 3).await?;
        store.join_board(&ctx, board.board.id).await?;
        writers.push(ctx);
    }
    let item = make_item(&store, board.board.id, None, "guarded hand-off", 4)
        .await?
        .item;
    let (a, b) = (actor_id(&first)?, actor_id(&second)?);
    store
        .set_owner(
            &first,
            item.id,
            SetOwner {
                owner: Some(a),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;

    let barrier = Arc::new(tokio::sync::Barrier::new(WRITERS + 1));
    let mut jobs = tokio::task::JoinSet::new();
    for ctx in writers {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let item_id = item.id;
        jobs.spawn(async move {
            barrier.wait().await;
            let result = store
                .add_comment(
                    &ctx,
                    item_id,
                    CommentBody::parse("guarded on the old owner")?,
                    CommentKind::Comment,
                    None,
                    Precondition {
                        if_owner: Some(Some(a)),
                        ..Precondition::default()
                    },
                )
                .await
                .map(|written| written.events.iter().map(|event| event.seq).max());
            Ok::<_, StoreError>(result)
        });
    }
    let handoff = {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let item_id = item.id;
        tokio::spawn(async move {
            barrier.wait().await;
            store
                .set_owner(
                    &first,
                    item_id,
                    SetOwner {
                        owner: Some(b),
                        ..SetOwner::default()
                    },
                    Precondition::default(),
                )
                .await
        })
    };

    let mut landed = Vec::new();
    let mut refused = 0;
    while let Some(result) = jobs.join_next().await {
        match result.map_err(|error| StoreError::Internal(error.to_string()))?? {
            Ok(seq) => landed.push(seq.ok_or_else(|| StoreError::Internal("no event".into()))?),
            Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner })) => {
                refused += 1;
                assert_eq!(
                    owner.map(|agent| agent.id),
                    Some(b),
                    "refusal names the new owner"
                );
            }
            Err(error) => return Err(error),
        }
    }
    let handed = handoff
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))??;
    let handoff_seq = handed
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::OwnerChanged { .. }))
        .map(|event| event.seq)
        .ok_or_else(|| StoreError::Internal("hand-off wrote no owner event".into()))?;
    assert_eq!(landed.len() + refused, WRITERS);
    assert!(
        landed.iter().all(|seq| *seq < handoff_seq),
        "no comment guarded on the old owner lands after the hand-off"
    );
    Ok(())
}
