//! Owner liveness, stale-item queries and claim release on agent disable.
use super::{CaseResult, context, context_as, item_input, make_board, make_item, status_input};
use crate::{
    ActivityQuery, FindItemsQuery, FindItemsSelector, Idempotency, InboxFilter, Store, StoreError,
    WriteCtx,
};
use board_core::{
    ActivityScope, ActorRef, AgentId, AgentState, CommentBody, CommentKind, ConflictReason,
    EventBody, Fingerprint, HandOffReason, IdempotencyKey, ItemCard, ItemKind, ItemSort,
    LabelAppliesTo, LabelName, LabelRef, Link, LinkKind, LinkTarget, PageRequest, Position,
    Priority, PullRequestRef, RepoRef, SetOwner, StatusCategory, StatusId, Surface, Timestamp,
    Topic,
    input::{ClaimItem, ClaimNext, ItemPatch, MoveTo, Precondition, ReleaseItem},
};
use std::sync::Arc;

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    }
}

fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

fn status_id(board: &crate::BoardWithStatuses, category: StatusCategory) -> CaseResult<StatusId> {
    board
        .task_statuses
        .iter()
        .find(|status| status.category == category)
        .map(|status| status.id)
        .ok_or_else(|| StoreError::Internal(format!("missing {category:?} status fixture")))
}

/// Owner assignments and every owner-activity refresh source keep the card current.
pub async fn owner_activity_refresh_contract(store: Arc<dyn Store>) -> CaseResult {
    let creator = context(store.as_ref(), 1).await?;
    let owner = context_as(store.as_ref(), "activity-owner", 1).await?;
    let bystander = context_as(store.as_ref(), "activity-bystander", 1).await?;
    let subscriber = context_as(store.as_ref(), "activity-subscriber", 1).await?;
    let owner_id = actor_id(&owner)?;
    let subscriber_id = actor_id(&subscriber)?;
    let board = make_board(&store, "owner-activity-refresh", 1).await?;
    for member in [&owner, &bystander, &subscriber] {
        store.join_board(member, board.board.id).await?;
    }

    let item = make_item(&store, board.board.id, None, "Refresh sources", 2)
        .await?
        .item;
    let assigned = store
        .set_owner(
            &at(&owner, 10),
            item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(assigned.value.owner_active_at, Some(Timestamp(10)));
    assert_eq!(assigned.value.owner_assigned_at, Some(Timestamp(10)));

    let label = store
        .create_label(
            &at(&owner, 10),
            board.board.id,
            board_core::NewLabel {
                name: LabelName::parse("activity")?,
                color: None,
                description: None,
                group: None,
                applies_to: LabelAppliesTo::Task,
            },
        )
        .await?
        .value;
    let pull_request = PullRequestRef::parse("acme/fleet-board#12")?;
    let link = Link {
        kind: LinkKind::Branch,
        target: LinkTarget::parse("feature/owner-activity")?,
        title: None,
    };
    let updated = store
        .update_item(
            &at(&owner, 11),
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Edited by owner")?),
                add_labels: vec![LabelRef::Id(label.id)],
                add_pull_requests: vec![pull_request],
                add_links: vec![link],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(updated.value.item.owner_active_at, Some(Timestamp(11)));

    let queued = status_id(&board, StatusCategory::Queued)?;
    let moved = store
        .move_item(
            &at(&owner, 12),
            item.id,
            MoveTo {
                status: queued,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(moved.value.owner_active_at, Some(Timestamp(12)));
    let active = status_id(&board, StatusCategory::Active)?;
    let done = status_id(&board, StatusCategory::Done)?;
    let other_done = store
        .create_status(
            &at(&creator, 12),
            board.board.id,
            ItemKind::Task,
            status_input("Archived", StatusCategory::Done)?,
            Some(done),
        )
        .await?
        .value
        .id;
    let mut clocks = Vec::new();
    for (transition, status) in [
        ("open to open", active),
        ("open to done", done),
        ("done to done", other_done),
        ("done to open", queued),
    ] {
        let moved = store
            .move_item(
                &at(&bystander, 13),
                item.id,
                MoveTo {
                    status,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
        assert_eq!(moved.value.status_id, status);
        clocks.push((
            transition,
            moved.value.owner_assigned_at,
            moved.value.owner_active_at,
        ));
    }
    let assigned_at = Some(Timestamp(10));
    let active_at = Some(Timestamp(12));
    assert_eq!(
        clocks,
        [
            ("open to open", assigned_at, active_at),
            ("open to done", assigned_at, active_at),
            ("done to done", assigned_at, active_at),
            ("done to open", Some(Timestamp(13)), active_at),
        ]
    );

    let added = store
        .add_subscribers(
            &at(&owner, 13),
            item.id,
            vec![subscriber_id],
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(added.value.owner_active_at, Some(Timestamp(13)));
    let removed = store
        .remove_subscribers(
            &at(&owner, 14),
            item.id,
            vec![subscriber_id],
            Precondition::default(),
        )
        .await?;
    assert_eq!(removed.value.owner_active_at, Some(Timestamp(14)));

    let non_owner_update = store
        .update_item(
            &at(&bystander, 15),
            item.id,
            ItemPatch {
                priority: Some(Priority::High),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        non_owner_update.value.item.owner_active_at,
        Some(Timestamp(14))
    );
    let before_non_owner_comment = non_owner_update.value.item.clone();
    let non_owner_comment = store
        .add_comment(
            &at(&bystander, 16),
            item.id,
            CommentBody::parse("A non-owner note")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        non_owner_comment.value.comment_count,
        before_non_owner_comment.comment_count + 1
    );
    assert_eq!(
        store.get_item(item.id).await?.value.card.owner_active_at,
        Some(Timestamp(14))
    );
    assert_eq!(
        store.get_item(item.id).await?.value.card.version,
        before_non_owner_comment.version
    );
    assert!(
        non_owner_comment
            .events
            .iter()
            .all(|event| { !matches!(&event.body, EventBody::OwnerActivity { .. }) })
    );

    let readded = store
        .add_subscribers(
            &at(&owner, 16),
            item.id,
            vec![subscriber_id],
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(readded.value.owner_active_at, Some(Timestamp(16)));

    let older_owner_write = store
        .update_item(
            &at(&owner, 15),
            item.id,
            ItemPatch {
                priority: Some(Priority::Low),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        older_owner_write.value.item.owner_active_at,
        Some(Timestamp(16))
    );

    let version = older_owner_write.value.item.version;
    let owner_comment = store
        .add_comment(
            &at(&owner, 17),
            item.id,
            CommentBody::parse("Owner comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(owner_comment.events.len(), 2);
    assert!(owner_comment.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerActivity { item_id, owner: event_owner, at }
            if *item_id == item.id && event_owner.id == owner_id && *at == Timestamp(17)
    )));
    let owner_progress = store
        .add_comment(
            &at(&owner, 17),
            item.id,
            CommentBody::parse("Owner progress")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(owner_progress.events.len(), 2);
    assert!(owner_progress.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerActivity { owner: event_owner, at, .. }
            if event_owner.id == owner_id && *at == Timestamp(17)
    )));
    let comment_result = store.get_item(item.id).await?.value;
    assert_eq!(comment_result.card.version, version);
    assert_eq!(
        comment_result.card.updated_at,
        older_owner_write.value.item.updated_at
    );
    assert_eq!(comment_result.card.owner_active_at, Some(Timestamp(17)));

    let subscriber_before_heartbeat = store.unread_count(subscriber_id).await?;
    let owner_before_heartbeat = store.unread_count(owner_id).await?;
    let bystander_before_heartbeat = store.unread_count(actor_id(&bystander)?).await?;
    let heartbeat = store.heartbeat_item(&at(&owner, 19), item.id).await?;
    assert_eq!(heartbeat.value.version, version);
    assert_eq!(heartbeat.value.updated_at, comment_result.card.updated_at);
    assert_eq!(heartbeat.value.owner_active_at, Some(Timestamp(19)));
    assert_eq!(heartbeat.events.len(), 1);
    assert!(matches!(
        &heartbeat.events[0].body,
        EventBody::OwnerActivity { item_id, .. } if *item_id == item.id
    ));
    let same_timestamp_heartbeat = store.heartbeat_item(&at(&owner, 19), item.id).await?;
    assert_eq!(same_timestamp_heartbeat.events.len(), 1);
    assert!(matches!(
        &same_timestamp_heartbeat.events[0].body,
        EventBody::OwnerActivity { item_id, at, .. }
            if *item_id == item.id && *at == Timestamp(19)
    ));
    assert_eq!(
        store.unread_count(subscriber_id).await?,
        subscriber_before_heartbeat,
        "owner_activity must not notify subscribers"
    );
    assert_eq!(
        store.unread_count(owner_id).await?,
        owner_before_heartbeat,
        "owner_activity must not notify its owner"
    );
    assert_eq!(
        store.unread_count(actor_id(&bystander)?).await?,
        bystander_before_heartbeat,
        "owner_activity must not notify other agents"
    );

    let before_rejected_heartbeat = store.get_item(item.id).await?.value.card;
    let before_head = store.head().await?;
    assert!(matches!(
        store.heartbeat_item(&at(&bystander, 20), item.id).await,
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: Some(current) }))
            if current.id == owner_id
    ));
    assert_eq!(store.head().await?, before_head);
    assert_eq!(
        store.get_item(item.id).await?.value.card,
        before_rejected_heartbeat
    );

    let history = store.item_history(item.id, PageRequest::first()).await?;
    assert!(
        history
            .items
            .iter()
            .all(|event| !matches!(&event.body, EventBody::OwnerActivity { .. }))
    );
    let history_since = store
        .item_history_since(item.id, None, PageRequest::first())
        .await?;
    assert!(
        history_since
            .items
            .iter()
            .all(|event| !matches!(&event.body, EventBody::OwnerActivity { .. }))
    );
    let activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(item.id),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        activity
            .items
            .iter()
            .all(|event| !matches!(&event.body, EventBody::OwnerActivity { .. }))
    );

    let transferred = store
        .set_owner(
            &at(&owner, 26),
            item.id,
            SetOwner {
                owner: Some(actor_id(&bystander)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(transferred.value.owner_active_at, None);
    assert_eq!(transferred.value.owner_assigned_at, Some(Timestamp(26)));
    assert!(transferred.events.iter().any(|event| matches!(
        &event.body, EventBody::OwnerChanged { item, .. }
            if item.owner_active_at.is_none() && item.owner_assigned_at == Some(Timestamp(26))
    )));
    let released = store
        .release_item(
            &at(&bystander, 27),
            item.id,
            ReleaseItem {
                to_status: Some(status_id(&board, StatusCategory::Backlog)?),
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(released.value.owner_active_at, None);
    assert_eq!(released.value.owner_assigned_at, None);

    let cleared_item = make_item(&store, board.board.id, None, "Clear owner", 28)
        .await?
        .item;
    store
        .set_owner(
            &at(&owner, 29),
            cleared_item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let cleared = store
        .set_owner(
            &at(&owner, 30),
            cleared_item.id,
            SetOwner::default(),
            Precondition::default(),
        )
        .await?;
    assert_eq!(cleared.value.owner_active_at, None);
    assert_eq!(cleared.value.owner_assigned_at, None);

    let claimed_item = make_item(&store, board.board.id, None, "Claim activity", 21)
        .await?
        .item;
    let claimed = store
        .claim_item(
            &at(&owner, 22),
            claimed_item.id,
            ClaimItem {
                owner: owner_id,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(claimed.value.owner_active_at, Some(Timestamp(22)));
    assert_eq!(claimed.value.owner_assigned_at, Some(Timestamp(22)));
    store
        .move_item(
            &at(&owner, 23),
            claimed_item.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let reopened = store
        .claim_item(
            &at(&bystander, 24),
            claimed_item.id,
            ClaimItem {
                owner: owner_id,
                to_status: None,
                message: None,
                steal: false,
                reopen: true,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(reopened.value.owner_assigned_at, Some(Timestamp(24)));
    assert_eq!(reopened.value.owner_liveness_at(), Some(Timestamp(24)));
    assert_eq!(reopened.value.owner_active_at, Some(Timestamp(23)));
    let delegated = store
        .claim_item(
            &at(&owner, 25),
            claimed_item.id,
            ClaimItem {
                owner: actor_id(&bystander)?,
                to_status: None,
                message: None,
                steal: true,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(delegated.value.owner_assigned_at, Some(Timestamp(25)));
    assert_eq!(delegated.value.owner_active_at, None);
    let returned = store
        .set_owner(
            &at(&bystander, 26),
            claimed_item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(returned.value.owner_assigned_at, Some(Timestamp(26)));
    assert_eq!(returned.value.owner_active_at, None);

    for (actor, new_owner, now, steal) in [
        (&owner, owner_id, 28, false),
        (&bystander, actor_id(&bystander)?, 30, true),
    ] {
        store
            .move_item(
                &at(&owner, now - 1),
                claimed_item.id,
                MoveTo {
                    status: done,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
        let reopened = store
            .claim_item(
                &at(actor, now),
                claimed_item.id,
                ClaimItem {
                    owner: new_owner,
                    to_status: None,
                    message: None,
                    steal,
                    reopen: true,
                },
                Precondition::default(),
            )
            .await?;
        assert_eq!(reopened.value.owner_assigned_at, Some(Timestamp(now)));
        assert_eq!(reopened.value.owner_active_at, Some(Timestamp(now)));
    }

    let queued_item = make_item(
        &store,
        board.board.id,
        Some(queued),
        "Claim next activity",
        23,
    )
    .await?
    .item;
    let next = store
        .claim_next_task(
            &at(&owner, 24),
            ClaimNext {
                board: board.board.id,
                owner: board_core::ClaimNextOwner::Unowned(owner_id),
                from: vec![queued],
                to_status: None,
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: false,
            },
        )
        .await?;
    let next_item = next
        .value
        .ok_or_else(|| StoreError::Internal("claim_next did not return its queued task".into()))?;
    assert_eq!(next_item.id, queued_item.id);
    assert_eq!(next_item.owner_active_at, Some(Timestamp(24)));

    let mut new_owned = item_input(
        board.board.id,
        None,
        "Create with owner",
        Position::Bottom,
        None,
        None,
    )?;
    new_owned.owner = Some(owner_id);
    let created = store
        .create_item(&at(&creator, 25), new_owned, None)
        .await?;
    assert_eq!(created.value.item.owner_active_at, None);
    assert_eq!(created.value.item.owner_assigned_at, Some(Timestamp(25)));

    // A board-wide side effect is not the owner acting on the item: deleting
    // a label the owned item carries bumps its version, not its activity.
    let side_label = store
        .create_label(
            &at(&owner, 26),
            board.board.id,
            board_core::NewLabel {
                name: LabelName::parse("activity-side")?,
                color: None,
                description: None,
                group: None,
                applies_to: LabelAppliesTo::Task,
            },
        )
        .await?
        .value;
    let labelled = store
        .update_item(
            &at(&owner, 26),
            created.value.item.id,
            ItemPatch {
                add_labels: vec![LabelRef::Id(side_label.id)],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?
        .value;
    assert_eq!(labelled.item.owner_active_at, Some(Timestamp(26)));
    store.delete_label(&at(&owner, 27), side_label.id).await?;
    let after_delete = store.get_item(labelled.item.id).await?.value.card;
    assert!(after_delete.version > labelled.item.version);
    assert_eq!(after_delete.owner_active_at, Some(Timestamp(26)));
    Ok(())
}

async fn create_linked_item(
    store: &dyn Store,
    creator: &WriteCtx,
    board: board_core::BoardId,
    title: &str,
    reference: &PullRequestRef,
    now: i64,
) -> CaseResult<ItemCard> {
    let mut input = item_input(board, None, title, Position::Bottom, None, None)?;
    input.pull_requests.push(reference.clone());
    Ok(store
        .create_item(&at(creator, now), input, None)
        .await?
        .value
        .item)
}

async fn list_all(store: &dyn Store, query: board_core::ItemQuery) -> CaseResult<Vec<ItemCard>> {
    let mut after = None;
    let mut items = Vec::new();
    loop {
        let page = store
            .list_items(query.clone(), PageRequest { limit: 1, after })
            .await?;
        items.extend(page.items);
        after = page.next;
        if after.is_none() {
            return Ok(items);
        }
    }
}

async fn find_all(store: &dyn Store, query: FindItemsQuery) -> CaseResult<Vec<ItemCard>> {
    let mut after = None;
    let mut items = Vec::new();
    loop {
        let page = store
            .find_items(query.clone(), PageRequest { limit: 1, after })
            .await?;
        items.extend(page.items);
        after = page.next;
        if after.is_none() {
            return Ok(items);
        }
    }
}

/// Stale and owner-state filters use the same keyset ordering for list and find.
pub async fn owner_activity_queries_contract(store: Arc<dyn Store>) -> CaseResult {
    activity_queries(store, true).await
}

/// The list half of the queries contract, for a store without `find_items`.
#[doc(hidden)]
pub async fn owner_activity_list_contract(store: Arc<dyn Store>) -> CaseResult {
    activity_queries(store, false).await
}

async fn activity_queries(store: Arc<dyn Store>, find: bool) -> CaseResult {
    let creator = context(store.as_ref(), 1).await?;
    let first_owner = context_as(store.as_ref(), "activity-query-first", 1).await?;
    let second_owner = context_as(store.as_ref(), "activity-query-second", 1).await?;
    let disabled = context_as(store.as_ref(), "activity-query-disabled", 1).await?;
    let first_id = actor_id(&first_owner)?;
    let second_id = actor_id(&second_owner)?;
    let board = make_board(&store, "owner-activity-queries", 1).await?;
    for member in [&first_owner, &second_owner] {
        store.join_board(member, board.board.id).await?;
    }
    let reference = PullRequestRef::parse("acme/activity#42")?;
    let old = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Oldest",
        &reference,
        2,
    )
    .await?;
    let tie_a = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Tie A",
        &reference,
        3,
    )
    .await?;
    let tie_b = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Tie B",
        &reference,
        4,
    )
    .await?;
    let recent = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Recent",
        &reference,
        5,
    )
    .await?;
    let unowned = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Unowned",
        &reference,
        6,
    )
    .await?;
    for (item, owner, now) in [
        (&old, first_id, 5),
        (&tie_a, first_id, 10),
        (&tie_b, second_id, 10),
        (&recent, second_id, 35),
    ] {
        let assigned = store
            .set_owner(
                &at(&creator, now),
                item.id,
                SetOwner {
                    owner: Some(owner),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await?;
        assert_eq!(assigned.value.owner_active_at, None);
        assert_eq!(assigned.value.owner_assigned_at, Some(Timestamp(now)));
    }
    // A backwards wall-clock adjustment cannot make a fresh assignment stale.
    let beat = store
        .heartbeat_item(&at(&second_owner, 29), recent.id)
        .await?;
    assert_eq!(beat.value.owner_active_at, Some(Timestamp(29)));
    assert_eq!(beat.value.owner_liveness_at(), Some(Timestamp(35)));

    let mut stale_rank = super::item_query(
        board.board.id,
        Some(status_id(&board, StatusCategory::Backlog)?),
    );
    stale_rank.active_before = Some(Timestamp(30));
    stale_rank.owner_state = Some(AgentState::Active);
    let stale_rank_items = list_all(store.as_ref(), stale_rank).await?;
    assert_eq!(stale_rank_items.len(), 3);
    assert!(!stale_rank_items.iter().any(|item| item.id == unowned.id));
    assert!(!stale_rank_items.iter().any(|item| item.id == recent.id));
    let mut on_boundary = super::item_query(board.board.id, None);
    on_boundary.active_before = Some(Timestamp(5));
    assert_eq!(list_all(store.as_ref(), on_boundary).await?, []);

    let mut list_activity = super::item_query(board.board.id, None);
    list_activity.sort = ItemSort::Activity;
    let mut tied = [tie_a.clone(), tie_b.clone()];
    tied.sort_by_key(|item| item.id.to_string());
    let expected = vec![old.id, tied[0].id, tied[1].id, recent.id, unowned.id];
    let actual = list_all(store.as_ref(), list_activity.clone()).await?;
    assert_eq!(
        actual.iter().map(|item| item.id).collect::<Vec<_>>(),
        expected
    );

    let mut stale_activity = list_activity.clone();
    stale_activity.active_before = Some(Timestamp(30));
    stale_activity.owner_state = Some(AgentState::Active);
    assert_eq!(
        list_all(store.as_ref(), stale_activity.clone())
            .await?
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        expected[..3].to_vec()
    );
    let mut active_only = super::item_query(board.board.id, None);
    active_only.owner_state = Some(AgentState::Active);
    assert_eq!(list_all(store.as_ref(), active_only).await?.len(), 4);
    let repo = RepoRef::parse("acme/activity")?;
    if find {
        let find_stale = FindItemsQuery {
            selector: Some(FindItemsSelector::Repo(repo.clone())),
            active_before: Some(Timestamp(30)),
            owner_state: Some(AgentState::Active),
            search: crate::ItemSearch::default(),
            sort: ItemSort::Activity,
            kind: None,
            prefer_board: None,
        };
        assert_eq!(
            find_all(store.as_ref(), find_stale.clone())
                .await?
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            expected[..3].to_vec()
        );
        let find_all_activity = FindItemsQuery {
            selector: Some(FindItemsSelector::Repo(repo.clone())),
            active_before: None,
            owner_state: None,
            search: crate::ItemSearch::default(),
            sort: ItemSort::Activity,
            kind: None,
            prefer_board: None,
        };
        assert_eq!(
            find_all(store.as_ref(), find_all_activity)
                .await?
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            expected
        );
        let find_stale_anywhere = FindItemsQuery {
            selector: None,
            active_before: Some(Timestamp(30)),
            owner_state: Some(AgentState::Active),
            search: crate::ItemSearch::default(),
            sort: ItemSort::Activity,
            kind: None,
            prefer_board: None,
        };
        assert_eq!(
            find_all(store.as_ref(), find_stale_anywhere)
                .await?
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            expected[..3].to_vec()
        );
        let find_active_anywhere = FindItemsQuery {
            selector: None,
            active_before: None,
            owner_state: Some(AgentState::Active),
            search: crate::ItemSearch::default(),
            sort: ItemSort::Rank,
            kind: None,
            prefer_board: None,
        };
        assert_eq!(
            find_all(store.as_ref(), find_active_anywhere).await?.len(),
            4
        );
    }
    let disabled_item = create_linked_item(
        store.as_ref(),
        &creator,
        board.board.id,
        "Owner disabled",
        &reference,
        36,
    )
    .await?;
    store.join_board(&disabled, board.board.id).await?;
    store
        .set_owner(
            &at(&disabled, 37),
            disabled_item.id,
            SetOwner {
                owner: Some(actor_id(&disabled)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .disable_agent(&admin(40), actor_id(&disabled)?)
        .await?;
    let mut disabled_only = super::item_query(board.board.id, None);
    disabled_only.owner_state = Some(AgentState::Disabled);
    assert_eq!(
        list_all(store.as_ref(), disabled_only).await?,
        Vec::<ItemCard>::new()
    );
    if find {
        let find_disabled = FindItemsQuery {
            selector: Some(FindItemsSelector::Repo(repo)),
            active_before: Some(Timestamp(40)),
            owner_state: Some(AgentState::Disabled),
            search: crate::ItemSearch::default(),
            sort: ItemSort::Activity,
            kind: None,
            prefer_board: None,
        };
        assert_eq!(
            find_all(store.as_ref(), find_disabled).await?,
            Vec::<ItemCard>::new()
        );
    }
    Ok(())
}

/// Disabling an owner releases every claim and notifies active subscribers once per item.
pub async fn disable_agent_releases_owned_items_contract(store: Arc<dyn Store>) -> CaseResult {
    let creator = context(store.as_ref(), 1).await?;
    let owner = context_as(store.as_ref(), "activity-disabled-owner", 1).await?;
    let subscriber = context_as(store.as_ref(), "activity-disable-subscriber", 1).await?;
    let owner_id = actor_id(&owner)?;
    let subscriber_id = actor_id(&subscriber)?;
    let board = make_board(&store, "owner-activity-disable", 1).await?;
    store.join_board(&owner, board.board.id).await?;

    let claimed_item = make_item(&store, board.board.id, None, "Claimed before disable", 2)
        .await?
        .item;
    store
        .claim_item(
            &at(&owner, 3),
            claimed_item.id,
            ClaimItem {
                owner: owner_id,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    let assigned_item = make_item(&store, board.board.id, None, "Assigned before disable", 4)
        .await?
        .item;
    store
        .set_owner(
            &at(&creator, 5),
            assigned_item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    for item in [claimed_item.id, assigned_item.id] {
        store
            .add_subscribers(
                &at(&creator, 6),
                item,
                vec![subscriber_id],
                None,
                Precondition::default(),
            )
            .await?;
    }
    store.mark_read(&owner, None).await?;
    store.mark_read(&subscriber, None).await?;
    let before = [
        store.get_item(claimed_item.id).await?.value.card,
        store.get_item(assigned_item.id).await?.value.card,
    ];

    assert_eq!(before[0].owner_assigned_at, Some(Timestamp(3)));
    assert_eq!(before[1].owner_assigned_at, Some(Timestamp(5)));

    let disabled = store.disable_agent(&admin(20), owner_id).await?;
    assert_eq!(disabled.value.state, AgentState::Disabled);
    let releases = disabled
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemReleased {
                item,
                previous_owner,
                reason,
                message,
                ..
            } => Some((item, previous_owner, reason, message)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(releases.len(), 2);
    for previous in &before {
        let after = store.get_item(previous.id).await?.value.card;
        assert_eq!(after.owner, None);
        assert_eq!(after.claimed_at, None);
        assert_eq!(after.owner_active_at, None);
        assert_eq!(after.owner_assigned_at, None);
        assert_eq!(after.status_id, previous.status_id);
        assert_eq!(after.version, previous.version + 1);
        assert!(releases.iter().any(|(item, old_owner, reason, message)| {
            item.id == previous.id
                && item.owner.is_none()
                && item.claimed_at.is_none()
                && item.owner_active_at.is_none()
                && item.owner_assigned_at.is_none()
                && item.status_id == previous.status_id
                && item.version == previous.version + 1
                && old_owner.id == owner_id
                && *reason == &Some(HandOffReason::AgentDisabled)
                && message.is_none()
        }));
        let history = store
            .item_history(previous.id, PageRequest::first())
            .await?;
        assert!(history.items.iter().any(|event| matches!(
            &event.body,
            EventBody::ItemReleased {
                reason: Some(HandOffReason::AgentDisabled),
                previous_owner,
                ..
            } if previous_owner.id == owner_id
        )));
    }
    assert_eq!(
        disabled.events.len(),
        3,
        "two releases and one agent update"
    );

    let subscriber_notices = store
        .list_inbox(
            subscriber_id,
            InboxFilter {
                unread_only: true,
                topic: Some(Topic::Owner),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(subscriber_notices.items.len(), 2);
    assert!(
        subscriber_notices
            .items
            .iter()
            .all(|notice| notice.topic == Some(Topic::Owner))
    );
    let disabled_owner_notices = store
        .list_inbox(
            owner_id,
            InboxFilter {
                unread_only: true,
                topic: Some(Topic::Owner),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        disabled_owner_notices.items,
        Vec::<board_core::Message>::new()
    );
    Ok(())
}

/// A keyed heartbeat retry replays its card and event instead of writing again.
pub async fn heartbeat_idempotency_contract(store: Arc<dyn Store>) -> CaseResult {
    let owner = context_as(store.as_ref(), "activity-idempotent-owner", 1).await?;
    let owner_id = actor_id(&owner)?;
    let board = make_board(&store, "owner-activity-idempotent", 1).await?;
    store.join_board(&owner, board.board.id).await?;
    let item = make_item(&store, board.board.id, None, "Heartbeat retry", 2)
        .await?
        .item;
    store
        .set_owner(
            &at(&owner, 3),
            item.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let mut first_ctx = at(&owner, 10);
    first_ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("owner-heartbeat-retry")?,
        method: "heartbeat_item".into(),
        fingerprint: Fingerprint::from_bytes([71; 32]),
    });
    let first = store.heartbeat_item(&first_ctx, item.id).await?;
    assert!(!first.replayed);
    assert!(first.value.status_category.is_some());
    assert_eq!(first.events.len(), 1);
    assert!(matches!(
        &first.events[0].body,
        EventBody::OwnerActivity { item_id, .. } if *item_id == item.id
    ));
    let head = store.head().await?;
    let retry = store.heartbeat_item(&at(&first_ctx, 20), item.id).await?;
    assert!(retry.replayed);
    assert_eq!(retry.events, Vec::<Arc<board_core::Event>>::new());
    assert_eq!(retry.value, first.value);
    assert_eq!(retry.cursor, first.cursor);
    assert_eq!(store.head().await?, head);
    assert_eq!(retry.value.owner_active_at, Some(Timestamp(10)));
    Ok(())
}

/// A steal always wins the liveness timestamp if a heartbeat races it.
pub async fn heartbeat_steal_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let creator = context(store.as_ref(), 1).await?;
    let old_owner = context_as(store.as_ref(), "activity-race-old", 1).await?;
    let new_owner = context_as(store.as_ref(), "activity-race-new", 1).await?;
    let old_id = actor_id(&old_owner)?;
    let new_id = actor_id(&new_owner)?;
    let board = make_board(&store, "owner-activity-race", 1).await?;
    for member in [&old_owner, &new_owner] {
        store.join_board(member, board.board.id).await?;
    }
    let mut input = item_input(
        board.board.id,
        None,
        "Heartbeat racing a steal",
        Position::Bottom,
        None,
        None,
    )?;
    input.owner = Some(old_id);
    let item = store
        .create_item(&at(&creator, 3), input, None)
        .await?
        .value
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let heartbeat_store = Arc::clone(&store);
    let heartbeat_barrier = Arc::clone(&barrier);
    let heartbeat_ctx = at(&old_owner, 10);
    let heartbeat = async move {
        heartbeat_barrier.wait().await;
        heartbeat_store
            .heartbeat_item(&heartbeat_ctx, item.id)
            .await
    };
    let steal_store = Arc::clone(&store);
    let steal_barrier = Arc::clone(&barrier);
    let steal_ctx = at(&new_owner, 11);
    let steal = async move {
        steal_barrier.wait().await;
        steal_store
            .claim_item(
                &steal_ctx,
                item.id,
                ClaimItem {
                    owner: new_id,
                    to_status: None,
                    message: None,
                    steal: true,
                    reopen: false,
                },
                Precondition::default(),
            )
            .await
    };
    let (heartbeat_result, steal_result) = tokio::join!(heartbeat, steal);
    let stolen = steal_result?;
    assert_eq!(
        stolen.value.owner.as_ref().map(|owner| owner.id),
        Some(new_id)
    );
    assert_eq!(stolen.value.owner_active_at, Some(Timestamp(11)));
    match heartbeat_result {
        Ok(landed) => {
            assert_eq!(
                landed.value.owner.as_ref().map(|owner| owner.id),
                Some(old_id)
            );
            assert_eq!(landed.value.owner_active_at, Some(Timestamp(10)));
            let heartbeat_seq = landed
                .events
                .iter()
                .find(|event| matches!(&event.body, EventBody::OwnerActivity { .. }))
                .map(|event| event.seq)
                .ok_or_else(|| StoreError::Internal("heartbeat event is missing".into()))?;
            let steal_seq = stolen
                .events
                .iter()
                .find(|event| matches!(&event.body, EventBody::ItemClaimed { .. }))
                .map(|event| event.seq)
                .ok_or_else(|| StoreError::Internal("steal event is missing".into()))?;
            assert!(heartbeat_seq < steal_seq);
        }
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: Some(current),
        })) => assert_eq!(current.id, new_id),
        Err(error) => return Err(error),
    }
    let final_card = store.get_item(item.id).await?.value.card;
    assert_eq!(
        final_card.owner.as_ref().map(|owner| owner.id),
        Some(new_id)
    );
    assert_eq!(final_card.owner_active_at, Some(Timestamp(11)));
    Ok(())
}

/// The client surface of a write is stamped on the events the write
/// emits and on its comment, in the same transaction, and every read returns
/// it; a write without one (an internal write, an older client) records none.
pub async fn write_surface_contract(store: Arc<dyn Store>) -> CaseResult {
    let writer_stop = store.writer_stop();
    let creator = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "write-surface", 1).await?;
    let item = make_item(&store, board.board.id, None, "Surfaced", 2)
        .await?
        .item;
    let web = WriteCtx {
        surface: Some(Surface::Web),
        ..at(&creator, 3)
    };
    let updated = store
        .update_item(
            &web,
            item.id,
            ItemPatch {
                priority: Some(Priority::High),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_ne!(updated.events.len(), 0);
    assert!(!writer_stop.is_some_and(|stop| *stop.borrow()));
    assert!(
        updated
            .events
            .iter()
            .all(|event| event.surface == Some(Surface::Web))
    );
    let cli = WriteCtx {
        surface: Some(Surface::Cli),
        ..at(&creator, 4)
    };
    let comment = store
        .add_comment(
            &cli,
            item.id,
            CommentBody::parse("From the CLI")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(comment.value.comment.surface, Some(Surface::Cli));

    let history = store.item_history(item.id, PageRequest::first()).await?;
    let surface_of = |kind: &str| {
        history
            .items
            .iter()
            .find(|event| event.body.kind().as_str() == kind)
            .map(|event| event.surface)
    };
    assert_eq!(surface_of("item_created"), Some(None));
    assert_eq!(surface_of("item_updated"), Some(Some(Surface::Web)));
    assert_eq!(surface_of("comment_added"), Some(Some(Surface::Cli)));
    let added = history
        .items
        .iter()
        .find_map(|event| match &event.body {
            EventBody::CommentAdded { comment, .. } => Some(comment.surface),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("comment_added missing".into()))?;
    assert_eq!(added, Some(Surface::Cli));
    let comments = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(
        comments.items.iter().map(|c| c.surface).collect::<Vec<_>>(),
        [Some(Surface::Cli)]
    );

    // A keyed retry from another surface replays the first write: its
    // surface stays the first one, and the retry writes nothing.
    let key = Idempotency {
        key: IdempotencyKey::parse("surface-keyed-retry")?,
        method: "add_comment".into(),
        fingerprint: Fingerprint::from_bytes([34; 32]),
    };
    let first = store
        .add_comment(
            &WriteCtx {
                idempotency: Some(key.clone()),
                surface: Some(Surface::Mcp),
                ..at(&creator, 5)
            },
            item.id,
            CommentBody::parse("Keyed")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let retry = store
        .add_comment(
            &WriteCtx {
                idempotency: Some(key),
                surface: Some(Surface::Web),
                ..at(&creator, 6)
            },
            item.id,
            CommentBody::parse("Keyed")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert!(retry.replayed);
    assert_eq!(retry.events.len(), 0);
    assert_eq!(retry.value.comment.id, first.value.comment.id);
    assert_eq!(retry.value.comment.surface, Some(Surface::Mcp));

    // A surface from a newer version is stored as `api`: the column's
    // CHECK takes only the five names, so the write never fails on it.
    let newer = store
        .update_item(
            &WriteCtx {
                surface: Some(Surface::Unknown),
                ..at(&creator, 7)
            },
            item.id,
            ItemPatch {
                priority: Some(Priority::Low),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(
        newer
            .events
            .iter()
            .all(|event| event.surface == Some(Surface::Api))
    );
    Ok(())
}
