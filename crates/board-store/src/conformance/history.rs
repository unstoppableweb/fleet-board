use super::{
    CaseResult, context, context_as, context_with_idempotency, item_input, make_board, make_item,
    owner, task_id,
};
use crate::{ActivityQuery, Store, StoreError, WriteCtx};
use board_core::{
    ActivityKind, ActivityScope, ActivitySince, AgentLookup, AgentRef, BoardRef, Color, Cursor,
    Event, EventBody, HandOffReason, ItemChange, ItemId, ItemRef, LabelAppliesTo, LabelName, Link,
    PageRequest, Priority, StatusSnapshot, StoreId, Timestamp,
    input::{ItemPatch, NewItem, Position, Precondition, SetOwner},
};
use std::{collections::HashSet, sync::Arc};

fn item_updated_changes(event: &Event) -> CaseResult<&[ItemChange]> {
    match &event.body {
        EventBody::ItemUpdated {
            changes: Some(changes),
            ..
        } => Ok(changes),
        _ => Err(StoreError::Internal(
            "history contract expected item_updated changes".into(),
        )),
    }
}

fn item_updated_event(events: &[Arc<Event>]) -> CaseResult<&Event> {
    events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .map(AsRef::as_ref)
        .ok_or_else(|| StoreError::Internal("history contract expected item_updated".into()))
}

fn status_snapshot(status: &board_core::Status) -> StatusSnapshot {
    StatusSnapshot {
        id: status.id,
        name: status.name.clone(),
        category: status.category,
    }
}

fn status_transition_changes(event: &Event) -> Option<&[ItemChange]> {
    match &event.body {
        EventBody::ItemMoved { changes, .. }
        | EventBody::ItemClaimed { changes, .. }
        | EventBody::ItemReleased { changes, .. } => changes.as_deref(),
        _ => None,
    }
}

fn assert_status_transition(
    events: &[Arc<Event>],
    item_id: ItemId,
    from: &board_core::Status,
    to: &board_core::Status,
) -> CaseResult {
    let transition = events
        .iter()
        .find(|event| {
            matches!(
                &event.body,
                EventBody::ItemMoved { item, .. }
                    | EventBody::ItemClaimed { item, .. }
                    | EventBody::ItemReleased { item, .. }
                    if item.id == item_id
            )
        })
        .map(AsRef::as_ref)
        .ok_or_else(|| StoreError::Internal("missing status transition event".into()))?;
    let (EventBody::ItemMoved {
        item: changed_card,
        from_status,
        changes,
        ..
    }
    | EventBody::ItemClaimed {
        item: changed_card,
        from_status,
        changes,
        ..
    }
    | EventBody::ItemReleased {
        item: changed_card,
        from_status,
        changes,
        ..
    }) = &transition.body
    else {
        return Err(StoreError::Internal(
            "invalid status transition event".into(),
        ));
    };
    assert_eq!(transition.item, Some(item_id));
    assert_eq!(*from_status, from.id);
    assert_eq!(changed_card.status_id, to.id);
    let changes = changes
        .as_deref()
        .ok_or_else(|| StoreError::Internal("status transition has no change values".into()))?;
    assert_eq!(
        changes,
        &[ItemChange::Status {
            from: status_snapshot(from),
            to: status_snapshot(to),
        }]
    );
    Ok(())
}

fn actor_ref(ctx: &WriteCtx) -> CaseResult<AgentRef> {
    match &ctx.actor {
        board_core::ActorRef::Agent { agent, .. }
        | board_core::ActorRef::LocalAdminOnBehalfOf { agent } => Ok(agent.clone()),
        board_core::ActorRef::LocalAdmin => Err(StoreError::Unauthorized),
    }
}

fn project_id(item: ItemId) -> CaseResult<board_core::ProjectId> {
    match item {
        ItemId::Project(id) => Ok(id),
        ItemId::Task(_) => Err(StoreError::Internal(
            "history contract expected a project".into(),
        )),
    }
}

fn project_input(board: board_core::BoardId, title: &str) -> CaseResult<NewItem> {
    let mut input = item_input(board, None, title, Position::Bottom, None, None)?;
    input.kind = board_core::ItemKind::Project;
    Ok(input)
}

fn query(
    scope: ActivityScope,
    kinds: Vec<ActivityKind>,
    since: Option<ActivitySince>,
) -> ActivityQuery {
    ActivityQuery {
        scope,
        kinds,
        since,
        filters: board_core::ActivityFilters::default(),
    }
}

fn page_request(limit: u32, after: Option<board_core::PageToken>) -> PageRequest {
    PageRequest { limit, after }
}

async fn activity_all(store: &dyn Store, scope: ActivityScope) -> CaseResult<Vec<Event>> {
    let result = store
        .activity(query(scope, Vec::new(), None), PageRequest::first())
        .await?;
    Ok(result.items)
}

async fn collect_activity(
    store: &dyn Store,
    query: ActivityQuery,
    limit: u32,
) -> CaseResult<Vec<Event>> {
    let mut after = None;
    let mut items = Vec::new();
    loop {
        let page = store
            .activity(query.clone(), page_request(limit, after))
            .await?;
        items.extend(page.items);
        after = page.next;
        if after.is_none() {
            return Ok(items);
        }
    }
}

/// Records before/after values for scalar, set, and reference item fields.
pub async fn item_change_values_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "history-values", 1).await?;
    let project_a = store
        .create_item(&ctx, project_input(board.board.id, "Project A")?, None)
        .await?
        .value
        .item;
    let project_b = store
        .create_item(
            &context(store.as_ref(), 2).await?,
            project_input(board.board.id, "Project B")?,
            None,
        )
        .await?
        .value
        .item;
    let parent_a = make_item(&store, board.board.id, None, "Parent A", 3)
        .await?
        .item;
    let parent_b = make_item(&store, board.board.id, None, "Parent B", 4)
        .await?
        .item;
    let old_label = store
        .create_label(
            &context(store.as_ref(), 5).await?,
            board.board.id,
            board_core::input::NewLabel {
                name: LabelName::parse("Old")?,
                color: Some(Color::parse("#112233")?),
                description: None,
                group: None,
                applies_to: LabelAppliesTo::Any,
            },
        )
        .await?
        .value;
    let new_label = store
        .create_label(
            &context(store.as_ref(), 6).await?,
            board.board.id,
            board_core::input::NewLabel {
                name: LabelName::parse("New")?,
                color: Some(Color::parse("#aabbcc")?),
                description: None,
                group: None,
                applies_to: LabelAppliesTo::Any,
            },
        )
        .await?
        .value;
    let old_pr = board_core::PullRequestRef::parse("Owner/Repo#7")?;
    let new_pr = board_core::PullRequestRef::parse("OWNER/REPO#8")?;
    let old_link = Link::parse_pair("branch=old-branch")?;
    let new_link = Link::parse_pair("url=https://example.invalid/change")?;
    let mut input = item_input(
        board.board.id,
        Some(board.task_statuses[0].id),
        "Before title",
        Position::Bottom,
        Some(task_id(parent_a.id)?),
        None,
    )?;
    input.description = board_core::Description::parse("before description")?;
    input.priority = Priority::Low;
    input.project = Some(project_id(project_a.id)?);
    input.labels = vec![board_core::LabelRef::Id(old_label.id)];
    input.pull_requests = vec![old_pr.clone()];
    input.links = vec![old_link.clone()];
    let item = store.create_item(&ctx, input, None).await?.value.item;

    let patch = ItemPatch {
        title: Some(board_core::ItemTitle::parse("After title")?),
        description: Some(board_core::Description::parse("after description")?),
        priority: Some(Priority::Urgent),
        add_labels: vec![board_core::LabelRef::Id(new_label.id)],
        remove_labels: vec![board_core::LabelRef::Id(old_label.id)],
        add_links: vec![new_link.clone()],
        remove_links: vec![old_link.clone()],
        add_pull_requests: vec![new_pr.clone()],
        remove_pull_requests: vec![old_pr.clone()],
        project: Some(Some(project_id(project_b.id)?)),
        parent: Some(Some(task_id(parent_b.id)?)),
        ..ItemPatch::default()
    };
    let changed = store
        .update_item(
            &context(store.as_ref(), 10).await?,
            item.id,
            patch.clone(),
            Precondition::default(),
        )
        .await?;
    let event = item_updated_event(&changed.events)?;
    let changes = item_updated_changes(event)?;
    assert!(changes.iter().any(|change| matches!(
        change,
        ItemChange::Priority {
            from: Priority::Low,
            to: Priority::Urgent
        }
    )));
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::Title { from, to }
            if from == "Before title" && to == "After title"
    )));
    assert!(
        changes
            .iter()
            .any(|change| matches!(change, ItemChange::Description { revision: 2 }))
    );
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::ProjectId { from: Some(from), to: Some(to) }
            if from.id == project_a.id
                && from.number == project_a.number
                && from.title.to_string() == "Project A"
                && to.id == project_b.id
                && to.number == project_b.number
                && to.title.to_string() == "Project B"
    )));
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::ParentId { from: Some(from), to: Some(to) }
            if from.id == parent_a.id
                && from.number == parent_a.number
                && from.title.to_string() == "Parent A"
                && to.id == parent_b.id
                && to.number == parent_b.number
                && to.title.to_string() == "Parent B"
    )));
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::Labels { added, removed }
            if added.len() == 1
                && added[0].id == new_label.id
                && added[0].name.to_string() == "New"
                && added[0].color == new_label.color
                && removed.len() == 1
                && removed[0].id == old_label.id
                && removed[0].name.to_string() == "Old"
                && removed[0].color == old_label.color
    )));
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::PullRequests { added, removed }
            if added == &["owner/repo#8"] && removed == &["owner/repo#7"]
    )));
    assert!(changes.iter().any(|change| matches!(change,
        ItemChange::Links { added, removed }
            if added == &["url=https://example.invalid/change"]
                && removed == &["branch=old-branch"]
    )));

    let before_no_op = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items
        .len();
    let no_op = store
        .update_item(
            &context(store.as_ref(), 11).await?,
            item.id,
            patch,
            Precondition::default(),
        )
        .await?;
    assert_eq!(no_op.events.len(), 0);
    assert_eq!(
        store
            .item_history(item.id, PageRequest::first())
            .await?
            .items
            .len(),
        before_no_op
    );

    let moved = store
        .move_item(
            &context(store.as_ref(), 12).await?,
            item.id,
            board_core::input::MoveTo {
                status: board.task_statuses[1].id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(moved.events.len(), 1);
    assert!(moved.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemMoved { item: card, from_status, .. }
            if *from_status == board.task_statuses[0].id
                && card.status_id == board.task_statuses[1].id
    )));
    assert_status_transition(
        &moved.events,
        item.id,
        &board.task_statuses[0],
        &board.task_statuses[1],
    )?;

    let renamed_backlog = store
        .update_status(
            &context(store.as_ref(), 13).await?,
            board.task_statuses[0].id,
            board_core::StatusPatch {
                name: Some(board_core::StatusName::parse("Backlog renamed")?),
                category: Some(board_core::StatusCategory::Blocked),
                ..board_core::StatusPatch::default()
            },
        )
        .await?
        .value;
    let renamed_queued = store
        .update_status(
            &context(store.as_ref(), 14).await?,
            board.task_statuses[1].id,
            board_core::StatusPatch {
                name: Some(board_core::StatusName::parse("Queued renamed")?),
                category: Some(board_core::StatusCategory::Review),
                ..board_core::StatusPatch::default()
            },
        )
        .await?
        .value;
    store
        .delete_status(
            &context(store.as_ref(), 15).await?,
            renamed_backlog.id,
            Some(renamed_queued.id),
        )
        .await?;
    let deleted_queued = store
        .delete_status(
            &context(store.as_ref(), 16).await?,
            renamed_queued.id,
            Some(board.task_statuses[2].id),
        )
        .await?;
    assert_eq!(deleted_queued.events.len(), 4);
    assert_status_transition(
        &deleted_queued.events,
        item.id,
        &renamed_queued,
        &board.task_statuses[2],
    )?;

    let history = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items;
    let status_changes: Vec<_> = history
        .iter()
        .filter_map(|event| {
            status_transition_changes(event).and_then(|changes| {
                changes.iter().find_map(|change| {
                    matches!(change, ItemChange::Status { .. }).then(|| change.clone())
                })
            })
        })
        .collect();
    assert_eq!(
        status_changes,
        vec![
            ItemChange::Status {
                from: status_snapshot(&board.task_statuses[0]),
                to: status_snapshot(&board.task_statuses[1]),
            },
            ItemChange::Status {
                from: status_snapshot(&renamed_queued),
                to: status_snapshot(&board.task_statuses[2]),
            },
        ]
    );
    Ok(())
}

/// Retains subscriber events and records each owner hand-off reason.
pub async fn owner_and_subscriber_history_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "history-owner", 1).await?;
    let assigned = make_item(&store, board.board.id, None, "Assigned", 2)
        .await?
        .item;
    let claimed = make_item(&store, board.board.id, None, "Claimed", 3)
        .await?
        .item;
    let target = context_as(store.as_ref(), "history-target", 4).await?;
    let target_id = target.actor.id().ok_or(StoreError::Unauthorized)?;
    let assignment = store
        .set_owner(
            &context(store.as_ref(), 5).await?,
            assigned.id,
            SetOwner {
                owner: Some(target_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(assignment.events.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            reason: Some(HandOffReason::Assigned),
            ..
        }
    )));
    let before_repeated_assignment = store.head().await?;
    let repeated_assignment = store
        .set_owner(
            &target,
            assigned.id,
            SetOwner {
                owner: Some(target_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated_assignment.events.len(), 0);
    assert_eq!(repeated_assignment.cursor, before_repeated_assignment);
    assert_eq!(store.head().await?, before_repeated_assignment);

    let claim_ctx = context(store.as_ref(), 7).await?;
    let claim_owner = claim_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let claim = store
        .claim_item(
            &claim_ctx,
            claimed.id,
            board_core::input::ClaimItem {
                message: None,
                owner: claim_owner,
                to_status: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(claim.events.len(), 1);
    assert!(claim.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemClaimed {
            reason: Some(HandOffReason::Claimed),
            ..
        }
    )));
    assert_status_transition(
        &claim.events,
        claimed.id,
        &board.task_statuses[0],
        &board.task_statuses[2],
    )?;
    let release = store
        .release_item(
            &context(store.as_ref(), 8).await?,
            claimed.id,
            board_core::input::ReleaseItem {
                to_status: Some(board.task_statuses[0].id),
                ..board_core::input::ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(release.events.len(), 1);
    assert!(release.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased {
            reason: Some(HandOffReason::Released),
            ..
        }
    )));
    assert_status_transition(
        &release.events,
        claimed.id,
        &board.task_statuses[2],
        &board.task_statuses[0],
    )?;

    let subscriber = context_as(store.as_ref(), "history-follower", 9).await?;
    let subscriber_id = subscriber.actor.id().ok_or(StoreError::Unauthorized)?;
    let added = store
        .add_subscribers(
            &context(store.as_ref(), 10).await?,
            assigned.id,
            vec![subscriber_id],
            None,
            Precondition::default(),
        )
        .await?;
    let add_changes = item_updated_changes(item_updated_event(&added.events)?)?;
    assert!(add_changes.iter().any(|change| matches!(change,
        ItemChange::Subscribers { added, removed }
            if added.len() == 1 && added[0].id == subscriber_id && removed.is_empty()
    )));
    assert!(added.events.iter().any(|event| matches!(
        &event.body,
        EventBody::SubscribersChanged { added, removed, .. }
            if added.iter().any(|agent| agent.id == subscriber_id) && removed.is_empty()
    )));
    let before_repeated_add = store.head().await?;
    let repeated_add = store
        .add_subscribers(
            &context(store.as_ref(), 11).await?,
            assigned.id,
            vec![subscriber_id],
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated_add.events.len(), 0);
    assert_eq!(repeated_add.cursor, before_repeated_add);
    assert_eq!(store.head().await?, before_repeated_add);
    let removed = store
        .remove_subscribers(
            &context(store.as_ref(), 12).await?,
            assigned.id,
            vec![subscriber_id],
            Precondition::default(),
        )
        .await?;
    let remove_changes = item_updated_changes(item_updated_event(&removed.events)?)?;
    assert!(remove_changes.iter().any(|change| matches!(change,
        ItemChange::Subscribers { added, removed }
            if added.is_empty() && removed.len() == 1 && removed[0].id == subscriber_id
    )));
    let before_repeated_remove = store.head().await?;
    let repeated_remove = store
        .remove_subscribers(
            &context(store.as_ref(), 13).await?,
            assigned.id,
            vec![subscriber_id],
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated_remove.events.len(), 0);
    assert_eq!(repeated_remove.cursor, before_repeated_remove);
    assert_eq!(store.head().await?, before_repeated_remove);

    let history = store
        .item_history(assigned.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.body, EventBody::SubscribersChanged { .. }))
            .count(),
        2
    );
    assert!(history.iter().any(|event| matches!(
        &event.body,
        EventBody::OwnerChanged {
            reason: Some(HandOffReason::Assigned),
            ..
        }
    )));
    let handoffs = store
        .activity(
            query(
                ActivityScope::Item(assigned.id),
                vec![ActivityKind::Subscribers],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(handoffs.items.len(), 4);
    assert_eq!(
        handoffs
            .items
            .iter()
            .filter(|event| matches!(event.body, EventBody::SubscribersChanged { .. }))
            .count(),
        2
    );
    assert_eq!(
        handoffs
            .items
            .iter()
            .filter(|event| matches!(
                &event.body,
                EventBody::ItemUpdated {
                    changes: Some(changes),
                    ..
                } if changes.iter().any(|change| matches!(
                    change,
                    ItemChange::SubscriptionLevel { .. }
                ))
            ))
            .count(),
        2
    );
    Ok(())
}

/// Implements newest-first paging, kind filters, and exact board/item scopes.
pub async fn activity_paging_filters_and_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "activity-page", 1).await?;
    let other_board = make_board(&store, "activity-other", 2).await?;
    let first = make_item(&store, board.board.id, None, "First", 10)
        .await?
        .item;
    let second = make_item(&store, board.board.id, None, "Second", 11)
        .await?
        .item;
    let role_member = context_as(store.as_ref(), "activity-role-member", 12).await?;
    store.join_board(&role_member, board.board.id).await?;
    store
        .update_board(
            &context(store.as_ref(), 13).await?,
            board.board.id,
            crate::BoardPatch {
                move_policy: Some(board_core::MovePolicy::Owner),
                ..crate::BoardPatch::default()
            },
        )
        .await?;
    store
        .set_member_role(
            &context(store.as_ref(), 14).await?,
            board.board.id,
            board_core::AgentLookup::Id(role_member.actor.id().ok_or(StoreError::Unauthorized)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    let outside = make_item(&store, other_board.board.id, None, "Outside", 12)
        .await?
        .item;
    store
        .update_item(
            &context(store.as_ref(), 20).await?,
            first.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("First edited")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .move_item(
            &context(store.as_ref(), 25).await?,
            first.id,
            board_core::input::MoveTo {
                status: board.task_statuses[1].id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    store
        .add_comment(
            &context(store.as_ref(), 30).await?,
            first.id,
            board_core::CommentBody::parse("A history comment")?,
            board_core::CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store
        .set_owner(
            &context(store.as_ref(), 40).await?,
            second.id,
            SetOwner {
                owner: Some(owner(store.as_ref(), "activity-owner").await?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let follower = context_as(store.as_ref(), "activity-follower", 41).await?;
    store
        .add_subscribers(
            &context(store.as_ref(), 42).await?,
            first.id,
            vec![follower.actor.id().ok_or(StoreError::Unauthorized)?],
            None,
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &context(store.as_ref(), 50).await?,
            second.id,
            ItemPatch {
                priority: Some(Priority::High),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &context(store.as_ref(), 60).await?,
            outside.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Outside edited")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;

    let all = collect_activity(
        store.as_ref(),
        query(ActivityScope::Board(board.board.id), Vec::new(), None),
        2,
    )
    .await?;
    assert!(all.len() >= 6);
    assert!(all.windows(2).all(|pair| pair[0].seq > pair[1].seq));
    assert!(
        all.iter()
            .all(|event| { event.board == Some(board.board.id) && event.item != Some(outside.id) })
    );
    // Board-level events in a board feed are its settings and memberships only.
    assert!(
        all.iter()
            .filter(|event| event.item.is_none())
            .all(|event| matches!(
                event.body,
                EventBody::BoardUpdated { .. }
                    | EventBody::MemberJoined { .. }
                    | EventBody::MemberLeft { .. }
                    | EventBody::MemberRoleChanged { .. }
            ))
    );
    assert!(all.iter().any(|event| matches!(
        &event.body,
        EventBody::BoardUpdated { fields, changes, .. }
            if fields.iter().any(|field| field == "move_policy")
                && changes == &[board_core::BoardChange::MovePolicy {
                    from: board_core::MovePolicy::Any,
                    to: board_core::MovePolicy::Owner,
                }]
    )));
    assert!(all.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberRoleChanged {
            role: board_core::BoardRole::Admin,
            previous_role: board_core::BoardRole::Member,
            auto: false,
            ..
        }
    )));
    let unique: HashSet<_> = all.iter().map(|event| event.seq).collect();
    assert_eq!(unique.len(), all.len());

    let across = query(ActivityScope::AllBoards, Vec::new(), None);
    let mut expected = all.clone();
    expected
        .extend(activity_all(store.as_ref(), ActivityScope::Board(other_board.board.id)).await?);
    expected.sort_unstable_by_key(|event| std::cmp::Reverse(event.seq));
    let combined = collect_activity(store.as_ref(), across.clone(), 2).await;
    assert!(
        combined.is_ok(),
        "all-board activity must accept a paged read: {:?}",
        combined.as_ref().err()
    );
    assert_eq!(combined?, expected);

    let member = role_member.actor.id().ok_or(StoreError::Unauthorized)?;
    let mut selected = across.clone();
    selected.filters.source = Some(member);
    selected.filters.boards = Some(vec![board.board.id]);
    selected.kinds = vec![ActivityKind::Subscribers];
    let joined = collect_activity(store.as_ref(), selected.clone(), 1).await?;
    assert_eq!(joined.len(), 1);
    assert!(matches!(joined[0].body, EventBody::MemberJoined { .. }));
    selected.filters.boards = Some(vec![other_board.board.id]);
    assert_eq!(
        collect_activity(store.as_ref(), selected, 1).await?.len(),
        0
    );

    let mut local = across.clone();
    local.filters.viewer = Some(member);
    let page = store.activity(local.clone(), page_request(1, None)).await?;
    assert!(page.next.is_some());
    let mut restricted = local.clone();
    restricted.filters.boards = Some(vec![board.board.id]);
    local.scope = ActivityScope::Board(board.board.id);
    for changed in [across, restricted, local] {
        assert!(matches!(
            store
                .activity(changed, page_request(1, page.next.clone()))
                .await,
            Err(StoreError::SnapshotRequired)
        ));
    }

    let comments = store
        .activity(
            query(
                ActivityScope::Board(board.board.id),
                vec![ActivityKind::Comments],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(comments.items.len(), 1);
    assert!(matches!(
        comments.items[0].body,
        EventBody::CommentAdded { .. }
    ));
    let statuses = store
        .activity(
            query(
                ActivityScope::Board(board.board.id),
                vec![ActivityKind::Status],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(statuses.items.len(), 1);
    assert!(matches!(
        statuses.items[0].body,
        EventBody::ItemMoved { .. }
    ));
    let handoffs = store
        .activity(
            query(
                ActivityScope::Board(board.board.id),
                vec![ActivityKind::Handoff],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(handoffs.items.len(), 1);
    assert!(matches!(
        handoffs.items[0].body,
        EventBody::OwnerChanged { .. }
            | EventBody::ItemClaimed { .. }
            | EventBody::ItemReleased { .. }
    ));
    let memberships = store
        .activity(
            query(
                ActivityScope::Board(board.board.id),
                vec![ActivityKind::Subscribers],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert!(memberships.items.iter().any(|event| matches!(
        event.body,
        EventBody::MemberRoleChanged {
            role: board_core::BoardRole::Admin,
            auto: false,
            ..
        }
    )));
    let edits = store
        .activity(
            query(
                ActivityScope::Board(board.board.id),
                vec![ActivityKind::Edits],
                None,
            ),
            PageRequest::first(),
        )
        .await?;
    assert!(edits.items.iter().all(|event| matches!(
        event.body,
        EventBody::ItemUpdated { .. } | EventBody::BoardUpdated { .. }
    )));
    assert!(
        edits
            .items
            .iter()
            .any(|event| matches!(event.body, EventBody::BoardUpdated { .. }))
    );
    assert!(
        edits
            .items
            .iter()
            .all(|event| event.seq != statuses.items[0].seq),
        "status transitions must not appear in the edits filter"
    );
    let first_item = activity_all(store.as_ref(), ActivityScope::Item(first.id)).await?;
    assert!(first_item.iter().all(|event| event.item == Some(first.id)));
    let first_history = store
        .item_history(first.id, PageRequest::first())
        .await?
        .items;
    let mut activity_seqs: Vec<_> = first_item.iter().map(|event| event.seq).collect();
    let mut history_seqs: Vec<_> = first_history.iter().map(|event| event.seq).collect();
    activity_seqs.sort_unstable();
    history_seqs.sort_unstable();
    assert_eq!(activity_seqs, history_seqs);
    let second_item = activity_all(store.as_ref(), ActivityScope::Item(second.id)).await?;
    assert!(
        second_item
            .iter()
            .all(|event| event.item == Some(second.id))
    );
    let mut projects = Vec::new();
    let writer = context(store.as_ref(), 70).await?;
    for title in ["Source", "Destination"] {
        let created = store
            .create_item(&writer, project_input(board.board.id, title)?, None)
            .await?;
        let id = project_id(created.value.item.id)?;
        projects.push(id);
        let change = ItemPatch {
            project: Some(Some(id)),
            ..ItemPatch::default()
        };
        store
            .update_item(&writer, first.id, change, Precondition::default())
            .await?;
    }
    let mut edits = query(ActivityScope::AllBoards, vec![ActivityKind::Edits], None);
    edits.filters.source = writer.actor.id();
    edits.filters.boards = Some(vec![board.board.id]);
    for count in [2, 1] {
        projects.truncate(count);
        edits.filters.projects = Some(projects.clone());
        let moves = collect_activity(store.as_ref(), edits.clone(), 1).await?;
        assert_eq!(moves.len(), 2);
        assert!(moves.iter().all(|event| event.item == Some(first.id)));
        assert!(moves[0].seq > moves[1].seq);
    }
    Ok(())
}

pub async fn activity_filters_refused_for_members(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "activity-refusal", 1).await?;
    let member = context_as(store.as_ref(), "activity-refusal-member", 2).await?;
    store.join_board(&member, board.board.id).await?;
    let project = store
        .create_item(
            &context(store.as_ref(), 3).await?,
            project_input(board.board.id, "Project")?,
            None,
        )
        .await?
        .value
        .item;
    let member_id = member.actor.id().ok_or(StoreError::Unauthorized)?;
    let queries = [
        query(ActivityScope::AllBoards, Vec::new(), None),
        ActivityQuery {
            filters: board_core::ActivityFilters {
                source: Some(member_id),
                ..board_core::ActivityFilters::default()
            },
            ..query(ActivityScope::Board(board.board.id), Vec::new(), None)
        },
        ActivityQuery {
            filters: board_core::ActivityFilters {
                boards: Some(vec![board.board.id]),
                ..board_core::ActivityFilters::default()
            },
            ..query(ActivityScope::Board(board.board.id), Vec::new(), None)
        },
        ActivityQuery {
            filters: board_core::ActivityFilters {
                projects: Some(vec![project_id(project.id)?]),
                ..board_core::ActivityFilters::default()
            },
            ..query(ActivityScope::Board(board.board.id), Vec::new(), None)
        },
    ];
    for activity in queries {
        assert_eq!(
            store
                .activity_for_member(activity, PageRequest::first(), member_id)
                .await,
            Err(StoreError::Unavailable(
                "activity filters are unavailable".into()
            ))
        );
    }
    Ok(())
}

/// Keeps project activity attached to the project where each event happened.
pub async fn project_activity_history_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "activity-project-history", 1).await?;
    let project_a = store
        .create_item(
            &context(store.as_ref(), 2).await?,
            project_input(board.board.id, "Project A")?,
            None,
        )
        .await?
        .value
        .item;
    let project_b = store
        .create_item(
            &context(store.as_ref(), 3).await?,
            project_input(board.board.id, "Project B")?,
            None,
        )
        .await?
        .value
        .item;
    let mut moved_input = item_input(
        board.board.id,
        None,
        "Move A to B",
        Position::Bottom,
        None,
        None,
    )?;
    moved_input.project = Some(project_id(project_a.id)?);
    let moved = store
        .create_item(&context(store.as_ref(), 4).await?, moved_input, None)
        .await?
        .value
        .item;
    let mut detached_input = item_input(
        board.board.id,
        None,
        "Detach from A",
        Position::Bottom,
        None,
        None,
    )?;
    detached_input.project = Some(project_id(project_a.id)?);
    let detached = store
        .create_item(&context(store.as_ref(), 5).await?, detached_input, None)
        .await?
        .value
        .item;
    store
        .update_item(
            &context(store.as_ref(), 10).await?,
            moved.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Before move")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let move_to_b = store
        .update_item(
            &context(store.as_ref(), 20).await?,
            moved.id,
            ItemPatch {
                project: Some(Some(project_id(project_b.id)?)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let move_seq = move_to_b
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::ItemUpdated { item, .. } if item.id == moved.id => Some(event.seq),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("project move did not update the task".into()))?;
    let mut projects = query(ActivityScope::Board(board.board.id), Vec::new(), None);
    let source = project_id(project_a.id)?;
    let destination = project_id(project_b.id)?;
    for ids in [vec![source], vec![destination], vec![source, destination]] {
        projects.filters.projects = Some(ids);
        let events = collect_activity(store.as_ref(), projects.clone(), 1).await;
        assert!(
            events.is_ok(),
            "project filters must accept a paged read: {:?}",
            events.as_ref().err()
        );
        assert_eq!(
            events?.iter().filter(|event| event.seq == move_seq).count(),
            1
        );
    }
    store
        .update_item(
            &context(store.as_ref(), 30).await?,
            moved.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("After move")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let delete_moved = store
        .delete_item(
            &context(store.as_ref(), 40).await?,
            moved.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let delete_seq = delete_moved
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::ItemDeleted { item_id, .. } if *item_id == moved.id => Some(event.seq),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("project history lost the deleted task".into()))?;
    store
        .update_item(
            &context(store.as_ref(), 50).await?,
            detached.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Still in A")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .delete_item(
            &context(store.as_ref(), 60).await?,
            project_a.id,
            false,
            true,
            Precondition::default(),
        )
        .await?;

    let a_events = activity_all(
        store.as_ref(),
        ActivityScope::Project(project_id(project_a.id)?),
    )
    .await?;
    let b_events = activity_all(
        store.as_ref(),
        ActivityScope::Project(project_id(project_b.id)?),
    )
    .await?;
    let moved_in_a: Vec<_> = a_events
        .iter()
        .filter(|event| event.item == Some(moved.id))
        .collect();
    assert!(moved_in_a.iter().any(|event| event.at == Timestamp(10)));
    assert!(moved_in_a.iter().any(|event| event.seq == move_seq));
    assert!(moved_in_a.iter().all(|event| event.seq <= move_seq));
    assert!(a_events.iter().any(|event| {
        event.item == Some(detached.id)
            && matches!(event.body, EventBody::ItemUpdated { .. })
            && event.at == Timestamp(60)
    }));
    let moved_in_b: Vec<_> = b_events
        .iter()
        .filter(|event| event.item == Some(moved.id))
        .collect();
    assert!(moved_in_b.iter().any(|event| event.seq == move_seq));
    assert!(moved_in_b.iter().any(|event| event.at == Timestamp(30)));
    assert!(moved_in_b.iter().any(|event| {
        event.seq == delete_seq && matches!(event.body, EventBody::ItemDeleted { .. })
    }));
    assert!(!b_events.iter().any(|event| event.item == Some(detached.id)));
    Ok(())
}

/// Applies cursor and timestamp cutoffs and rejects foreign or stale cursors.
pub async fn item_history_since_cursor_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "history-since", 1).await?;
    let item = make_item(&store, board.board.id, None, "At start", 10)
        .await?
        .item;
    let first = store
        .update_item(
            &context(store.as_ref(), 100).await?,
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("At 100")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &context(store.as_ref(), 200).await?,
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("At 200")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &context(store.as_ref(), 300).await?,
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("At 300")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;

    let cursor_history = store
        .item_history_since(
            item.id,
            Some(ActivitySince::Cursor(first.cursor)),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(cursor_history.items.len(), 2);
    assert!(
        cursor_history
            .items
            .iter()
            .all(|event| event.seq > first.cursor.seq)
    );
    assert!(
        cursor_history
            .items
            .windows(2)
            .all(|pair| pair[0].seq < pair[1].seq)
    );
    let timestamp_history = store
        .item_history_since(
            item.id,
            Some(ActivitySince::Timestamp(Timestamp(250))),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(timestamp_history.items.len(), 1);
    assert_eq!(timestamp_history.items[0].at, Timestamp(300));
    let activity = store
        .activity(
            query(
                ActivityScope::Item(item.id),
                vec![ActivityKind::Edits],
                Some(ActivitySince::Timestamp(Timestamp(250))),
            ),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(activity.items.len(), 1);
    assert_eq!(activity.items[0].at, Timestamp(300));

    let foreign = Cursor::start(StoreId::new());
    assert!(matches!(
        store
            .item_history_since(
                item.id,
                Some(ActivitySince::Cursor(foreign)),
                PageRequest::first()
            )
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    assert!(matches!(
        store
            .activity(
                query(
                    ActivityScope::Item(item.id),
                    Vec::new(),
                    Some(ActivitySince::Cursor(foreign))
                ),
                PageRequest::first()
            )
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    let stale = Cursor {
        tag: board_core::EventTag(first.cursor.tag.0 ^ 1),
        ..first.cursor
    };
    assert!(matches!(
        store
            .item_history_since(
                item.id,
                Some(ActivitySince::Cursor(stale)),
                PageRequest::first()
            )
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    Ok(())
}

/// Retains the latest twenty description revisions and authorizes purge by an admin.
pub async fn description_revisions_contract(store: Arc<dyn Store>) -> CaseResult {
    let author_ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "description-history", 1).await?;
    let mut input = item_input(
        board.board.id,
        None,
        "Revisioned",
        Position::Bottom,
        None,
        None,
    )?;
    input.description = board_core::Description::parse("revision-1")?;
    let item = store
        .create_item(&author_ctx, input, None)
        .await?
        .value
        .item;
    let author = actor_ref(&author_ctx)?;
    for revision in 2_u64..=22 {
        let text = format!("revision-{revision}");
        let now =
            i64::try_from(revision).map_err(|error| StoreError::Internal(error.to_string()))? + 10;
        let written = store
            .update_item(
                &context(store.as_ref(), now).await?,
                item.id,
                ItemPatch {
                    description: Some(board_core::Description::parse(&text)?),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await?;
        let event = item_updated_event(&written.events)?;
        assert!(item_updated_changes(event)?.iter().any(|change| matches!(
            change,
            ItemChange::Description { revision: value } if *value == revision
        )));
        let events: Vec<_> = written.events.iter().map(AsRef::as_ref).collect();
        let event_json = serde_json::to_string(&events)
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        assert!(!event_json.contains(&text));
    }
    let head_before_repeated_description = store.head().await?;
    let history_before_repeated_description = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items
        .len();
    let activity_before_repeated_description =
        activity_all(store.as_ref(), ActivityScope::Item(item.id)).await?;
    let card_before_repeated_description = store.get_item(item.id).await?.value.card;
    let repeated_description = store
        .update_item(
            &context(store.as_ref(), 33).await?,
            item.id,
            ItemPatch {
                description: Some(board_core::Description::parse("revision-22")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated_description.events.len(), 0);
    assert_eq!(
        repeated_description.value.item,
        card_before_repeated_description
    );
    assert_eq!(
        repeated_description.cursor,
        head_before_repeated_description
    );
    assert_eq!(store.head().await?, head_before_repeated_description);
    assert_eq!(
        store
            .item_history(item.id, PageRequest::first())
            .await?
            .items
            .len(),
        history_before_repeated_description
    );
    assert_eq!(
        activity_all(store.as_ref(), ActivityScope::Item(item.id)).await?,
        activity_before_repeated_description
    );
    assert!(matches!(
        store.get_description_revision(item.id, 23).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.get_description_revision(item.id, 1).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.get_description_revision(item.id, 2).await,
        Err(StoreError::NotFound { .. })
    ));
    let current = store.get_description_revision(item.id, 22).await?.value;
    let reference = board_core::ItemRef::Id(item.id);
    let outsider = context_as(store.as_ref(), "revision-outsider", 39).await?;
    assert!(matches!(
        store
            .get_description_revision_for_member(&reference, 22, actor_ref(&outsider)?.id)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert_eq!(
        store
            .get_description_revision_for_member(&reference, 22, author.id)
            .await?
            .value,
        current
    );
    assert_eq!(current.item, item.id);
    assert_eq!(current.revision, 22);
    assert_eq!(current.text, "revision-22");
    assert_eq!(current.previous_text.as_deref(), Some("revision-21"));
    assert_eq!(current.author, Some(author));

    let owner_ctx = context_as(store.as_ref(), "description-owner", 40).await?;
    let item_owner = owner_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .set_owner(
            &context(store.as_ref(), 41).await?,
            item.id,
            SetOwner {
                owner: Some(item_owner),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .leave_board(
            &context_as(store.as_ref(), "description-owner", 42).await?,
            board.board.id,
        )
        .await?;
    let outsider = context_as(store.as_ref(), "description-outsider", 43).await?;
    assert!(matches!(
        store.purge_description_revisions(&outsider, item.id).await,
        Err(StoreError::Conflict(
            board_core::ConflictReason::NotAMember { .. }
        ))
    ));
    let before_purge = store.redaction_generation();
    let settled = store.redaction_settled();
    let (purged, note) =
        crate::commit_note::scope(store.purge_description_revisions(&author_ctx, item.id)).await;
    let purged = purged?;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), settled)
            .await
            .is_ok(),
        "purge_description_revisions must settle redaction waiters"
    );
    let after_purge = store.redaction_generation();
    assert_eq!(after_purge.started, before_purge.started + 1);
    assert!(after_purge.settled());
    assert_eq!(after_purge.committed, after_purge.started);
    assert_eq!(
        after_purge.committed_except_item_deletes,
        after_purge.started
    );
    assert_eq!(note.expected(), Some(after_purge.started));
    store
        .purge_description_revisions(&author_ctx, item.id)
        .await?;
    assert_eq!(
        store.redaction_generation(),
        after_purge,
        "an empty description purge does not raise redaction_generation"
    );
    assert!(
        purged
            .events
            .iter()
            .any(|event| matches!(event.body, EventBody::DescriptionRevisionsPurged { .. }))
    );
    assert!(matches!(
        store.get_description_revision(item.id, 21).await,
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(
        store
            .get_description_revision(item.id, 22)
            .await?
            .value
            .text,
        "revision-22"
    );

    store
        .update_item(
            &context(store.as_ref(), 45).await?,
            item.id,
            ItemPatch {
                description: Some(board_core::Description::parse("revision-23")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let next = store.get_description_revision(item.id, 23).await?.value;
    assert_eq!(next.revision, 23);
    assert_eq!(next.text, "revision-23");
    store
        .delete_item(
            &context(store.as_ref(), 46).await?,
            item.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store.get_description_revision(item.id, 23).await,
        Err(StoreError::NotFound { .. })
    ));

    let (s, b, a) = (store.as_ref(), board.board.id, &author_ctx);
    let (empty, pre) = (
        board_core::MentionOutcome::default(),
        Precondition::default(),
    );
    let mut keys = Vec::new();
    for (n, d) in [(50_u8, "a @miss_a"), (51, "b @miss_b"), (52, "c @miss_c")] {
        let fp = board_core::Fingerprint::from_bytes([n; 32]);
        let ctx =
            context_with_idempotency(s, n.into(), &format!("dk-{n}"), "create_item", fp).await?;
        let mut inp = item_input(b, None, &format!("K{n}"), Position::Bottom, None, None)?;
        inp.description = board_core::Description::parse(d)?;
        let out = s.create_item(&ctx, inp.clone(), None).await?.value;
        assert_eq!(out.mentions.unresolved_mentions.len(), 1);
        keys.push((ctx, inp, out.item.id));
    }
    let u_fp = board_core::Fingerprint::from_bytes([53; 32]);
    let u_ctx = context_with_idempotency(s, 53, "dk-u", "update_item", u_fp).await?;
    let u_patch = ItemPatch {
        description: Some(board_core::Description::parse("u @miss_u")?),
        ..ItemPatch::default()
    };
    let u_out = s
        .update_item(&u_ctx, keys[0].2, u_patch.clone(), pre)
        .await?
        .value;
    assert_eq!(u_out.mentions.unresolved_mentions.len(), 1);

    s.purge_description_revisions(a, keys[0].2).await?;
    let c0 = s.create_item(&keys[0].0, keys[0].1.clone(), None).await?;
    assert!(c0.replayed && c0.value.mentions == empty);
    let u0 = s.update_item(&u_ctx, keys[0].2, u_patch, pre).await?;
    assert!(u0.replayed && u0.value.mentions == empty);

    let single = s.purge_description_revisions(a, keys[1].2).await?;
    assert_eq!(single.events.len(), 1);
    let c1 = s.create_item(&keys[1].0, keys[1].1.clone(), None).await?;
    assert!(c1.replayed && c1.value.mentions == empty);
    let again = s.purge_description_revisions(a, keys[1].2).await?;
    assert_eq!(again.events.len(), 0);

    s.delete_item(a, keys[2].2, false, false, pre).await?;
    let c2 = s.create_item(&keys[2].0, keys[2].1.clone(), None).await?;
    assert!(c2.replayed && c2.value.mentions == empty);
    Ok(())
}

/// Concurrent keyed retries commit one item event and no replay history.
pub async fn history_keyed_replay_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "history-replay-race", 1).await?;
    let fingerprint = board_core::Fingerprint::from_bytes([31; 32]);
    let ctx = context_with_idempotency(
        store.as_ref(),
        2,
        "history-create-race",
        "create_item",
        fingerprint.clone(),
    )
    .await?;
    let request = item_input(
        board.board.id,
        None,
        "One history event",
        Position::Bottom,
        None,
        Some("one-history-event"),
    )?;
    let barrier = Arc::new(tokio::sync::Barrier::new(12));
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        let request = request.clone();
        let fingerprint = fingerprint.clone();
        jobs.spawn(async move {
            barrier.wait().await;
            store.create_item(&ctx, request, Some(fingerprint)).await
        });
    }
    let mut ids = HashSet::new();
    let mut event_count = 0;
    let mut original_writes = 0;
    while let Some(result) = jobs.join_next().await {
        let result = result.map_err(|error| StoreError::Internal(error.to_string()))??;
        ids.insert(result.value.item.id);
        event_count += result.events.len();
        if result.replayed {
            assert_eq!(result.events.len(), 0);
        } else {
            original_writes += 1;
            assert_eq!(result.events.len(), 1);
        }
    }
    assert_eq!(ids.len(), 1);
    assert_eq!(event_count, 1);
    assert_eq!(original_writes, 1);
    let item = *ids
        .iter()
        .next()
        .ok_or_else(|| StoreError::Internal("keyed retry returned no item".into()))?;

    let before = store.head().await?;
    let replay = store
        .create_item(
            &context(store.as_ref(), 3).await?,
            request,
            Some(fingerprint.clone()),
        )
        .await?;
    assert!(replay.replayed);
    assert!(!replay.value.created);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(store.head().await?, before);
    let history = store.item_history(item, PageRequest::first()).await?;
    assert_eq!(history.items.len(), 1);
    let activity = activity_all(store.as_ref(), ActivityScope::Item(item)).await?;
    assert_eq!(activity.len(), 1);
    assert!(matches!(activity[0].body, EventBody::ItemCreated { .. }));

    let update_fingerprint = board_core::Fingerprint::from_bytes([32; 32]);
    let update_ctx = context_with_idempotency(
        store.as_ref(),
        4,
        "history-update-retry",
        "update_item",
        update_fingerprint,
    )
    .await?;
    let update_patch = ItemPatch {
        description: Some(board_core::Description::parse("keyed update description")?),
        ..ItemPatch::default()
    };
    let first_update = store
        .update_item(
            &update_ctx,
            item,
            update_patch.clone(),
            Precondition::default(),
        )
        .await?;
    assert!(!first_update.replayed);
    assert_eq!(first_update.events.len(), 1);
    let head_after_update = store.head().await?;
    let history_after_update = store.item_history(item, PageRequest::first()).await?;
    let activity_after_update = activity_all(store.as_ref(), ActivityScope::Item(item)).await?;
    assert_eq!(history_after_update.items.len(), 2);
    assert_eq!(activity_after_update.len(), 2);

    let update_replay = store
        .update_item(&update_ctx, item, update_patch, Precondition::default())
        .await?;
    assert!(update_replay.replayed);
    assert_eq!(update_replay.events.len(), 0);
    assert_eq!(update_replay.value, first_update.value);
    assert_eq!(store.head().await?, head_after_update);
    let replayed_history = store.item_history(item, PageRequest::first()).await?;
    assert_eq!(
        replayed_history
            .items
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        history_after_update
            .items
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>()
    );
    let replayed_activity = activity_all(store.as_ref(), ActivityScope::Item(item)).await?;
    assert_eq!(
        replayed_activity
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        activity_after_update
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store.get_description_revision(item, 2).await?.value.text,
        "keyed update description"
    );
    assert!(matches!(
        store.get_description_revision(item, 3).await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

/// Older serialized events without the new optional fields remain readable.
pub async fn optional_history_fields_compatibility_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "history-compatibility", 1).await?;
    let item = make_item(&store, board.board.id, None, "Before", 2)
        .await?
        .item;
    let updated = store
        .update_item(
            &context(store.as_ref(), 3).await?,
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("After")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let event = item_updated_event(&updated.events)?;
    let mut old_event =
        serde_json::to_value(event).map_err(|error| StoreError::Internal(error.to_string()))?;
    let removed_changes = old_event
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|data| data.remove("changes"));
    assert!(removed_changes.is_some());
    let decoded: Event = serde_json::from_value(old_event)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(matches!(
        decoded.body,
        EventBody::ItemUpdated { changes: None, .. }
    ));

    let target = owner(store.as_ref(), "history-compat-target").await?;
    let assigned = store
        .set_owner(
            &context(store.as_ref(), 4).await?,
            item.id,
            SetOwner {
                owner: Some(target),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let owner_event = assigned
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::OwnerChanged { .. }))
        .map(AsRef::as_ref)
        .ok_or_else(|| StoreError::Internal("expected owner_changed event".into()))?;
    let mut old_owner_event = serde_json::to_value(owner_event)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let removed_reason = old_owner_event
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|data| data.remove("reason"));
    assert!(removed_reason.is_some());
    let decoded: Event = serde_json::from_value(old_owner_event)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(matches!(
        decoded.body,
        EventBody::OwnerChanged { reason: None, .. }
    ));
    Ok(())
}

/// Grant-first read contract: a hosted member sees events from boards
/// it has and no events from boards it lacks.
pub async fn activity_hosted_grant_first_contract(store: Arc<dyn Store>) -> CaseResult {
    let board_a = make_board(&store, "hosted-grant-a", 1).await?;
    let board_b = make_board(&store, "hosted-grant-b", 2).await?;
    // member1: board A only
    let member1 = context_as(store.as_ref(), "hosted-grant-m1", 3).await?;
    store.join_board(&member1, board_a.board.id).await?;
    let member1_id = member1.actor.id().ok_or(StoreError::Unauthorized)?;
    // member2: boards A and B
    let member2 = context_as(store.as_ref(), "hosted-grant-m2", 4).await?;
    store.join_board(&member2, board_a.board.id).await?;
    store.join_board(&member2, board_b.board.id).await?;
    let member2_id = member2.actor.id().ok_or(StoreError::Unauthorized)?;
    // Add events to each board.
    let item_a = make_item(&store, board_a.board.id, None, "A task", 5).await?;
    let item_b = make_item(&store, board_b.board.id, None, "B task", 6).await?;

    let req = |member, scope| crate::HostedActivityRequest {
        member,
        scope,
        kinds: Vec::new(),
        since: None,
        source: None,
        filter_boards: None,
        filter_projects: None,
        viewer: None,
    };

    // member1 (A only) sees only board A events.
    let page = store
        .activity_hosted(
            req(member1_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    assert!(
        !page.items.is_empty(),
        "member1 must see at least one event"
    );
    assert!(
        page.items.iter().all(|e| e.board == Some(board_a.board.id)),
        "member1 must not see board B events"
    );

    // member2 (A and B) sees events from both boards.
    let page2 = store
        .activity_hosted(
            req(member2_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    let board_ids: std::collections::HashSet<_> =
        page2.items.iter().filter_map(|e| e.board).collect();
    assert!(
        board_ids.contains(&board_a.board.id),
        "member2 must see board A"
    );
    assert!(
        board_ids.contains(&board_b.board.id),
        "member2 must see board B"
    );

    // member1 can read Board(A) it has.
    store
        .activity_hosted(
            req(member1_id, ActivityScope::Board(board_a.board.id)),
            PageRequest::first(),
        )
        .await?;

    // member1 may not read Board(B) — not a member.
    assert_eq!(
        store
            .activity_hosted(
                req(member1_id, ActivityScope::Board(board_b.board.id)),
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "board" })
    );

    // Item scope: member1 may read an item on board A.
    store
        .activity_hosted(
            req(member1_id, ActivityScope::Item(item_a.item.id)),
            PageRequest::first(),
        )
        .await?;

    // Item scope: member1 may not read an item on board B.
    assert_eq!(
        store
            .activity_hosted(
                req(member1_id, ActivityScope::Item(item_b.item.id)),
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "item" })
    );

    // Project scope setup.
    let proj_a = store
        .create_item(
            &context(store.as_ref(), 7).await?,
            project_input(board_a.board.id, "hosted-grant-proj-a")?,
            None,
        )
        .await?
        .value;
    let proj_a_id = project_id(proj_a.item.id)?;
    let proj_b = store
        .create_item(
            &context(store.as_ref(), 8).await?,
            project_input(board_b.board.id, "hosted-grant-proj-b")?,
            None,
        )
        .await?
        .value;
    let proj_b_id = project_id(proj_b.item.id)?;

    // Project scope: member1 may read a project on board A.
    store
        .activity_hosted(
            req(member1_id, ActivityScope::Project(proj_a_id)),
            PageRequest::first(),
        )
        .await?;

    // Project scope: member1 may not read a project on board B.
    assert_eq!(
        store
            .activity_hosted(
                req(member1_id, ActivityScope::Project(proj_b_id)),
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "item" })
    );

    // Cursor invariant: board B events with higher seqs do not
    // appear in member1's AllBoards page.
    make_item(&store, board_b.board.id, None, "extra-b1", 9).await?;
    make_item(&store, board_b.board.id, None, "extra-b2", 10).await?;
    make_item(&store, board_b.board.id, None, "extra-b3", 11).await?;
    let page_tail = store
        .activity_hosted(
            req(member1_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_tail
            .items
            .iter()
            .all(|e| e.board == Some(board_a.board.id)),
        "cursor invariant: only board A events visible to member1"
    );

    // Source parity: an unknown agent name maps to the nil
    // sentinel and returns an empty feed with no error.
    let page_nil_src = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: Some(AgentLookup::Name(board_core::AgentName::parse(
                    "unknown-agent-xyz",
                )?)),
                filter_boards: None,
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_nil_src.items.is_empty(),
        "unknown source name must return empty"
    );

    // filter_boards: granted board passes; ungranted board
    // returns NotFound.
    store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: None,
                filter_boards: Some(vec![BoardRef::Id(board_a.board.id)]),
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        store
            .activity_hosted(
                crate::HostedActivityRequest {
                    member: member1_id,
                    scope: ActivityScope::AllBoards,
                    kinds: Vec::new(),
                    since: None,
                    source: None,
                    filter_boards: Some(vec![BoardRef::Id(board_b.board.id),]),
                    filter_projects: None,
                    viewer: None,
                },
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "board" })
    );

    // filter_projects: a task ref returns Invalid; an ungranted
    // project ref returns NotFound; a granted ref passes.
    assert_eq!(
        store
            .activity_hosted(
                crate::HostedActivityRequest {
                    member: member1_id,
                    scope: ActivityScope::AllBoards,
                    kinds: Vec::new(),
                    since: None,
                    source: None,
                    filter_boards: None,
                    filter_projects: Some(vec![ItemRef::Id(item_a.item.id),]),
                    viewer: None,
                },
                PageRequest::first(),
            )
            .await,
        Err(StoreError::Invalid(
            "expected a project item reference".to_owned(),
        ))
    );
    assert_eq!(
        store
            .activity_hosted(
                crate::HostedActivityRequest {
                    member: member1_id,
                    scope: ActivityScope::AllBoards,
                    kinds: Vec::new(),
                    since: None,
                    source: None,
                    filter_boards: None,
                    filter_projects: Some(vec![ItemRef::Id(ItemId::Project(proj_b_id)),]),
                    viewer: None,
                },
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "item" })
    );
    store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: None,
                filter_boards: None,
                filter_projects: Some(vec![ItemRef::Id(ItemId::Project(proj_a_id))]),
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;

    // Source parity: an agent that shares no board with member1
    // maps to the nil sentinel, same as an unknown agent name.
    let member3 = context_as(store.as_ref(), "hosted-grant-m3", 50).await?;
    store.join_board(&member3, board_b.board.id).await?;
    let member3_id = member3.actor.id().ok_or(StoreError::Unauthorized)?;
    let page_hidden = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: Some(AgentLookup::Id(member3_id)),
                filter_boards: None,
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    let page_unknown2 = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: Some(AgentLookup::Name(board_core::AgentName::parse(
                    "unknown-xyz-99",
                )?)),
                filter_boards: None,
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    // No events by member3 (board B only) appear on board A.
    assert!(
        page_hidden.items.is_empty(),
        "no-shared-board agent returns empty items"
    );
    assert!(
        page_unknown2.items.is_empty(),
        "unknown agent name returns empty items"
    );

    // Seed extra board B events to prove grant-first selection.
    for i in 0..20i64 {
        make_item(
            &store,
            board_b.board.id,
            None,
            &format!("tail-b-{i}"),
            100 + i,
        )
        .await?;
    }
    let page_tail = store
        .activity_hosted(
            req(member1_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_tail
            .items
            .iter()
            .all(|e| e.board == Some(board_a.board.id)),
        "grant-first: board B events never appear for member1"
    );
    // member1 cursor seq is bounded to board A events.
    let page_m2_tail = store
        .activity_hosted(
            req(member2_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    // member2 (all boards) must see a newer head than member1
    // (board A only) when board B has the most recent events.
    assert!(
        page_tail.cursor.seq < page_m2_tail.cursor.seq,
        "readable head (member1) must be below member2 head"
    );

    // Cursor is monotonic on an empty poll: re-reading with
    // since=cursor returns a cursor no older than the previous one.
    let page_since = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: Some(ActivitySince::Cursor(page_tail.cursor)),
                source: None,
                filter_boards: None,
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_since.items.is_empty(),
        "empty poll after cursor must return no items"
    );
    assert!(
        page_since.cursor.seq >= page_tail.cursor.seq,
        "cursor must not regress on an empty poll"
    );

    // Cross-board dependency events are withheld unless all boards are granted.
    let item_b_tid = task_id(item_b.item.id)?;
    store
        .update_item(
            &member2,
            item_a.item.id,
            ItemPatch {
                add_dependencies: vec![item_b_tid],
                ..Default::default()
            },
            Precondition::default(),
        )
        .await?;
    // member2 (A + B) sees the dependency item_updated event.
    let page_m2_dep = store
        .activity_hosted(
            req(member2_id, ActivityScope::Item(item_a.item.id)),
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_m2_dep
            .items
            .iter()
            .any(|e| matches!(&e.body, EventBody::ItemUpdated { .. })),
        "member2 must see the cross-board dependency event"
    );
    // member1 (A only) must not see the cross-board dependency event.
    let page_m1_dep = store
        .activity_hosted(
            req(member1_id, ActivityScope::Item(item_a.item.id)),
            PageRequest::first(),
        )
        .await?;
    assert!(
        page_m1_dep
            .items
            .iter()
            .all(|e| !matches!(&e.body, EventBody::ItemUpdated { .. })),
        "member1 must not see the cross-board dependency event"
    );

    // Multi-page pagination with kinds filter.
    // Create 6 task items in proj_a on board A, then update each for
    // item_updated events (Edits group). With limit=3 each scope
    // must yield two non-overlapping pages.
    let mut pag_ids = Vec::new();
    for i in 0..6i64 {
        let mut inp = item_input(
            board_a.board.id,
            None,
            &format!("pag-seed-{i}"),
            Position::default(),
            None,
            None,
        )?;
        inp.project = Some(proj_a_id);
        let created = store
            .create_item(&context(store.as_ref(), 400 + i).await?, inp, None)
            .await?
            .value;
        pag_ids.push(created.item.id);
    }
    for (i, &id) in pag_ids.iter().enumerate() {
        store
            .update_item(
                &context(store.as_ref(), 410 + i64::try_from(i).unwrap_or(0)).await?,
                id,
                ItemPatch {
                    title: Some(board_core::ItemTitle::parse(&format!("pag-ed-{i}"))?),
                    ..Default::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    let pag_req = |scope| crate::HostedActivityRequest {
        member: member1_id,
        scope,
        kinds: vec![ActivityKind::Edits],
        since: None,
        source: None,
        filter_boards: None,
        filter_projects: None,
        viewer: None,
    };
    for scope in [
        ActivityScope::AllBoards,
        ActivityScope::Board(board_a.board.id),
        ActivityScope::Project(proj_a_id),
    ] {
        let mut all_events = Vec::new();
        let mut next = None;
        let mut pages = 0usize;
        loop {
            let page = store
                .activity_hosted(pag_req(scope), PageRequest::new(Some(3), next)?)
                .await?;
            pages += 1;
            if pages == 1 {
                assert_eq!(
                    page.items.len(),
                    3,
                    "scope {scope:?}: first page must be full"
                );
                assert!(
                    page.next.is_some(),
                    "scope {scope:?}: first page must have a next token"
                );
            }
            all_events.extend(page.items);
            match page.next {
                Some(tok) => next = Some(tok),
                None => break,
            }
            assert!(pages <= 16, "scope {scope:?}: pagination did not terminate");
        }
        assert!(
            pages >= 2 && all_events.len() >= 6,
            "scope {scope:?}: expected multi-page traversal of all 6+ edits"
        );
        for ev in &all_events {
            assert!(
                matches!(
                    &ev.body,
                    EventBody::ItemUpdated { .. }
                        | EventBody::BoardUpdated { .. }
                        | EventBody::ItemBoardChanged { .. }
                ),
                "scope {scope:?}: non-Edits event in filtered page"
            );
        }
        for pair in all_events.windows(2) {
            assert!(
                pair[0].seq > pair[1].seq,
                "scope {scope:?}: seqs must be strictly descending without duplicates"
            );
        }
    }
    // Item scope: update item_a 6 times for a multi-page result.
    for i in 0..6i64 {
        store
            .update_item(
                &context(store.as_ref(), 420 + i).await?,
                item_a.item.id,
                ItemPatch {
                    title: Some(board_core::ItemTitle::parse(&format!("item-a-pag-{i}"))?),
                    ..Default::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    let mut item_all = Vec::new();
    let mut item_next = None;
    let mut item_pages = 0usize;
    loop {
        let page = store
            .activity_hosted(
                pag_req(ActivityScope::Item(item_a.item.id)),
                PageRequest::new(Some(3), item_next)?,
            )
            .await?;
        item_pages += 1;
        if item_pages == 1 {
            assert_eq!(page.items.len(), 3, "Item scope: first page must be full");
            assert!(
                page.next.is_some(),
                "Item scope: first page must have a next token"
            );
        }
        item_all.extend(page.items);
        match page.next {
            Some(tok) => item_next = Some(tok),
            None => break,
        }
        assert!(item_pages <= 16, "Item scope: pagination did not terminate");
    }
    assert!(item_pages >= 2 && item_all.len() >= 6);
    for pair in item_all.windows(2) {
        assert!(
            pair[0].seq > pair[1].seq,
            "Item scope: seqs must be strictly descending without duplicates"
        );
    }

    // Out-of-range number ref in filter_projects returns NotFound.
    assert_eq!(
        store
            .activity_hosted(
                crate::HostedActivityRequest {
                    member: member1_id,
                    scope: ActivityScope::AllBoards,
                    kinds: Vec::new(),
                    since: None,
                    source: None,
                    filter_boards: None,
                    filter_projects: Some(vec![ItemRef::Number(
                        BoardRef::Id(board_a.board.id),
                        u64::MAX,
                    )]),
                    viewer: None,
                },
                PageRequest::first(),
            )
            .await,
        Err(StoreError::NotFound { what: "item" })
    );

    // Numbered project filter via current board slug and via a board
    // slug alias after rename (verifies PG i64 binding and alias lookup).
    let old_slug = board_a.board.slug.clone();
    let by_slug = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: None,
                filter_boards: None,
                filter_projects: Some(vec![ItemRef::Number(
                    BoardRef::Slug(old_slug.clone()),
                    proj_a.item.number,
                )]),
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        !by_slug.items.is_empty(),
        "filter_projects by slug#N must return matching events"
    );
    let renamed_slug = board_core::BoardSlug::parse("hosted-act-a-renamed")?;
    store
        .update_board(
            &context(store.as_ref(), 430).await?,
            board_a.board.id,
            board_core::BoardPatch {
                slug: Some(renamed_slug),
                ..Default::default()
            },
        )
        .await?;
    let by_old_slug = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: Vec::new(),
                since: None,
                source: None,
                filter_boards: None,
                filter_projects: Some(vec![ItemRef::Number(
                    BoardRef::Slug(old_slug),
                    proj_a.item.number,
                )]),
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        !by_old_slug.items.is_empty(),
        "filter_projects by aliased slug#N must return matching events"
    );

    // Empty-matching kind (Fields) still reports the readable head cursor.
    let fields_only = store
        .activity_hosted(
            crate::HostedActivityRequest {
                member: member1_id,
                scope: ActivityScope::AllBoards,
                kinds: vec![ActivityKind::Fields],
                since: None,
                source: None,
                filter_boards: None,
                filter_projects: None,
                viewer: None,
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(fields_only.items.len(), 0);
    assert!(
        fields_only.cursor.seq >= page_tail.cursor.seq,
        "empty-kinds poll must preserve the readable head cursor"
    );

    // Readable head stays accurate past >16 consecutive newest withheld
    // cross-board events on board A (never falls back to Cursor::start or
    // lags behind the newest returned visible item).
    for i in 0..10i64 {
        let patch = if i % 2 == 0 {
            ItemPatch {
                remove_dependencies: vec![item_b_tid],
                ..Default::default()
            }
        } else {
            ItemPatch {
                add_dependencies: vec![item_b_tid],
                ..Default::default()
            }
        };
        store
            .update_item(&member2, item_a.item.id, patch, Precondition::default())
            .await?;
    }
    // 10 dependency toggles plus 10 more to exceed 16 consecutive withheld
    // cross-board events on board A.
    for i in 0..10i64 {
        let patch = if i % 2 == 0 {
            ItemPatch {
                remove_dependencies: vec![item_b_tid],
                ..Default::default()
            }
        } else {
            ItemPatch {
                add_dependencies: vec![item_b_tid],
                ..Default::default()
            }
        };
        store
            .update_item(&member2, item_a.item.id, patch, Precondition::default())
            .await?;
    }
    let deep_head = store
        .activity_hosted(
            req(member1_id, ActivityScope::AllBoards),
            PageRequest::first(),
        )
        .await?;
    assert!(
        !deep_head.items.is_empty(),
        "AllBoards must still return older visible events past >16 withheld rows"
    );
    assert!(
        deep_head.cursor.seq >= deep_head.items[0].seq,
        "AllBoards readable head {} must not lag behind newest visible item {}",
        deep_head.cursor.seq,
        deep_head.items[0].seq
    );

    Ok(())
}
