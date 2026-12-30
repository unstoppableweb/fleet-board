//! Cross-board moves preserve item identity while changing board-scoped state.

use super::{
    AgentId, Arc, CaseResult, ConflictReason, EventBody, Store, StoreError, Timestamp, WriteCtx,
    board_input, context, context_as, item_input, make_board, make_item, status_input, task_id,
};
use crate::{InboxFilter, NewAttachment, Written};
use board_core::{
    ActivityQuery, ActivityScope, ActorRef, AgentKind, AgentName, AttachmentId, BoardId,
    BoardWatchLevel, ContentType, Fingerprint, ItemChange, ItemId, ItemKind, ItemRef,
    LabelAppliesTo, LabelName, LabelRef, NewAgent, PageRequest, ProjectId, StatusCategory,
    StatusId, StatusRef, StatusRole, SubscriptionLevel, TokenDigest, Topic, WaitQuestion,
    WaitingQuestion,
    input::{ItemPatch, MarkDuplicate, NewLabel, Position, Precondition, SetOwner, SetWaiting},
};

fn project_id(id: ItemId) -> CaseResult<ProjectId> {
    match id {
        ItemId::Project(id) => Ok(id),
        ItemId::Task(_) => Err(StoreError::Invalid("project fixture expected".into())),
    }
}

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the conformance helper mirrors the public store method"
)]
async fn move_task(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    board: BoardId,
    status: Option<StatusRef>,
    project: Option<ProjectId>,
    precondition: Precondition,
    quota: u64,
) -> CaseResult<Written<board_core::ItemBoardMoved>> {
    store
        .move_item_board(ctx, item, board, status, project, None, precondition, quota)
        .await
}

fn label(name: &str) -> CaseResult<NewLabel> {
    Ok(NewLabel {
        name: LabelName::parse(name)?,
        color: None,
        description: None,
        group: None,
        applies_to: LabelAppliesTo::Task,
    })
}

async fn project(
    store: &dyn Store,
    ctx: &WriteCtx,
    board: BoardId,
    status: StatusId,
    title: &str,
) -> CaseResult<ItemId> {
    let mut input = item_input(board, Some(status), title, Position::Bottom, None, None)?;
    input.kind = ItemKind::Project;
    Ok(store.create_item(ctx, input, None).await?.value.item.id)
}

fn attachment_input(item: ItemId, label: &str, size: u64) -> CaseResult<NewAttachment> {
    Ok(NewAttachment {
        item,
        comment: None,
        blob: super::attachments::fixture_blob_digest(label, size)?,
        name: board_core::AttachmentName::sanitize("move.bin"),
        content_type: ContentType::parse("application/octet-stream")?,
        quota_bytes: u64::MAX,
        total_quota_bytes: u64::MAX,
        if_owner: None,
        if_board: None,
    })
}

async fn inbox_items(
    store: &dyn Store,
    ctx: &WriteCtx,
    topic: Topic,
) -> CaseResult<Vec<board_core::Message>> {
    Ok(store
        .list_inbox(
            actor_id(ctx)?,
            InboxFilter {
                topic: Some(topic),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items)
}

/// Keeps numbers and keys as aliases across moves, with one history entry per arrival.
#[doc(hidden)]
pub async fn move_board_identity_aliases_history_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let source = make_board(&store, "move-identity-source", 2).await?;
    let target = make_board(&store, "move-identity-target", 3).await?;
    let mut input = item_input(
        source.board.id,
        None,
        "identity survives",
        Position::Bottom,
        None,
        Some("move-key"),
    )?;
    input.description = board_core::Description::parse("keep this description")?;
    let expected_description = input.description.clone();
    let key_fingerprint = Fingerprint::from_bytes([1; 32]);
    let original = store
        .create_item(&actor, input, Some(key_fingerprint.clone()))
        .await?
        .value
        .item;

    // Board and item aliases compose: old references first resolve the former
    // board slug, then the moved task's former board-local number or key.
    store
        .update_board(
            &actor,
            source.board.id,
            board_core::BoardPatch {
                slug: Some("move-identity-middle".parse()?),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;
    store
        .update_board(
            &actor,
            source.board.id,
            board_core::BoardPatch {
                slug: Some("move-identity-current".parse()?),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;

    // From a named client: every event of the move records its surface.
    let move_written = move_task(
        store.as_ref(),
        &WriteCtx {
            surface: Some(board_core::Surface::Cli),
            ..actor.clone()
        },
        original.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert!(
        move_written.events.len() >= 2,
        "a board move writes several events"
    );
    assert!(
        move_written
            .events
            .iter()
            .all(|event| event.surface == Some(board_core::Surface::Cli))
    );
    let moved = move_written.value;
    assert_eq!(moved.item.id, original.id);
    assert_eq!(moved.item.board_id, target.board.id);
    assert_eq!(moved.item.number, 1);
    assert_eq!(moved.item.key, original.key);
    assert_eq!(moved.from.board_id, source.board.id);
    assert_eq!(moved.from.number, original.number);

    let source_number: ItemRef = format!("{}#{}", source.board.slug, original.number).parse()?;
    let target_number: ItemRef = format!("{}#{}", target.board.slug, moved.item.number).parse()?;
    let target_key: ItemRef = format!("{}/move-key", target.board.slug).parse()?;
    let source_key: ItemRef = format!("{}/move-key", source.board.slug).parse()?;
    assert_eq!(store.resolve_item(&source_number).await?, original.id);
    assert_eq!(store.resolve_item(&target_number).await?, original.id);
    assert_eq!(store.resolve_item(&source_key).await?, original.id);

    let replayed = store
        .create_item(
            &actor,
            item_input(
                source.board.id,
                None,
                "identity survives",
                Position::Bottom,
                None,
                Some("move-key"),
            )?,
            Some(key_fingerprint),
        )
        .await?
        .value;
    assert!(!replayed.created);
    assert_eq!(replayed.item.id, original.id);
    assert!(matches!(
        store
            .create_item(
                &actor,
                item_input(
                    source.board.id,
                    None,
                    "different request",
                    Position::Bottom,
                    None,
                    Some("move-key"),
                )?,
                Some(Fingerprint::from_bytes([9; 32])),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { item }))
            if item == original.id
    ));

    let alias_move_source = make_board(&store, "move-key-alias-source", 6).await?;
    let alias_move_item = store
        .create_item(
            &actor,
            item_input(
                alias_move_source.board.id,
                None,
                "cannot move into a reserved key",
                Position::Bottom,
                None,
                Some("move-key"),
            )?,
            Some(Fingerprint::from_bytes([10; 32])),
        )
        .await?
        .value
        .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            alias_move_item.id,
            source.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { item }))
            if item == original.id
    ));

    assert!(matches!(
        store
            .create_item(
                &actor,
                item_input(
                    source.board.id,
                    None,
                    "fresh create with reserved key",
                    Position::Bottom,
                    None,
                    Some("move-key"),
                )?,
                Some(Fingerprint::from_bytes([11; 32])),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { item }))
            if item == original.id
    ));

    let clash_source = make_board(&store, "move-key-clash-source", 4).await?;
    let clash_target = make_board(&store, "move-key-clash-target", 5).await?;
    let source_keyed = store
        .create_item(
            &actor,
            item_input(
                clash_source.board.id,
                None,
                "source key",
                Position::Bottom,
                None,
                Some("same-key"),
            )?,
            Some(Fingerprint::from_bytes([2; 32])),
        )
        .await?
        .value
        .item;
    let target_keyed = store
        .create_item(
            &actor,
            item_input(
                clash_target.board.id,
                None,
                "target key",
                Position::Bottom,
                None,
                Some("same-key"),
            )?,
            Some(Fingerprint::from_bytes([3; 32])),
        )
        .await?
        .value
        .item;
    let clash_source_key: ItemRef = format!("{}/same-key", clash_source.board.slug).parse()?;
    let clash_target_key: ItemRef = format!("{}/same-key", clash_target.board.slug).parse()?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            source_keyed.id,
            clash_target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { item }))
            if item == target_keyed.id
    ));
    assert_eq!(
        store.get_item(source_keyed.id).await?.value.card.board_id,
        clash_source.board.id
    );
    assert_eq!(
        store.resolve_item(&clash_source_key).await?,
        source_keyed.id
    );
    assert_eq!(
        store.resolve_item(&clash_target_key).await?,
        target_keyed.id
    );
    let clash_alias: ItemRef =
        format!("{}#{}", clash_source.board.slug, source_keyed.number).parse()?;
    assert_eq!(store.resolve_item(&clash_alias).await?, source_keyed.id);
    assert_eq!(store.resolve_item(&target_key).await?, original.id);
    assert_eq!(store.resolve_item(&source_key).await?, original.id);

    let moved_back = move_task(
        store.as_ref(),
        &actor,
        original.id,
        source.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(moved_back.value.item.id, original.id);
    assert_eq!(moved_back.value.item.board_id, source.board.id);
    assert_eq!(moved_back.value.item.number, 2);
    assert_eq!(moved_back.value.item.key, original.key);
    assert_eq!(
        store.get_item(original.id).await?.value.description,
        expected_description
    );
    assert_eq!(store.resolve_item(&source_number).await?, original.id);
    assert_eq!(store.resolve_item(&target_number).await?, original.id);

    let history = store
        .item_history(original.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(
                event.body,
                EventBody::ItemBoardChanged {
                    departure: false,
                    ..
                }
            ))
            .count(),
        2
    );
    assert!(history.iter().all(|event| !matches!(
        event.body,
        EventBody::ItemBoardChanged {
            departure: true,
            ..
        }
    )));
    let activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(original.id),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert!(activity.items.iter().all(|event| !matches!(
        event.body,
        EventBody::ItemBoardChanged {
            departure: true,
            ..
        }
    )));
    let changes = moved_back
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemBoardChanged { departure, .. } => Some((*departure, event.board)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        changes,
        vec![
            (true, Some(target.board.id)),
            (false, Some(source.board.id))
        ]
    );

    let returned_source_number: ItemRef =
        format!("{}#{}", source.board.slug, moved_back.value.item.number).parse()?;
    let moved_again = move_task(
        store.as_ref(),
        &actor,
        original.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?
    .value
    .item;
    assert_eq!(moved_again.key, original.key);
    let returned_target_number: ItemRef =
        format!("{}#{}", target.board.slug, moved_again.number).parse()?;
    for reference in [
        &source_number,
        &target_number,
        &returned_source_number,
        &returned_target_number,
        &source_key,
        &target_key,
    ] {
        assert_eq!(store.resolve_item(reference).await?, original.id);
    }
    // Keep the task alive when deleting a board that holds its old aliases.
    move_task(
        store.as_ref(),
        &actor,
        original.id,
        source.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;

    store.delete_board(&actor, target.board.id).await?;
    assert!(matches!(
        store.resolve_item(&target_number).await,
        Err(StoreError::NotFound { .. })
    ));
    store
        .delete_item(&actor, original.id, false, false, Precondition::default())
        .await?;
    assert!(matches!(
        store.resolve_item(&source_number).await,
        Err(StoreError::NotFound { .. })
    ));
    // A separate A→B→C chain keeps both source boards for key-reuse checks.
    let chain_a = make_board(&store, "move-chain-a", 10).await?;
    let chain_b = make_board(&store, "move-chain-b", 11).await?;
    let chain_c = make_board(&store, "move-chain-c", 12).await?;
    let chain = store
        .create_item(
            &actor,
            item_input(
                chain_a.board.id,
                None,
                "chain identity",
                Position::Bottom,
                None,
                Some("chain-key"),
            )?,
            Some(Fingerprint::from_bytes([11; 32])),
        )
        .await?
        .value
        .item;
    let mut references = vec![
        format!("{}#{}", chain_a.board.slug, chain.number).parse::<ItemRef>()?,
        format!("{}/chain-key", chain_a.board.slug).parse::<ItemRef>()?,
    ];
    for board in [&chain_b.board, &chain_c.board] {
        let arrival = move_task(
            store.as_ref(),
            &actor,
            chain.id,
            board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?
        .value
        .item;
        assert_eq!(arrival.key, chain.key);
        references.push(format!("{}#{}", board.slug, arrival.number).parse()?);
        references.push(format!("{}/chain-key", board.slug).parse()?);
        for reference in &references {
            assert_eq!(store.resolve_item(reference).await?, chain.id);
        }
    }
    store
        .delete_item(&actor, chain.id, false, false, Precondition::default())
        .await?;
    for reference in &references {
        assert!(matches!(
            store.resolve_item(reference).await,
            Err(StoreError::NotFound { .. })
        ));
    }
    for board in [&chain_a.board, &chain_b.board, &chain_c.board] {
        let replacement = store
            .create_item(
                &actor,
                item_input(
                    board.id,
                    None,
                    "released key",
                    Position::Bottom,
                    None,
                    Some("chain-key"),
                )?,
                Some(Fingerprint::from_bytes([12; 32])),
            )
            .await?
            .value;
        assert!(replacement.created);
        assert_ne!(replacement.item.id, chain.id);
        let key_ref: ItemRef = format!("{}/chain-key", board.slug).parse()?;
        assert_eq!(store.resolve_item(&key_ref).await?, replacement.item.id);
    }
    Ok(())
}

/// Maps status, project, parent and labels, and handles protected duplicate and child cases.
#[doc(hidden)]
pub async fn move_board_status_associations_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 10).await?;
    let source = make_board(&store, "move-assoc-source", 11).await?;
    let target = make_board(&store, "move-assoc-target", 12).await?;
    let source_active = source
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Active)
        .ok_or_else(|| StoreError::Internal("active fixture status is missing".into()))?;
    let target_done = target
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("done fixture status is missing".into()))?;
    let target_active = target
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Active)
        .ok_or_else(|| StoreError::Internal("active fixture status is missing".into()))?;

    let no_active_board = store
        .create_board(
            &actor,
            board_input(
                "move-no-active",
                Some(vec![
                    status_input("Ready", StatusCategory::Queued)?,
                    status_input("Finished", StatusCategory::Done)?,
                ]),
            )?,
        )
        .await?
        .value;
    let no_status_item = make_item(
        &store,
        source.board.id,
        Some(source_active.id),
        "status has no mapping",
        13,
    )
    .await?
    .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            no_status_item.id,
            no_active_board.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::NoStatusInCategory {
            category: StatusCategory::Active
        }))
    ));
    assert_eq!(
        store.get_item(no_status_item.id).await?.value.card.board_id,
        source.board.id
    );

    let active_item = make_item(
        &store,
        source.board.id,
        Some(source_active.id),
        "maps to target active status",
        13,
    )
    .await?
    .item;
    let active_move = move_task(
        store.as_ref(),
        &actor,
        active_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(active_move.value.item.status_id, target_active.id);

    let source_done = source
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("source done fixture status is missing".into()))?;
    let done_item = make_item(
        &store,
        source.board.id,
        Some(source_done.id),
        "keeps completion time",
        13,
    )
    .await?
    .item;
    assert!(done_item.completed_at.is_some());
    let done_move = move_task(
        store.as_ref(),
        &actor,
        done_item.id,
        target.board.id,
        Some(StatusRef::Id(target_done.id)),
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(done_move.value.item.completed_at, done_item.completed_at);

    let source_project = project(
        store.as_ref(),
        &actor,
        source.board.id,
        source.project_statuses[0].id,
        "source project",
    )
    .await?;
    let target_project = project(
        store.as_ref(),
        &actor,
        target.board.id,
        target.project_statuses[0].id,
        "target project",
    )
    .await?;
    let source_project_id = project_id(source_project)?;
    let target_project_id = project_id(target_project)?;
    let source_label = store
        .create_label(&actor, source.board.id, label("Bug")?)
        .await?
        .value;
    let source_feature_label = store
        .create_label(&actor, source.board.id, label("Feature")?)
        .await?
        .value;
    let dropped_label = store
        .create_label(&actor, source.board.id, label("source-only")?)
        .await?
        .value;
    let target_group = store
        .create_label(&actor, target.board.id, label("Type")?)
        .await?
        .value;
    let mut target_label_input = label("bug")?;
    target_label_input.group = Some(target_group.id);
    let target_label = store
        .create_label(&actor, target.board.id, target_label_input)
        .await?
        .value;
    let mut target_feature_input = label("feature")?;
    target_feature_input.group = Some(target_group.id);
    let target_feature_label = store
        .create_label(&actor, target.board.id, target_feature_input)
        .await?
        .value;

    let parent = make_item(&store, source.board.id, None, "parent", 14)
        .await?
        .item;
    let child = make_item(&store, source.board.id, None, "child", 15)
        .await?
        .item;
    store
        .update_item(
            &actor,
            child.id,
            ItemPatch {
                project: Some(Some(source_project_id)),
                parent: Some(Some(task_id(parent.id)?)),
                add_labels: vec![
                    LabelRef::Id(source_label.id),
                    LabelRef::Id(source_feature_label.id),
                    LabelRef::Id(dropped_label.id),
                ],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            parent.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::HasChildren {
            count: 1
        }))
    ));
    let moved = move_task(
        store.as_ref(),
        &actor,
        child.id,
        target.board.id,
        None,
        Some(target_project_id),
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(moved.value.item.status_id, target.task_statuses[0].id);
    assert_eq!(moved.value.item.project_id, Some(target_project_id));
    assert_eq!(moved.value.item.parent_id, None);
    assert_eq!(moved.value.item.labels, vec![target_label.id]);
    assert_eq!(moved.value.dropped_labels.len(), 2);
    assert!(
        moved
            .value
            .dropped_labels
            .iter()
            .any(|label| label.id == dropped_label.id)
    );
    assert!(
        moved
            .value
            .dropped_labels
            .iter()
            .any(|label| label.id == source_feature_label.id)
    );
    assert_ne!(target_label.id, target_feature_label.id);
    assert_eq!(
        moved.value.cleared.project.as_ref().map(|item| item.id),
        Some(source_project)
    );
    assert_eq!(
        moved.value.cleared.parent.as_ref().map(|item| item.id),
        Some(parent.id)
    );
    assert_eq!(
        store.get_item(parent.id).await?.value.card.child_count,
        Some(0)
    );
    assert_eq!(
        store.get_item(source_project).await?.value.card.task_count,
        Some(0)
    );
    assert_eq!(
        store.get_item(target_project).await?.value.card.task_count,
        Some(1)
    );
    let arrival = moved
        .events
        .iter()
        .find(|event| {
            matches!(
                event.body,
                EventBody::ItemBoardChanged {
                    departure: false,
                    ..
                }
            )
        })
        .ok_or_else(|| StoreError::Internal("move arrival event is missing".into()))?;
    let has_project_and_parent_changes = |changes: &[ItemChange]| {
        changes.iter().any(|change| {
            matches!(
                change,
                ItemChange::ProjectId {
                    from: Some(from),
                    to: Some(to),
                } if from.id == source_project && to.id == target_project
            )
        }) && changes.iter().any(|change| {
            matches!(
                change,
                ItemChange::ParentId {
                    from: Some(from),
                    to: None,
                } if from.id == parent.id
            )
        })
    };
    assert!(matches!(
        &arrival.body,
        EventBody::ItemBoardChanged { changes, .. }
            if changes.iter().any(|change| matches!(change, ItemChange::Board { .. }))
                && has_project_and_parent_changes(changes)
                && changes.iter().any(|change| matches!(
                    change,
                    ItemChange::ProjectId {
                        from: Some(from),
                        to: Some(to),
                    } if from.board.as_ref().is_some_and(|board| board.id == source.board.id)
                        && to.board.is_none()
                ))
                && changes.iter().any(|change| matches!(
                    change,
                    ItemChange::ParentId {
                        from: Some(from),
                        to: None,
                    } if from.board.as_ref().is_some_and(|board| board.id == source.board.id)
                ))
                && changes.iter().any(|change| matches!(
                    change,
                    ItemChange::Labels { added, removed }
                        if added.iter().map(|label| label.id).collect::<Vec<_>>() == [target_label.id]
                            && removed.iter().any(|label| label.id == source_feature_label.id)
                ))
    ));
    let history = store
        .item_history(child.id, PageRequest::first())
        .await?
        .items;
    let history_arrival = history
        .iter()
        .find(|event| {
            matches!(
                event.body,
                EventBody::ItemBoardChanged {
                    departure: false,
                    ..
                }
            )
        })
        .ok_or_else(|| StoreError::Internal("move arrival is missing from item history".into()))?;
    assert!(matches!(
        &history_arrival.body,
        EventBody::ItemBoardChanged { changes, .. }
            if has_project_and_parent_changes(changes)
    ));
    let departure = moved
        .events
        .iter()
        .find(|event| {
            matches!(
                event.body,
                EventBody::ItemBoardChanged {
                    departure: true,
                    ..
                }
            )
        })
        .ok_or_else(|| StoreError::Internal("move departure event is missing".into()))?;
    assert!(matches!(
        &departure.body,
        EventBody::ItemBoardChanged { changes, .. }
            if changes.iter().any(|change| matches!(
                change,
                ItemChange::ProjectId {
                    from: Some(from),
                    to: Some(to),
                } if from.board.is_none()
                    && to.board.as_ref().is_some_and(|board| board.id == target.board.id)
            ))
                && changes.iter().any(|change| matches!(
                    change,
                    ItemChange::ParentId {
                        from: Some(from),
                        to: None,
                    } if from.board.is_none()
                ))
    ));
    let source_activity = store
        .activity(
            board_core::ActivityQuery {
                scope: board_core::ActivityScope::Project(source_project_id),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?
        .items;
    let target_activity = store
        .activity(
            board_core::ActivityQuery {
                scope: board_core::ActivityScope::Project(target_project_id),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?
        .items;
    let source_move_activity: Vec<_> = source_activity
        .iter()
        .filter(|event| {
            event.item == Some(child.id)
                && matches!(
                    event.body,
                    EventBody::ItemBoardChanged {
                        departure: true,
                        ..
                    }
                )
        })
        .collect();
    let target_move_activity: Vec<_> = target_activity
        .iter()
        .filter(|event| {
            event.item == Some(child.id)
                && matches!(
                    event.body,
                    EventBody::ItemBoardChanged {
                        departure: false,
                        ..
                    }
                )
        })
        .collect();
    assert_eq!(source_move_activity.len(), 1);
    assert_eq!(source_move_activity[0].seq, departure.seq);
    assert_eq!(source_move_activity[0].board, Some(source.board.id));
    assert_eq!(target_move_activity.len(), 1);
    assert_eq!(target_move_activity[0].seq, arrival.seq);
    assert_eq!(target_move_activity[0].board, Some(target.board.id));

    let invalid_project_item = make_item(&store, source.board.id, None, "invalid project", 16)
        .await?
        .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            invalid_project_item.id,
            target.board.id,
            None,
            Some(source_project_id),
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Invalid(_))
    ));
    let cleared_project_item = make_item(&store, source.board.id, None, "clear project", 20)
        .await?
        .item;
    store
        .update_item(
            &actor,
            cleared_project_item.id,
            ItemPatch {
                project: Some(Some(source_project_id)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let cleared_project = move_task(
        store.as_ref(),
        &actor,
        cleared_project_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?
    .value;
    assert_eq!(cleared_project.item.project_id, None);
    assert_eq!(
        cleared_project
            .cleared
            .project
            .as_ref()
            .map(|project| project.id),
        Some(source_project)
    );

    let duplicate = make_item(&store, source.board.id, None, "duplicate task", 17)
        .await?
        .item;
    let canonical = make_item(&store, source.board.id, None, "canonical task", 18)
        .await?
        .item;
    store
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
    let foreign_status = source.task_statuses[0].id;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            duplicate.id,
            target.board.id,
            Some(StatusRef::Id(foreign_status)),
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Invalid(reason))
            if reason == "a duplicate task keeps its Duplicate status when it moves; move it out of Duplicate first"
    ));
    let moved_duplicate = move_task(
        store.as_ref(),
        &actor,
        duplicate.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?
    .value;
    let duplicate_status = store
        .list_statuses(target.board.id, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
        .ok_or_else(|| StoreError::Internal("target duplicate status was not seeded".into()))?;
    assert_eq!(moved_duplicate.item.status_id, duplicate_status.id);
    assert_eq!(
        moved_duplicate.item.duplicate_of.map(|related| related.id),
        Some(canonical.id)
    );
    let plain = make_item(&store, source.board.id, None, "plain task", 19)
        .await?
        .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            plain.id,
            target.board.id,
            Some(StatusRef::Id(duplicate_status.id)),
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { status }))
            if status == duplicate_status.id
    ));
    Ok(())
}

/// Keeps dependency edges, recounts dependents when done-ness changes and transfers quota bytes.
#[doc(hidden)]
pub async fn move_board_dependencies_and_quota_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 30).await?;
    let source = make_board(&store, "move-deps-source", 31).await?;
    let target = make_board(&store, "move-deps-target", 32).await?;
    let prerequisite = make_item(&store, source.board.id, None, "prerequisite", 33)
        .await?
        .item;
    let mut moving_input = item_input(
        source.board.id,
        None,
        "moves with a dependency",
        Position::Bottom,
        None,
        None,
    )?;
    moving_input.dependencies.push(task_id(prerequisite.id)?);
    moving_input.owner = Some(actor_id(&actor)?);
    let moving = store
        .create_item(&actor, moving_input, None)
        .await?
        .value
        .item;
    let mut dependent_input = item_input(
        source.board.id,
        None,
        "dependent stays on source",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input.dependencies.push(task_id(moving.id)?);
    dependent_input.owner = Some(actor_id(&actor)?);
    let dependent = store
        .create_item(&actor, dependent_input, None)
        .await?
        .value
        .item;
    let target_item = make_item(
        &store,
        target.board.id,
        None,
        "target already uses quota",
        34,
    )
    .await?
    .item;
    store
        .add_attachment(&actor, attachment_input(moving.id, "move-source-blob", 7)?)
        .await?;
    store
        .add_attachment(
            &actor,
            attachment_input(target_item.id, "move-target-blob", 5)?,
        )
        .await?;
    assert_eq!(dependent.open_deps, Some(1));

    let done_status = target
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("done fixture status is missing".into()))?;
    let head = store.head().await?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &actor,
            moving.id,
            target.board.id,
            Some(StatusRef::Id(done_status.id)),
            None,
            Precondition::default(),
            10,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used: 5,
            limit: 10,
        }))
    ));
    assert_eq!(store.head().await?, head);
    assert_eq!(
        store.get_item(moving.id).await?.value.card.board_id,
        source.board.id
    );
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );

    let non_owner = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(34),
        ..actor.clone()
    };
    let moved = move_task(
        store.as_ref(),
        &non_owner,
        moving.id,
        target.board.id,
        Some(StatusRef::Id(done_status.id)),
        None,
        Precondition::default(),
        12,
    )
    .await?;
    assert_eq!(moved.value.item.status_id, done_status.id);
    assert_eq!(moved.value.item.owner_assigned_at, moving.owner_assigned_at);
    assert_eq!(moved.value.item.owner_active_at, moving.owner_active_at);
    let moved_detail = store.get_item(moving.id).await?.value;
    assert_eq!(moved_detail.dependencies.len(), 1);
    assert_eq!(moved_detail.dependencies[0].id, task_id(prerequisite.id)?);
    assert_eq!(
        moved_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| board.id),
        Some(source.board.id)
    );
    let dependent_detail = store.get_item(dependent.id).await?.value;
    assert_eq!(dependent_detail.card.open_deps, Some(0));
    assert_eq!(dependent_detail.card.dep_count, Some(1));
    assert_eq!(dependent_detail.dependencies[0].id, task_id(moving.id)?);
    assert_eq!(
        dependent_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| board.id),
        Some(target.board.id)
    );
    assert!(moved.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, .. }
            if item.id == dependent.id && fields.iter().any(|field| field == "open_deps")
    )));
    assert_eq!(store.attachment_bytes_total().await?, 12);
    assert_eq!(
        store
            .attachment_admission(moving.id, None, actor_id(&actor)?)
            .await?
            .used_bytes,
        12
    );
    assert_eq!(
        store
            .attachment_admission(prerequisite.id, None, actor_id(&actor)?)
            .await?
            .used_bytes,
        0
    );
    assert_eq!(
        store
            .list_attachments(moving.id, None, PageRequest::first())
            .await?
            .items
            .len(),
        1
    );
    let source_open = source
        .task_statuses
        .iter()
        .find(|status| status.category != StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("open fixture status is missing".into()))?;
    let reopened = move_task(
        store.as_ref(),
        &context(store.as_ref(), 35).await?,
        moving.id,
        source.board.id,
        Some(StatusRef::Id(source_open.id)),
        None,
        Precondition::default(),
        12,
    )
    .await?;
    assert_eq!(reopened.value.item.owner_assigned_at, Some(Timestamp(35)));
    assert_eq!(reopened.value.item.owner_active_at, Some(Timestamp(35)));
    let dependent_after = store.get_item(dependent.id).await?.value.card;
    assert_eq!(dependent_after.open_deps, Some(1));
    assert_eq!(dependent_after.status_id, dependent.status_id);
    assert_eq!(dependent_after.owner_assigned_at, Some(actor.now));
    assert_eq!(dependent_after.owner_active_at, Some(actor.now));
    Ok(())
}

/// Auto-joins active people and sends one arrival notice to subscribers and target watchers.
#[doc(hidden)]
pub async fn move_board_people_notifications_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 40).await?;
    let source = make_board(&store, "move-people-source", 41).await?;
    let target = make_board(&store, "move-people-target", 42).await?;
    let owner = context_as(store.as_ref(), "move-people-owner", 43).await?;
    let subscriber = context_as(store.as_ref(), "move-people-subscriber", 44).await?;
    let waiter = context_as(store.as_ref(), "move-people-waiter", 45).await?;
    let overlap = context_as(store.as_ref(), "move-people-overlap", 46).await?;
    let watcher = context_as(store.as_ref(), "move-people-watcher", 47).await?;
    let source_watcher = context_as(store.as_ref(), "move-people-source-watcher", 48).await?;
    let item = make_item(&store, source.board.id, None, "people follow the task", 49)
        .await?
        .item;
    store
        .set_owner(
            &actor,
            item.id,
            SetOwner {
                owner: Some(actor_id(&owner)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &actor,
            item.id,
            vec![actor_id(&subscriber)?, actor_id(&overlap)?],
            Some(SubscriptionLevel::Status),
            Precondition::default(),
        )
        .await?;
    store
        .set_waiting(
            &actor,
            item.id,
            SetWaiting {
                agent: actor_id(&waiter)?,
                question: board_core::WaitingQuestion::parse("Please review the move")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    store.join_board(&overlap, target.board.id).await?;
    store.join_board(&watcher, target.board.id).await?;
    store.join_board(&source_watcher, source.board.id).await?;
    store
        .watch_board(&overlap, target.board.id, BoardWatchLevel::New)
        .await?;
    store
        .watch_board(&watcher, target.board.id, BoardWatchLevel::New)
        .await?;
    store
        .watch_board(&source_watcher, source.board.id, BoardWatchLevel::New)
        .await?;
    for ctx in [
        &owner,
        &subscriber,
        &waiter,
        &overlap,
        &watcher,
        &source_watcher,
    ] {
        store.mark_read(ctx, None).await?;
    }

    let moved = move_task(
        store.as_ref(),
        &actor,
        item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    let joined = moved
        .value
        .joined
        .iter()
        .map(|agent| agent.id)
        .collect::<std::collections::BTreeSet<_>>();
    for ctx in [&owner, &subscriber, &waiter] {
        assert!(joined.contains(&actor_id(ctx)?));
    }
    let detail = store.get_item(item.id).await?.value;
    assert_eq!(
        detail.card.owner.as_ref().map(|agent| agent.id),
        Some(actor_id(&owner)?)
    );
    assert_eq!(
        detail.card.waiting_on.as_ref().map(|agent| agent.id),
        Some(actor_id(&waiter)?)
    );
    assert!(detail.card.subscriber_ids.contains(&actor_id(&subscriber)?));

    assert_eq!(
        inbox_items(store.as_ref(), &overlap, Topic::Board)
            .await?
            .len(),
        1
    );
    assert_eq!(
        inbox_items(store.as_ref(), &overlap, Topic::ItemCreated)
            .await?
            .len(),
        0
    );
    assert_eq!(
        inbox_items(store.as_ref(), &watcher, Topic::ItemCreated)
            .await?
            .len(),
        1
    );
    assert_eq!(
        inbox_items(store.as_ref(), &subscriber, Topic::Board)
            .await?
            .len(),
        1
    );
    assert_eq!(
        inbox_items(store.as_ref(), &owner, Topic::Board)
            .await?
            .len(),
        1
    );
    assert_eq!(
        inbox_items(store.as_ref(), &source_watcher, Topic::ItemCreated)
            .await?
            .len(),
        0
    );

    let expired_owner = register_expiring_agent(store.as_ref(), "move-expired-owner", 60).await?;
    let expired_subscriber =
        register_expiring_agent(store.as_ref(), "move-expired-subscriber", 60).await?;
    let expired_item = make_item(&store, source.board.id, None, "expired people", 50)
        .await?
        .item;
    let mut early = actor.clone();
    early.now = Timestamp(51);
    store
        .set_owner(
            &early,
            expired_item.id,
            SetOwner {
                owner: Some(expired_owner.id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &early,
            expired_item.id,
            vec![expired_subscriber.id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let mut late = actor.clone();
    late.now = Timestamp(60_051);
    let expired_move = move_task(
        store.as_ref(),
        &late,
        expired_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert!(
        !expired_move
            .value
            .joined
            .iter()
            .any(|agent| agent.id == expired_owner.id || agent.id == expired_subscriber.id)
    );
    let expired_detail = store.get_item(expired_item.id).await?.value;
    assert_eq!(
        expired_detail.card.owner.as_ref().map(|agent| agent.id),
        Some(expired_owner.id)
    );
    assert!(
        expired_detail
            .card
            .subscriber_ids
            .contains(&expired_subscriber.id)
    );
    let target_members = store
        .list_members(target.board.id, PageRequest::first())
        .await?;
    assert!(
        !target_members
            .items
            .iter()
            .any(|member| member.agent.id == expired_owner.id
                || member.agent.id == expired_subscriber.id)
    );

    let inactive = context_as(store.as_ref(), "move-disabled-subscriber", 70).await?;
    let inactive_id = actor_id(&inactive)?;
    let inactive_item = make_item(&store, source.board.id, None, "inactive subscriber", 71)
        .await?
        .item;
    let mut later = actor.clone();
    later.now = Timestamp(72);
    store
        .add_subscribers(
            &later,
            inactive_item.id,
            vec![inactive_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let local_admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(73),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store
        .disable_agent(&local_admin, actor_id(&inactive)?)
        .await?;
    later.now = Timestamp(74);
    let inactive_move = move_task(
        store.as_ref(),
        &later,
        inactive_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert!(
        !inactive_move
            .value
            .joined
            .iter()
            .any(|agent| agent.id == inactive_id)
    );
    let inactive_detail = store.get_item(inactive_item.id).await?.value;
    assert!(inactive_detail.card.subscriber_ids.contains(&inactive_id));
    let target_members = store
        .list_members(target.board.id, PageRequest::first())
        .await?;
    assert!(
        !target_members
            .items
            .iter()
            .any(|member| member.agent.id == inactive_id)
    );
    Ok(())
}

async fn register_expiring_agent(
    store: &dyn Store,
    name: &str,
    ttl_secs: u64,
) -> CaseResult<board_core::Agent> {
    let name = AgentName::parse(name)?;
    let mut bytes = [0_u8; 32];
    for (index, byte) in name.as_str().bytes().enumerate() {
        bytes[index % bytes.len()] ^= byte;
    }
    let ctx = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(50),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    Ok(store
        .register_agent(
            &ctx,
            NewAgent {
                name,
                parent: None,
                ttl_secs: Some(ttl_secs),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new(bytes),
        )
        .await?
        .value)
}

/// Enforces source and destination membership, creator/owner/admin roles and local-admin attribution.
#[doc(hidden)]
pub async fn move_board_permissions_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 70).await?;
    let source = make_board(&store, "move-permissions-source", 71).await?;
    let target = make_board(&store, "move-permissions-target", 72).await?;
    store
        .update_board(
            &admin,
            source.board.id,
            board_core::BoardPatch {
                move_policy: Some(board_core::MovePolicy::Owner),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;

    let creator = context_as(store.as_ref(), "move-permissions-creator", 73).await?;
    store.join_board(&creator, source.board.id).await?;
    store.join_board(&creator, target.board.id).await?;
    let created_by_member = store
        .create_item(
            &creator,
            item_input(
                source.board.id,
                None,
                "creator may move",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let creator_move = move_task(
        store.as_ref(),
        &creator,
        created_by_member.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(creator_move.value.item.board_id, target.board.id);

    let former_creator_item = store
        .create_item(
            &creator,
            item_input(
                source.board.id,
                None,
                "former creator cannot move",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    store.leave_board(&creator, source.board.id).await?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &creator,
            former_creator_item.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(
            board_core::ConflictReason::NotAMember { board: denied }
        )) if denied == source.board.id
    ));

    let owner = context_as(store.as_ref(), "move-permissions-owner", 75).await?;
    let owner_item = make_item(&store, source.board.id, None, "owner may move", 76)
        .await?
        .item;
    store
        .set_owner(
            &admin,
            owner_item.id,
            SetOwner {
                owner: Some(actor_id(&owner)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store.join_board(&owner, source.board.id).await?;
    store.join_board(&owner, target.board.id).await?;
    let owner_move = move_task(
        store.as_ref(),
        &owner,
        owner_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(owner_move.value.item.board_id, target.board.id);
    assert_eq!(owner_move.value.item.owner_active_at, Some(owner.now));

    let former_owner_item = make_item(
        &store,
        source.board.id,
        None,
        "former owner cannot move",
        76,
    )
    .await?
    .item;
    store
        .set_owner(
            &admin,
            former_owner_item.id,
            SetOwner {
                owner: Some(actor_id(&owner)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store.leave_board(&owner, source.board.id).await?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &owner,
            former_owner_item.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(
            board_core::ConflictReason::NotAMember { board: denied }
        )) if denied == source.board.id
    ));

    let admin_owned_item = make_item(
        &store,
        source.board.id,
        None,
        "admin preserves owner activity",
        76,
    )
    .await?
    .item;
    store
        .set_owner(
            &admin,
            admin_owned_item.id,
            SetOwner {
                owner: Some(actor_id(&owner)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let owner_activity_before = store
        .get_item(admin_owned_item.id)
        .await?
        .value
        .card
        .owner_active_at;
    move_task(
        store.as_ref(),
        &admin,
        admin_owned_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(
        store
            .get_item(admin_owned_item.id)
            .await?
            .value
            .card
            .owner_active_at,
        owner_activity_before
    );

    let admin_item = make_item(&store, source.board.id, None, "admin may move", 77)
        .await?
        .item;
    let admin_move = move_task(
        store.as_ref(),
        &admin,
        admin_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(admin_move.value.item.board_id, target.board.id);

    let member = context_as(store.as_ref(), "move-permissions-member", 78).await?;
    store.join_board(&member, source.board.id).await?;
    store.join_board(&member, target.board.id).await?;
    let member_item = make_item(&store, source.board.id, None, "member cannot move", 79)
        .await?
        .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &member,
            member_item.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Forbidden(
            crate::ForbiddenReason::MoveBoardSource { .. }
        ))
    ));

    let no_target_member = context_as(store.as_ref(), "move-permissions-no-target", 80).await?;
    store.join_board(&no_target_member, source.board.id).await?;
    let target_nonmember_item = make_item(
        &store,
        source.board.id,
        None,
        "target membership required",
        81,
    )
    .await?
    .item;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &no_target_member,
            target_nonmember_item.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board })) if board == target.board.id
    ));

    let admin_item = make_item(&store, source.board.id, None, "local admin may move", 82)
        .await?
        .item;
    let attributed_agent = no_target_member
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let local_admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: attributed_agent.clone(),
        },
        now: Timestamp(83),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let local_move = move_task(
        store.as_ref(),
        &local_admin,
        admin_item.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert!(
        local_move
            .events
            .iter()
            .filter(|event| matches!(event.body, EventBody::ItemBoardChanged { .. }))
            .all(|event| {
                event.actor == Some(attributed_agent.id)
                    && event.actor_name == attributed_agent.name.as_str()
                    && event.via == Some(board_core::EventVia::LocalAdmin)
            })
    );
    Ok(())
}

/// Aborts the full move transaction when auto-joining the target would exceed its member cap.
#[doc(hidden)]
pub async fn move_board_member_limit_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 90).await?;
    let source = make_board(&store, "move-limit-source", 91).await?;
    let target = make_board(&store, "move-limit-target", 92).await?;
    let owner = context_as(store.as_ref(), "move-limit-owner", 93).await?;
    let item = make_item(&store, source.board.id, None, "member cap rollback", 94)
        .await?
        .item;
    store
        .set_owner(
            &admin,
            item.id,
            SetOwner {
                owner: Some(actor_id(&owner)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;

    for index in 0..999 {
        let member = context_as(
            store.as_ref(),
            &format!("move-limit-member-{index}"),
            100 + index,
        )
        .await?;
        store.join_board(&member, target.board.id).await?;
    }
    assert!(matches!(
        store.join_board(&owner, target.board.id).await,
        Err(StoreError::Invalid(reason)) if reason == "at most 1000 members per board"
    ));
    let head = store.head().await?;
    assert!(matches!(
        move_task(
            store.as_ref(),
            &admin,
            item.id,
            target.board.id,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await,
        Err(StoreError::Invalid(reason)) if reason == "at most 1000 members per board"
    ));
    assert_eq!(store.head().await?, head);
    let unchanged = store.get_item(item.id).await?.value.card;
    assert_eq!(unchanged.board_id, source.board.id);
    assert_eq!(
        unchanged.owner.as_ref().map(|agent| agent.id),
        Some(actor_id(&owner)?)
    );
    Ok(())
}

/// Refreshes duplicate cards on every board when their canonical moves.
#[doc(hidden)]
pub async fn move_board_duplicate_cards_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let source = make_board(&store, "move-duplicate-source", 2).await?;
    let target = make_board(&store, "move-duplicate-target", 3).await?;
    let canonical = make_item(&store, source.board.id, None, "canonical", 4)
        .await?
        .item;
    let source_duplicate = make_item(&store, source.board.id, None, "source duplicate", 5)
        .await?
        .item;
    let target_duplicate = make_item(&store, target.board.id, None, "target duplicate", 6)
        .await?
        .item;

    for duplicate in [source_duplicate.id, target_duplicate.id] {
        store
            .mark_duplicate(
                &actor,
                duplicate,
                canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await?;
    }

    let moved = move_task(
        store.as_ref(),
        &actor,
        canonical.id,
        target.board.id,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    let (reopened, kept) = (source_duplicate.id, target_duplicate.id);
    for duplicate in [source_duplicate, target_duplicate] {
        let current = store.get_item(duplicate.id).await?.value.card;
        let duplicate_of = current
            .duplicate_of
            .ok_or_else(|| StoreError::Internal("duplicate card omitted its canonical".into()))?;
        assert_eq!(duplicate_of.id, canonical.id);
        assert_eq!(duplicate_of.board_id, target.board.id);
        assert_eq!(duplicate_of.number, moved.value.item.number);
        assert!(moved.events.iter().any(|event| {
            event.item == Some(duplicate.id)
                && event.board == Some(duplicate.board_id)
                && matches!(
                    &event.body,
                    EventBody::ItemUpdated { item, fields, .. }
                        if item.id == duplicate.id
                            && item.duplicate_of == Some(duplicate_of)
                            && fields.iter().any(|field| field == "duplicate_of")
                )
        }));
    }
    // A duplicate that leaves the done category on another board loses its
    // relation; the canonical and both move events record the removal.
    let status = |board: BoardId, category: StatusCategory| {
        let store = Arc::clone(&store);
        async move {
            let all = store.list_statuses(board, ItemKind::Task).await?.value;
            all.into_iter()
                .find(|s| s.category == category && s.role.is_none())
                .map(|s| s.id)
                .ok_or_else(|| StoreError::Internal("status fixture missing".into()))
        }
    };
    let done = status(source.board.id, StatusCategory::Done).await?;
    let to = board_core::input::MoveTo {
        status: done,
        position: Position::Bottom,
    };
    store
        .move_item(&actor, reopened, to, None, Precondition::default())
        .await?;
    let open = StatusRef::Id(status(target.board.id, StatusCategory::Backlog).await?);
    let unlinked = move_task(
        store.as_ref(),
        &actor,
        reopened,
        target.board.id,
        Some(open),
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(unlinked.value.item.duplicate_of, None);
    let removed = |changes: &[ItemChange]| {
        changes.iter().any(|c| matches!(c, ItemChange::Relations { removed, .. } if removed.iter().any(|r| r.item.id == canonical.id)))
    };
    let moves = unlinked.events.iter().filter(
        |e| matches!(&e.body, EventBody::ItemBoardChanged { changes, .. } if removed(changes)),
    );
    assert_eq!(moves.count(), 2);
    assert!(unlinked.events.iter().any(|e| matches!(&e.body, EventBody::RelationsChanged { item_id, reason: board_core::RelationChangeReason::Reopened, .. } if *item_id == canonical.id)));
    let duplicates = store
        .get_item(canonical.id)
        .await?
        .value
        .relations
        .duplicates;
    assert_eq!(duplicates.iter().map(|d| d.id).collect::<Vec<_>>(), [kept]);
    // Task with Duplicate-role status but no duplicate_of maps to Done
    // via normal category matching after the canonical is deleted.
    let no_canon = make_item(&store, source.board.id, None, "orphan", 7)
        .await?
        .item;
    let no_canon_explicit = make_item(&store, source.board.id, None, "orphan-explicit", 8)
        .await?
        .item;
    let phantom = make_item(&store, source.board.id, None, "phantom", 9)
        .await?
        .item;
    for dup in [no_canon.id, no_canon_explicit.id] {
        store
            .mark_duplicate(
                &actor,
                dup,
                phantom.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await?;
    }
    match store
        .delete_item(&actor, phantom.id, false, false, Precondition::default())
        .await
    {
        Ok(_) => {}
        Err(StoreError::Unsupported(_)) => return Ok(()),
        Err(e) => return Err(e),
    }
    assert_orphaned_duplicate_move_contract(
        store.as_ref(),
        &actor,
        target.board.id,
        no_canon.id,
        no_canon_explicit.id,
    )
    .await
}

/// Shared behavioral assertions for orphaned Duplicate-role moves (no
/// canonical target): default move maps to ordinary Done and explicit
/// non-Duplicate status is allowed.
#[doc(hidden)]
pub async fn assert_orphaned_duplicate_move_contract(
    store: &dyn Store,
    actor: &WriteCtx,
    target: BoardId,
    orphan_default: ItemId,
    orphan_explicit: ItemId,
) -> CaseResult {
    for tid in [orphan_default, orphan_explicit] {
        assert!(store.get_item(tid).await?.value.card.duplicate_of.is_none());
    }
    let moved_no_canon = move_task(
        store,
        actor,
        orphan_default,
        target,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    let statuses = store.list_statuses(target, ItemKind::Task).await?.value;
    let moved_status = statuses
        .iter()
        .find(|s| s.id == moved_no_canon.value.item.status_id)
        .ok_or_else(|| StoreError::Internal("moved status not found".into()))?;
    assert_eq!(moved_status.category, StatusCategory::Done);
    assert!(moved_status.role.is_none());
    let backlog = statuses
        .iter()
        .find(|s| s.category == StatusCategory::Backlog && s.role.is_none())
        .ok_or_else(|| StoreError::Internal("backlog status not found".into()))?
        .id;
    let moved_explicit = move_task(
        store,
        actor,
        orphan_explicit,
        target,
        Some(StatusRef::Id(backlog)),
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?;
    assert_eq!(moved_explicit.value.item.status_id, backlog);
    Ok(())
}

/// Fixture IDs for the shared wait-context attachment move assertions.
#[doc(hidden)]
#[derive(Debug)]
pub struct WaitContextMoveFixture {
    pub waiter: AgentId,
    pub source: BoardId,
    pub target: BoardId,
    pub task_own: ItemId,
    pub task_cleared: ItemId,
    pub sibling_attachment: AttachmentId,
    pub own_attachment: AttachmentId,
}

fn wait_with_context(waiter: AgentId, attachment: AttachmentId) -> CaseResult<SetWaiting> {
    Ok(SetWaiting {
        agent: waiter,
        question: WaitingQuestion::parse("confirm")?,
        questions: Some(vec![WaitQuestion {
            id: "q1".into(),
            header: "confirm".into(),
            question: "confirm the attachment context".into(),
            options: vec![],
            multi_select: false,
            recommended: None,
            context: Some(attachment.to_string()),
        }]),
    })
}

/// Shared refusal assertions: relates `task_own` and `task_cleared`, sets
/// a sibling-attachment active wait on `task_own`, verifies the move fails
/// with `WaitContextOtherItem`, and asserts version, board, waits,
/// relations, and event head stay unchanged.
#[doc(hidden)]
pub async fn assert_wait_context_sibling_refusal(
    store: &dyn Store,
    actor: &WriteCtx,
    f: &WaitContextMoveFixture,
) -> CaseResult {
    store
        .relate_items(actor, f.task_own, f.task_cleared)
        .await?;
    store
        .set_waiting(
            actor,
            f.task_own,
            wait_with_context(f.waiter, f.sibling_attachment)?,
            Precondition::default(),
        )
        .await?;
    let before = store.get_item(f.task_own).await?.value;
    let head_before = store.head().await?;
    let res = move_task(
        store,
        actor,
        f.task_own,
        f.target,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await;
    assert!(
        matches!(
            &res,
            Err(StoreError::Conflict(ConflictReason::WaitContextOtherItem))
        ),
        "expected WaitContextOtherItem, got: {res:?}"
    );
    let after = store.get_item(f.task_own).await?.value;
    assert_eq!(after.card.version, before.card.version);
    assert_eq!(after.card.board_id, f.source);
    assert_eq!(after.active_waits, before.active_waits);
    assert_eq!(after.relations, before.relations);
    assert_eq!(store.head().await?, head_before);
    Ok(())
}

/// Shared positive assertions: (i) an active wait naming the item's own
/// attachment moves cleanly; (ii) independently clearing a sibling-context
/// wait (leaving no active wait) lets the item move cleanly.
#[doc(hidden)]
pub async fn assert_wait_context_attachment_positives(
    store: &dyn Store,
    actor: &WriteCtx,
    f: &WaitContextMoveFixture,
) -> CaseResult {
    // Positive (i): own-attachment context moves cleanly with active wait.
    store
        .set_waiting(
            actor,
            f.task_own,
            wait_with_context(f.waiter, f.own_attachment)?,
            Precondition::default(),
        )
        .await?;
    let moved_own = move_task(
        store,
        actor,
        f.task_own,
        f.target,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?
    .value
    .item;
    assert_eq!(moved_own.board_id, f.target);
    assert_eq!(
        store.get_item(f.task_own).await?.value.active_waits.len(),
        1
    );

    // Positive (ii): clearing the sibling-context wait (no active wait)
    // independently allows the move.
    store
        .set_waiting(
            actor,
            f.task_cleared,
            wait_with_context(f.waiter, f.sibling_attachment)?,
            Precondition::default(),
        )
        .await?;
    store
        .clear_waiting(actor, f.task_cleared, None, Precondition::default())
        .await?;
    let moved_cleared = move_task(
        store,
        actor,
        f.task_cleared,
        f.target,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    )
    .await?
    .value
    .item;
    assert_eq!(moved_cleared.board_id, f.target);
    assert_eq!(
        store.get_item(f.task_cleared).await?.value.active_waits,
        Vec::new()
    );
    Ok(())
}

/// A move is blocked when an active wait names a sibling attachment.
#[doc(hidden)]
pub async fn move_board_wait_context_attachment_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let other = context_as(store.as_ref(), "wait-target", 2).await?;
    let source = make_board(&store, "move-wait-att-src", 3).await?;
    let target = make_board(&store, "move-wait-att-tgt", 4).await?;

    let task = make_item(&store, source.board.id, None, "mover", 5)
        .await?
        .item;
    let sibling = make_item(&store, source.board.id, None, "sibling", 6)
        .await?
        .item;
    let task2 = make_item(&store, source.board.id, None, "mover2", 7)
        .await?
        .item;

    let sib_att = store
        .add_attachment(&actor, attachment_input(sibling.id, "sibling", 32)?)
        .await?
        .value;
    let own_att = store
        .add_attachment(&actor, attachment_input(task.id, "own", 16)?)
        .await?
        .value;

    let f = WaitContextMoveFixture {
        waiter: actor_id(&other)?,
        source: source.board.id,
        target: target.board.id,
        task_own: task.id,
        task_cleared: task2.id,
        sibling_attachment: sib_att.id,
        own_attachment: own_att.id,
    };

    let sib_atts_before = store
        .list_attachments(sibling.id, None, PageRequest::first())
        .await?
        .items;
    let own_atts_before = store
        .list_attachments(task.id, None, PageRequest::first())
        .await?
        .items;
    assert_wait_context_sibling_refusal(store.as_ref(), &actor, &f).await?;
    assert_eq!(
        store
            .list_attachments(sibling.id, None, PageRequest::first())
            .await?
            .items,
        sib_atts_before
    );
    assert_eq!(
        store
            .list_attachments(task.id, None, PageRequest::first())
            .await?
            .items,
        own_atts_before
    );
    assert_wait_context_attachment_positives(store.as_ref(), &actor, &f).await?;
    assert_eq!(
        store.get_attachment(own_att.id).await?.value.board_id,
        target.board.id
    );
    assert_eq!(
        store.get_attachment(sib_att.id).await?.value.board_id,
        source.board.id
    );
    Ok(())
}

async fn bounded<T>(future: impl Future<Output = CaseResult<T>>) -> CaseResult<T> {
    tokio::time::timeout(std::time::Duration::from_secs(12), future)
        .await
        .map_err(|_| StoreError::Internal("a store call took over 12 s".into()))?
}

/// A hosted move by a mover who does not administer the target board is
/// refused and leaves the event head as it was. Otherwise the move enrolls
/// the people of the item on the target board.
#[doc(hidden)]
pub async fn move_board_hosted_enrollment_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    use board_core::{AgentLookup, BoardRef, BoardRole};

    // Each row: hosted store, mover administers the target, move accepted.
    for (row, (hosted, target_admin, accepted)) in [
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        store.set_admin_grants_only(false);
        let name = |part: &str| format!("move-enroll-{row}-{part}");
        let admin = context_as(store.as_ref(), &name("admin"), 200).await?;
        let mover = context_as(store.as_ref(), &name("mover"), 201).await?;
        let subscriber = context_as(store.as_ref(), &name("subscriber"), 202).await?;
        let (mover_id, subscriber_id) = (actor_id(&mover)?, actor_id(&subscriber)?);
        let mut boards = Vec::new();
        for part in ["source", "target"] {
            let input = board_input(&name(part), None)?;
            boards.push(
                bounded(store.create_board(&admin, input))
                    .await?
                    .value
                    .board
                    .id,
            );
        }
        let (source, target) = (boards[0], boards[1]);
        let target_role = target_admin.then_some(BoardRole::Admin);
        for (board, role) in [(source, None), (target, target_role)] {
            let member = AgentLookup::Id(mover_id);
            bounded(store.add_member(&admin, board, member, role)).await?;
        }
        let mut input = item_input(
            source,
            None,
            "people follow the move",
            Position::default(),
            None,
            None,
        )?;
        input.subscribers = vec![subscriber_id];
        let item = bounded(store.create_item(&mover, input, None))
            .await?
            .value
            .item
            .id;

        let head = bounded(store.head()).await?;
        store.set_admin_grants_only(hosted);
        let target_ref = Target::Move(ItemRef::Id(item), BoardRef::Id(target));
        let moved = run(
            mover_id,
            "move_item_board",
            target_ref,
            bounded(move_task(
                store.as_ref(),
                &mover,
                item,
                target,
                None,
                None,
                Precondition::default(),
                u64::MAX,
            )),
        )
        .await;
        store.set_admin_grants_only(false);
        let members = bounded(store.list_members(target, PageRequest::first())).await?;
        let held = members
            .items
            .iter()
            .any(|member| member.agent.id == subscriber_id);
        if !accepted {
            assert!(
                matches!(
                    moved,
                    Err(StoreError::Forbidden(crate::ForbiddenReason::AdminRequired { board }))
                        if board == target
                ),
                "row {row}: refused"
            );
            assert_eq!(bounded(store.head()).await?, head, "row {row}: head");
            assert!(!held, "row {row}: subscriber membership");
            continue;
        }
        let moved = moved?;
        assert_eq!(moved.value.item.board_id, target, "row {row}");
        let joined: Vec<_> = moved.value.joined.iter().map(|agent| agent.id).collect();
        assert_eq!(joined, [subscriber_id], "row {row}: joined");
        assert!(held, "row {row}: subscriber membership");
    }
    Ok(())
}
