use super::{
    CaseResult, board_input, context, context_as, item_input, make_board, make_item, task_id,
};
use crate::{BoardWithStatuses, InboxFilter, Store, StoreError, WriteCtx};
use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, ActorRef, AgentLookup, ConflictReason, EventBody,
    Fingerprint, ItemCard, ItemChange, ItemKey, ItemKind, ItemRef, MarkDuplicate, PageRequest,
    StatusCategory, StatusRef, TaskId, Timestamp, Topic,
    input::{
        ClaimItem, ClaimNext, ItemPatch, ItemQuery, MoveTo, Position, Precondition, ReleaseItem,
    },
};
use std::sync::Arc;

pub async fn dependencies_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "dependency-contract", 1).await?;
    let other_board = make_board(&store, "dependency-other-board", 1).await?;

    let blocker = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "first blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let unrelated = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "unrelated",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut dependent_input = item_input(
        board.board.id,
        None,
        "dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input.dependencies.push(task_id(blocker.id)?);
    let dependent = store
        .create_item(&ctx, dependent_input, None)
        .await?
        .value
        .item;
    assert_eq!(dependent.open_deps, Some(1));

    assert_eq!(dependent.dep_count, Some(1));
    let details = store.get_item(dependent.id).await?.value;
    assert_eq!(details.dependencies.len(), 1);
    assert_eq!(details.dependencies[0].id, task_id(blocker.id)?);
    assert_eq!(details.dependencies[0].number, blocker.number);
    assert_eq!(details.dependencies[0].title.as_str(), "first blocker");
    assert!(!details.dependencies[0].done);

    let no_op = store
        .update_item(
            &ctx,
            dependent.id,
            ItemPatch {
                add_dependencies: vec![task_id(blocker.id)?],
                remove_dependencies: vec![task_id(unrelated.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(no_op.events.len(), 0);
    assert_eq!(no_op.value.item.version, dependent.version);

    let second = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "second blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let added = store
        .update_item(
            &ctx,
            dependent.id,
            ItemPatch {
                add_dependencies: vec![task_id(second.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(added.value.item.open_deps, Some(2));
    assert_eq!(added.value.item.dep_count, Some(2));
    assert!(added.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == dependent.id
                && fields.contains(&"dependencies".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.len() == 1
                            && added[0].id == second.id
                            && removed.is_empty()))
    )));

    let removed = store
        .update_item(
            &ctx,
            dependent.id,
            ItemPatch {
                remove_dependencies: vec![task_id(blocker.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(removed.value.item.open_deps, Some(1));
    assert_eq!(removed.value.item.dep_count, Some(1));
    assert!(removed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, changes: Some(changes), .. }
            if item.id == dependent.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].id == blocker.id
                            && removed[0].number == blocker.number
                            && removed[0].title.as_str() == "first blocker"))
    )));
    let detail = store.get_item(dependent.id).await?.value;
    assert_eq!(detail.dependencies.len(), 1);
    assert_eq!(detail.dependencies[0].id, task_id(second.id)?);

    let history = store
        .item_history(dependent.id, PageRequest::first())
        .await?
        .items;
    assert!(history.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::Dependencies { added, removed }
                    if added.first().is_some_and(|snapshot| snapshot.id == second.id)
                        && removed.is_empty()))
    )));
    assert!(history.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::Dependencies { added, removed }
                    if added.is_empty()
                        && removed.first().is_some_and(|snapshot| snapshot.id == blocker.id)))
    )));
    let dependency_activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(dependent.id),
                kinds: vec![ActivityKind::Deps],
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert!(dependency_activity.items.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCreated { item, changes: Some(changes), .. }
            if item.id == dependent.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, .. }
                        if added.first().is_some_and(|snapshot| snapshot.id == blocker.id)))
    )));

    let cycle_a = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "cycle A",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let cycle_b = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "cycle B",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    store
        .update_item(
            &ctx,
            cycle_a.id,
            ItemPatch {
                add_dependencies: vec![task_id(cycle_b.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .update_item(
                &ctx,
                cycle_b.id,
                ItemPatch {
                    add_dependencies: vec![task_id(cycle_a.id)?],
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::DependencyCycle { dependency }))
            if dependency == task_id(cycle_a.id)?
    ));
    assert!(matches!(
        store
            .update_item(
                &ctx,
                cycle_b.id,
                ItemPatch {
                    add_dependencies: vec![task_id(cycle_b.id)?],
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::DependencyCycle { dependency }))
            if dependency == task_id(cycle_b.id)?
    ));

    let foreign = store
        .create_item(
            &ctx,
            item_input(
                other_board.board.id,
                None,
                "foreign blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut cross_board = item_input(
        board.board.id,
        None,
        "cross-board",
        Position::Bottom,
        None,
        None,
    )?;
    cross_board.dependencies.push(task_id(foreign.id)?);
    let cross_board = store.create_item(&ctx, cross_board, None).await?.value.item;
    let cross_detail = store.get_item(cross_board.id).await?.value;
    assert_eq!(cross_detail.dependencies.len(), 1);
    assert_eq!(cross_detail.dependencies[0].id, task_id(foreign.id)?);
    assert_eq!(
        cross_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| board.slug.as_str()),
        Some("dependency-other-board")
    );
    let foreign_detail = store.get_item(foreign.id).await?.value;
    assert_eq!(foreign_detail.dependents.len(), 1);
    assert_eq!(foreign_detail.dependents[0].id, task_id(cross_board.id)?);
    assert_eq!(
        foreign_detail.dependents[0]
            .board
            .as_ref()
            .map(|board| board.slug.as_str()),
        Some("dependency-contract")
    );

    let mut project = item_input(
        board.board.id,
        None,
        "project dependency",
        Position::Bottom,
        None,
        None,
    )?;
    project.kind = ItemKind::Project;
    project.dependencies.push(task_id(blocker.id)?);
    assert!(matches!(
        store.create_item(&ctx, project, None).await,
        Err(StoreError::Invalid(_))
    ));

    let mut too_many = item_input(
        board.board.id,
        None,
        "too many dependencies",
        Position::Bottom,
        None,
        None,
    )?;
    too_many.dependencies = (0..65).map(|_| TaskId::new()).collect();
    assert!(matches!(
        store.create_item(&ctx, too_many, None).await,
        Err(StoreError::Invalid(_))
    ));

    let mut exact_limit = item_input(
        board.board.id,
        None,
        "64 dependencies",
        Position::Bottom,
        None,
        None,
    )?;
    for index in 0..64 {
        let dependency = store
            .create_item(
                &ctx,
                item_input(
                    board.board.id,
                    None,
                    &format!("limit dependency {index}"),
                    Position::Bottom,
                    None,
                    None,
                )?,
                None,
            )
            .await?
            .value
            .item;
        exact_limit.dependencies.push(task_id(dependency.id)?);
    }
    let exact_limit = store.create_item(&ctx, exact_limit, None).await?.value.item;
    assert_eq!(exact_limit.dep_count, Some(64));
    let sixty_fifth = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                None,
                "65th dependency",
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
            .update_item(
                &ctx,
                exact_limit.id,
                ItemPatch {
                    add_dependencies: vec![task_id(sixty_fifth.id)?],
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .update_item(
                &ctx,
                exact_limit.id,
                ItemPatch {
                    add_dependencies: (0..65).map(|_| TaskId::new()).collect(),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));

    let mut keyed_input = item_input(
        board.board.id,
        None,
        "keyed dependency",
        Position::Bottom,
        None,
        None,
    )?;
    keyed_input.key = Some(ItemKey::parse("dependency-replay")?);
    keyed_input.dependencies.push(task_id(blocker.id)?);
    let keyed = store
        .create_item(
            &ctx,
            keyed_input.clone(),
            Some(Fingerprint::from_bytes([71; 32])),
        )
        .await?;
    let original_history = store
        .item_history(keyed.value.item.id, PageRequest::first())
        .await?;
    let replay = store
        .create_item(&ctx, keyed_input, Some(Fingerprint::from_bytes([71; 32])))
        .await?;
    assert!(replay.replayed);
    assert!(!replay.value.created);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(
        store
            .item_history(keyed.value.item.id, PageRequest::first())
            .await?,
        original_history
    );
    Ok(())
}

/// Cross-board dependency edges, their events and reads, and the hosted
/// recounts of cross-board moves: the part of the cross-board contract that
/// needs no item or board delete and no inbox.
#[doc(hidden)]
pub async fn cross_board_dependency_recount_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(cross_board_recounts(store)).await.map(drop)
}

/// The recount part of the cross-board contract, with the context, boards
/// and tasks that the rest of it uses.
async fn cross_board_recounts(
    store: Arc<dyn Store>,
) -> CaseResult<(
    WriteCtx,
    BoardWithStatuses,
    BoardWithStatuses,
    ItemCard,
    ItemCard,
)> {
    let ctx = context(store.as_ref(), 1).await?;
    let at = |now| WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    };
    let blocker_board = make_board(&store, "cross-deps-blocker", 1).await?;
    let dependent_board = make_board(&store, "cross-deps-dependent", 1).await?;
    let blocker = make_item(
        &store,
        blocker_board.board.id,
        Some(blocker_board.task_statuses[0].id),
        "cross-board blocker",
        1,
    )
    .await?
    .item;
    let mut dependent_input = item_input(
        dependent_board.board.id,
        Some(dependent_board.task_statuses[0].id),
        "cross-board dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input.dependencies.push(task_id(blocker.id)?);
    let created = store.create_item(&ctx, dependent_input, None).await?;
    let dependent = created.value.item;
    assert!(created.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCreated { item, changes: Some(changes), .. }
            if item.id == dependent.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.len() == 1
                            && added[0].id == blocker.id
                            && added[0].board.as_ref().is_some_and(|board|
                                board.id == blocker_board.board.id
                                    && board.slug.as_str() == "cross-deps-blocker")
                            && removed.is_empty()))
    )));
    assert!(created.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == blocker.id
                && item.version == blocker.version + 1
                && event.board == Some(blocker_board.board.id)
                && fields == &["dependents"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, removed }
                        if added.len() == 1
                            && added[0].id == dependent.id
                            && added[0].board.as_ref().is_some_and(|board|
                                board.id == dependent_board.board.id
                                    && board.slug.as_str() == "cross-deps-dependent")
                            && removed.is_empty()))
    )));
    assert_eq!(dependent.open_deps, Some(1));
    let dependent_detail = store.get_item(dependent.id).await?.value;
    assert_eq!(dependent_detail.dependencies.len(), 1);
    assert_eq!(
        dependent_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| (board.slug.as_str(), board.name.as_deref())),
        Some((
            "cross-deps-blocker",
            Some(blocker_board.board.name.as_str())
        ))
    );
    let blocker_detail = store.get_item(blocker.id).await?.value;
    assert_eq!(blocker_detail.dependents.len(), 1);
    assert_eq!(
        blocker_detail.dependents[0]
            .board
            .as_ref()
            .map(|board| (board.slug.as_str(), board.name.as_deref())),
        Some((
            "cross-deps-dependent",
            Some(dependent_board.board.name.as_str())
        ))
    );
    let dependent_activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(blocker.id),
                kinds: vec![ActivityKind::Deps],
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert!(dependent_activity.items.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, changes: Some(changes), .. }
            if item.id == blocker.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, .. }
                        if added.iter().any(|snapshot| snapshot.id == dependent.id)))
    )));

    let removed = store
        .update_item(
            &at(2),
            dependent.id,
            ItemPatch {
                remove_dependencies: vec![task_id(blocker.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(removed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, changes: Some(changes), .. }
            if item.id == dependent.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].board.as_ref().is_some_and(|board|
                                board.slug.as_str() == "cross-deps-blocker")))
    )));
    assert!(removed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == blocker.id
                && item.version == blocker_detail.card.version + 1
                && fields == &["dependents"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].id == dependent.id
                            && removed[0].board.as_ref().is_some_and(|board|
                                board.slug.as_str() == "cross-deps-dependent")))
    )));
    assert_eq!(store.get_item(blocker.id).await?.value.dependents.len(), 0);

    let added = store
        .update_item(
            &at(3),
            dependent.id,
            ItemPatch {
                add_dependencies: vec![task_id(blocker.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(added.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == blocker.id
                && fields == &["dependents"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, removed }
                        if added.iter().any(|snapshot| snapshot.id == dependent.id)
                            && removed.is_empty()))
    )));
    let destination = make_board(&store, "cross-deps-recount-destination", 3).await?;
    let canonical = make_item(&store, destination.board.id, None, "Canonical task", 3)
        .await?
        .item;
    let before = store.get_item(dependent.id).await?.value.card.version;
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..at(4)
    };
    // A second dependent, on the blocker's board, created later than the
    // first: its board id sorts before the first one's board.
    let mut second_input = item_input(
        blocker_board.board.id,
        None,
        "second dependent",
        Position::Bottom,
        None,
        None,
    )?;
    second_input.dependencies.push(task_id(blocker.id)?);
    let second = store
        .create_item(&at(4), second_input, None)
        .await?
        .value
        .item;
    store.set_admin_grants_only(true);
    // A hosted cross-board move that changes the blocker's open state
    // announces one count-only recount on the dependent's board, for a
    // reader of the dependent's board and both boards of the move; a reader
    // of fewer of them receives none. A move that keeps the open state
    // announces none. The recounts come in the order of the dependents' ids.
    let (home, away, own) = (
        blocker_board.board.id,
        destination.board.id,
        dependent_board.board.id,
    );
    for (to, board, column, flips) in [
        (away, &destination, 5, true),
        (home, &blocker_board, 0, true),
        (away, &destination, 0, false),
        (home, &blocker_board, 0, false),
    ] {
        let status = Some(board_core::StatusRef::Id(board.task_statuses[column].id));
        let pre = Precondition::default();
        let moved = store
            .move_item_board(&admin, blocker.id, to, status, None, None, pre, u64::MAX)
            .await?;
        let recounts: Vec<_> = moved
            .events
            .iter()
            .filter(|event| event.body.is_dependency_recount())
            .collect();
        let order: Vec<_> = recounts.iter().map(|event| event.item).collect();
        assert_eq!(
            order,
            if flips {
                vec![Some(dependent.id), Some(second.id)]
            } else {
                Vec::new()
            }
        );
        let reads = |held: &[board_core::BoardId]| {
            let shown =
                |e: &&&Arc<board_core::Event>| e.board_scope().iter().all(|b| held.contains(b));
            recounts.iter().filter(shown).count()
        };
        let seen = [
            reads(&[own, home, away]),
            reads(&[own, home]),
            reads(&[own, away]),
            reads(&[own]),
        ];
        assert_eq!(seen, if flips { [2, 0, 0, 0] } else { [0; 4] });
        assert_eq!(recounts.len(), 2 * usize::from(flips));
        assert_eq!(
            store.get_item(dependent.id).await?.value.card.version,
            before
        );
    }
    let author = at(4);
    let author = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: author
                .actor
                .as_agent()
                .ok_or(StoreError::Unauthorized)?
                .clone(),
        },
        ..author
    };
    let marked = store
        .mark_duplicate(
            &author,
            blocker.id,
            canonical.id,
            board_core::input::MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let reopened = store
        .move_item(
            &author,
            blocker.id,
            MoveTo {
                status: blocker_board.task_statuses[0].id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    // A duplicate mark and its reopen name the canonical's board too.
    let mut scope = vec![home, dependent_board.board.id, away];
    scope.sort_unstable();
    for events in [marked.events, reopened.events] {
        let recount = events
            .iter()
            .find(|event| event.item == Some(dependent.id) && event.body.is_dependency_recount())
            .ok_or_else(|| StoreError::Internal("missing duplicate recount".into()))?;
        assert_eq!(recount.board_scope(), scope);
    }
    store.set_admin_grants_only(false);
    let unlink = ItemPatch {
        remove_dependencies: vec![task_id(blocker.id)?],
        ..ItemPatch::default()
    };
    store
        .update_item(&at(4), second.id, unlink, Precondition::default())
        .await?;

    let done_status = blocker_board.task_statuses[5].id;
    store
        .move_item(
            &at(4),
            blocker.id,
            MoveTo {
                status: done_status,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );

    store
        .move_item(
            &at(5),
            blocker.id,
            MoveTo {
                status: blocker_board.task_statuses[0].id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );

    let staging = store
        .create_status(
            &at(6),
            blocker_board.board.id,
            ItemKind::Task,
            board_core::NewStatus {
                name: board_core::StatusName::parse("Cross-board staging")?,
                category: StatusCategory::Active,
                color: None,
            },
            None,
        )
        .await?
        .value;
    store
        .move_item(
            &at(6),
            blocker.id,
            MoveTo {
                status: staging.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    store
        .update_status(
            &at(7),
            staging.id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Done),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );
    store
        .update_status(
            &at(8),
            staging.id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Active),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );
    store
        .delete_status(&at(9), staging.id, Some(done_status))
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );
    Ok((ctx, blocker_board, dependent_board, blocker, dependent))
}

pub async fn cross_board_dependency_contract(store: Arc<dyn Store>) -> CaseResult {
    let (ctx, blocker_board, dependent_board, blocker, dependent) =
        Box::pin(cross_board_recounts(Arc::clone(&store))).await?;
    let at = |now| WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    };
    let dependent_delete = store
        .delete_item(&at(10), dependent.id, false, false, Precondition::default())
        .await?;
    assert!(dependent_delete.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == blocker.id
                && fields == &["dependents"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, removed }
                        if added.is_empty()
                            && removed.iter().any(|snapshot| snapshot.id == dependent.id)))
    )));

    let cycle_left = make_item(
        &store,
        blocker_board.board.id,
        None,
        "cross-board cycle left",
        10,
    )
    .await?
    .item;
    let cycle_right = make_item(
        &store,
        dependent_board.board.id,
        None,
        "cross-board cycle right",
        10,
    )
    .await?
    .item;
    store
        .update_item(
            &at(10),
            cycle_left.id,
            ItemPatch {
                add_dependencies: vec![task_id(cycle_right.id)?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .update_item(
                &at(11),
                cycle_right.id,
                ItemPatch {
                    add_dependencies: vec![task_id(cycle_left.id)?],
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::DependencyCycle { .. }))
    ));

    let deleted_dependency = make_item(
        &store,
        blocker_board.board.id,
        None,
        "dependency deleted across boards",
        12,
    )
    .await?
    .item;
    let mut deleted_dependency_user = item_input(
        dependent_board.board.id,
        None,
        "dependent of deleted cross-board task",
        Position::Bottom,
        None,
        None,
    )?;
    deleted_dependency_user
        .dependencies
        .push(task_id(deleted_dependency.id)?);
    let deleted_dependency_user = store
        .create_item(&at(12), deleted_dependency_user, None)
        .await?
        .value
        .item;
    let deleted = store
        .delete_item(
            &at(13),
            deleted_dependency.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert!(deleted.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == deleted_dependency_user.id
                && fields.contains(&"dependencies".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].board.as_ref().is_some_and(|board|
                                board.slug.as_str() == "cross-deps-blocker")))
    )));
    assert_eq!(
        store
            .get_item(deleted_dependency_user.id)
            .await?
            .value
            .dependencies
            .len(),
        0
    );

    let doomed_board = make_board(&store, "cross-deps-doomed", 14).await?;
    let outside_board = make_board(&store, "cross-deps-outside", 14).await?;
    let owner = context_as(store.as_ref(), "cross-deps-owner", 14).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    store.join_board(&owner, outside_board.board.id).await?;
    let outside_blocker = make_item(
        &store,
        outside_board.board.id,
        None,
        "outside blocker survives board delete",
        14,
    )
    .await?
    .item;
    let doomed_blocker = make_item(&store, doomed_board.board.id, None, "doomed blocker", 14)
        .await?
        .item;
    let mut outside_dependent_input = item_input(
        outside_board.board.id,
        None,
        "outside dependent",
        Position::Bottom,
        None,
        None,
    )?;
    outside_dependent_input.owner = Some(owner_id);
    outside_dependent_input
        .dependencies
        .push(task_id(doomed_blocker.id)?);
    let outside_dependent = store
        .create_item(&at(14), outside_dependent_input, None)
        .await?
        .value
        .item;
    let mut doomed_dependent_input = item_input(
        doomed_board.board.id,
        None,
        "doomed dependent",
        Position::Bottom,
        None,
        None,
    )?;
    doomed_dependent_input
        .dependencies
        .push(task_id(outside_blocker.id)?);
    let doomed_dependent = store
        .create_item(&at(14), doomed_dependent_input, None)
        .await?
        .value
        .item;
    let outside_blocker_before = store.get_item(outside_blocker.id).await?.value;
    let board_deleted = store.delete_board(&ctx, doomed_board.board.id).await?;
    assert!(board_deleted.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == outside_dependent.id
                && fields.contains(&"dependencies".to_owned())
                && fields.contains(&"open_deps".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].id == doomed_blocker.id
                            && removed[0].board.as_ref().is_some_and(|board|
                                board.slug.as_str() == "cross-deps-doomed")))
    )));
    assert!(board_deleted.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == outside_blocker.id
                && item.version == outside_blocker_before.card.version + 1
                && fields == &["dependents"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, removed }
                        if added.is_empty()
                            && removed.iter().any(|snapshot|
                                snapshot.id == doomed_dependent.id
                                    && snapshot.board.as_ref().is_some_and(|board|
                                        board.slug.as_str() == "cross-deps-doomed"))))
    )));
    assert!(board_deleted.events.iter().any(|event| {
        event.board == Some(doomed_board.board.id)
            && matches!(event.body, EventBody::BoardDeleted { .. })
    }));
    assert_eq!(
        store
            .get_item(outside_dependent.id)
            .await?
            .value
            .card
            .open_deps,
        None
    );
    assert_eq!(
        store
            .get_item(outside_blocker.id)
            .await?
            .value
            .dependents
            .len(),
        0
    );
    let cleared = store
        .list_inbox(
            owner_id,
            InboxFilter {
                topic: Some(Topic::DepsCleared),
                board: Some(outside_board.board.id),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        cleared
            .items
            .iter()
            .any(|message| message.topic == Some(Topic::DepsCleared))
    );

    let duplicate_board = make_board(&store, "cross-deps-duplicate", 15).await?;
    let canonical_board = make_board(&store, "cross-deps-canonical", 15).await?;
    let repoint_board = make_board(&store, "cross-deps-repoint-user", 15).await?;
    let duplicate = make_item(
        &store,
        duplicate_board.board.id,
        None,
        "cross-board duplicate",
        15,
    )
    .await?
    .item;
    let canonical = make_item(
        &store,
        canonical_board.board.id,
        None,
        "cross-board canonical",
        15,
    )
    .await?
    .item;
    let mut repoint_dependent_input = item_input(
        repoint_board.board.id,
        None,
        "cross-board repoint dependent",
        Position::Bottom,
        None,
        None,
    )?;
    repoint_dependent_input
        .dependencies
        .push(task_id(duplicate.id)?);
    let repoint_dependent = store
        .create_item(&at(15), repoint_dependent_input, None)
        .await?
        .value
        .item;
    let repointed = store
        .mark_duplicate(
            &at(16),
            duplicate.id,
            canonical.id,
            MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(repointed.value.repointed.len(), 1);
    let repoint_detail = store.get_item(repoint_dependent.id).await?.value;
    assert_eq!(repoint_detail.dependencies.len(), 1);
    assert_eq!(repoint_detail.dependencies[0].id, task_id(canonical.id)?);
    assert_eq!(
        repoint_detail.dependencies[0]
            .board
            .as_ref()
            .map(|board| board.slug.as_str()),
        Some("cross-deps-canonical")
    );
    assert_eq!(
        store.get_item(duplicate.id).await?.value.dependents.len(),
        0
    );
    let canonical_detail = store.get_item(canonical.id).await?.value;
    assert_eq!(canonical_detail.dependents.len(), 1);
    assert_eq!(
        canonical_detail.dependents[0].id,
        task_id(repoint_dependent.id)?
    );
    assert_eq!(
        canonical_detail.dependents[0]
            .board
            .as_ref()
            .map(|board| board.slug.as_str()),
        Some("cross-deps-repoint-user")
    );
    assert!(repointed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, changes: Some(changes), .. }
            if item.id == canonical.id
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependents { added, .. }
                        if added.iter().any(|snapshot| snapshot.id == repoint_dependent.id)))
    )));

    let cap_board = make_board(&store, "cross-deps-cap", 17).await?;
    let cap_target = make_board(&store, "cross-deps-cap-users", 17).await?;
    let cap_dependency = make_item(&store, cap_board.board.id, None, "maximum dependents", 17)
        .await?
        .item;
    for number in 0..board_core::limits::MAX_DEPENDENTS {
        let mut input = item_input(
            cap_target.board.id,
            None,
            &format!("dependent {number}"),
            Position::Bottom,
            None,
            None,
        )?;
        input.dependencies.push(task_id(cap_dependency.id)?);
        store.create_item(&at(18), input, None).await?;
    }
    let cap_detail = store.get_item(cap_dependency.id).await?.value;
    assert_eq!(
        cap_detail.dependents.len(),
        board_core::limits::MAX_DEPENDENTS
    );
    assert!(
        cap_detail
            .dependents
            .windows(2)
            .all(|pair| pair[0].number < pair[1].number)
    );
    let mut overflow = item_input(
        cap_target.board.id,
        None,
        "one too many dependents",
        Position::Bottom,
        None,
        None,
    )?;
    overflow.dependencies.push(task_id(cap_dependency.id)?);
    assert!(matches!(
        store.create_item(&at(19), overflow, None).await,
        Err(StoreError::Invalid(message)) if message.contains("already blocks 256 tasks")
    ));

    Ok(())
}

pub async fn dependency_counter_maintenance_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(counter_maintenance(store, true)).await
}

/// The part of the counter contract that needs no inbox and no item delete.
#[doc(hidden)]
pub async fn dependency_counter_transitions_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(counter_maintenance(store, false)).await
}

async fn counter_maintenance(store: Arc<dyn Store>, full: bool) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let at = |now| WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    };
    let board = make_board(&store, "dependency-counters", 1).await?;
    let backlog = board.task_statuses[0].id;
    let active = board.task_statuses[2].id;
    let done = board.task_statuses[5].id;

    let transition_owner = context_as(store.as_ref(), "dependency-transition-owner", 1).await?;
    let transition_owner_id = transition_owner
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    store.join_board(&transition_owner, board.board.id).await?;
    let transition_blocker = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                Some(backlog),
                "claim-to-done blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut transition_dependent_input = item_input(
        board.board.id,
        Some(backlog),
        "claim-to-done dependent",
        Position::Bottom,
        None,
        None,
    )?;
    transition_dependent_input.owner = Some(transition_owner_id);
    transition_dependent_input
        .dependencies
        .push(task_id(transition_blocker.id)?);
    let transition_dependent = store
        .create_item(&ctx, transition_dependent_input, None)
        .await?
        .value
        .item;
    let actor_id = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let claimed_to_done = store
        .claim_item(
            &ctx,
            transition_blocker.id,
            ClaimItem {
                owner: actor_id,
                to_status: Some(done),
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(claimed_to_done.value.status_id, done);
    assert_eq!(
        store
            .get_item(transition_dependent.id)
            .await?
            .value
            .card
            .open_deps,
        Some(0)
    );
    assert!(claimed_to_done.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, .. }
            if item.id == transition_dependent.id
                && fields.contains(&"open_deps".to_owned())
    )));
    if full {
        let cleared = store
            .list_inbox(
                transition_owner_id,
                InboxFilter {
                    topic: Some(Topic::DepsCleared),
                    ..InboxFilter::default()
                },
                PageRequest::first(),
            )
            .await?;
        assert_eq!(cleared.items.len(), 1);
    }
    store
        .release_item(
            &transition_owner,
            transition_dependent.id,
            ReleaseItem {
                to_status: Some(backlog),
                message: None,
                steal: false,
            },
            Precondition::default(),
        )
        .await?;
    let claim_next = store
        .claim_next_task(
            &ctx,
            ClaimNext {
                board: board.board.id,
                owner: board_core::ClaimNextOwner::Unowned(actor_id),
                from: vec![backlog],
                to_status: Some(active),
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: false,
            },
        )
        .await?
        .value;
    assert_eq!(
        claim_next.map(|item| item.id),
        Some(transition_dependent.id)
    );

    let blocker = store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                Some(backlog),
                "counter blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut dependent_input = item_input(
        board.board.id,
        None,
        "counter dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input.dependencies.push(task_id(blocker.id)?);
    let dependent = store
        .create_item(&ctx, dependent_input, None)
        .await?
        .value
        .item;
    assert_eq!(dependent.open_deps, Some(1));

    let mut blocked_claim_input = item_input(
        board.board.id,
        None,
        "claim while blocked",
        Position::Bottom,
        None,
        None,
    )?;
    blocked_claim_input.dependencies.push(task_id(blocker.id)?);
    let blocked_claim = store
        .create_item(&ctx, blocked_claim_input, None)
        .await?
        .value
        .item;
    let claimed_while_blocked = store
        .claim_item(
            &ctx,
            blocked_claim.id,
            ClaimItem {
                owner: actor_id,
                to_status: Some(active),
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(claimed_while_blocked.value.open_deps, Some(1));

    store
        .move_item(
            &at(2),
            blocker.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );
    store
        .move_item(
            &at(3),
            blocker.id,
            MoveTo {
                status: backlog,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );

    store
        .update_status(
            &at(4),
            backlog,
            board_core::StatusPatch {
                category: Some(StatusCategory::Done),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );
    store
        .update_status(
            &at(5),
            backlog,
            board_core::StatusPatch {
                category: Some(StatusCategory::Backlog),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );

    store
        .move_item(
            &at(6),
            blocker.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );
    let worker = context_as(store.as_ref(), "dependency-worker", 7).await?;
    store.join_board(&worker, board.board.id).await?;
    let worker_id = worker.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .claim_item(
            &worker,
            blocker.id,
            ClaimItem {
                owner: worker_id,
                to_status: Some(active),
                message: None,
                steal: false,
                reopen: true,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(1)
    );
    store
        .release_item(
            &worker,
            blocker.id,
            ReleaseItem {
                to_status: Some(done),
                message: None,
                steal: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(dependent.id).await?.value.card.open_deps,
        Some(0)
    );

    let staging = store
        .create_status(
            &at(8),
            board.board.id,
            ItemKind::Task,
            board_core::StatusName::parse("Dependency staging").map(|name| {
                board_core::NewStatus {
                    name,
                    category: StatusCategory::Active,
                    color: None,
                }
            })?,
            None,
        )
        .await?
        .value;
    let delete_source = store
        .create_item(
            &at(8),
            item_input(
                board.board.id,
                Some(staging.id),
                "status deletion source",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut status_dependent_input = item_input(
        board.board.id,
        None,
        "status deletion dependent",
        Position::Bottom,
        None,
        None,
    )?;
    status_dependent_input
        .dependencies
        .push(task_id(delete_source.id)?);
    let status_dependent = store
        .create_item(&at(8), status_dependent_input, None)
        .await?
        .value
        .item;
    store.delete_status(&at(9), staging.id, Some(done)).await?;
    assert_eq!(
        store
            .get_item(status_dependent.id)
            .await?
            .value
            .card
            .open_deps,
        Some(0)
    );

    if !full {
        return Ok(());
    }
    let delete_blocker = store
        .create_item(
            &at(10),
            item_input(
                board.board.id,
                None,
                "deleted dependency",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut deletion_dependent_input = item_input(
        board.board.id,
        None,
        "dependency deletion",
        Position::Bottom,
        None,
        None,
    )?;
    deletion_dependent_input
        .dependencies
        .push(task_id(delete_blocker.id)?);
    let deletion_dependent = store
        .create_item(&at(10), deletion_dependent_input, None)
        .await?
        .value
        .item;
    let deletion = store
        .delete_item(
            &at(11),
            delete_blocker.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let deleted_dependent = store.get_item(deletion_dependent.id).await?.value;
    assert_eq!(deleted_dependent.card.open_deps, None);
    assert_eq!(deleted_dependent.card.dep_count, None);
    assert!(deletion.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
            if item.id == deletion_dependent.id
                && fields.contains(&"open_deps".to_owned())
                && fields.contains(&"dep_count".to_owned())
                && changes.iter().any(|change| matches!(change,
                    ItemChange::Dependencies { added, removed }
                        if added.is_empty()
                            && removed.len() == 1
                            && removed[0].id == delete_blocker.id
                            && removed[0].number == delete_blocker.number))
    )));

    let root = store
        .create_item(
            &at(12),
            item_input(
                board.board.id,
                None,
                "cascade root",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let child = store
        .create_item(
            &at(12),
            item_input(
                board.board.id,
                None,
                "cascade dependency",
                Position::Bottom,
                Some(task_id(root.id)?),
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut cascade_dependent_input = item_input(
        board.board.id,
        None,
        "outside cascade",
        Position::Bottom,
        None,
        None,
    )?;
    cascade_dependent_input
        .dependencies
        .push(task_id(child.id)?);
    let cascade_dependent = store
        .create_item(&at(12), cascade_dependent_input, None)
        .await?
        .value
        .item;
    store
        .delete_item(&at(13), root.id, true, false, Precondition::default())
        .await?;
    let after_cascade = store.get_item(cascade_dependent.id).await?.value.card;
    assert_eq!(after_cascade.open_deps, None);
    assert_eq!(after_cascade.dep_count, None);
    Ok(())
}

pub async fn dependency_notifications_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context_as(store.as_ref(), "dependency-actor", 1).await?;
    let owner = context_as(store.as_ref(), "dependency-owner", 1).await?;
    let subscriber = context_as(store.as_ref(), "dependency-subscriber", 1).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let subscriber_id = subscriber.actor.id().ok_or(StoreError::Unauthorized)?;
    let board = make_board(&store, "dependency-notifications", 1).await?;
    store.join_board(&actor, board.board.id).await?;
    let blocker = store
        .create_item(
            &actor,
            item_input(
                board.board.id,
                None,
                "notification blocker",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut dependent_input = item_input(
        board.board.id,
        None,
        "notification dependent",
        Position::Bottom,
        None,
        None,
    )?;
    dependent_input.owner = Some(owner_id);
    dependent_input.subscribers.push(subscriber_id);
    dependent_input.dependencies.push(task_id(blocker.id)?);
    let dependent = store
        .create_item(&actor, dependent_input, None)
        .await?
        .value
        .item;
    let done = board.task_statuses[5].id;
    let backlog = board.task_statuses[0].id;
    let at = |now| WriteCtx {
        now: Timestamp(now),
        ..actor.clone()
    };
    for (time, target) in [(2, done), (3, done), (4, backlog)] {
        store
            .move_item(
                &at(time),
                blocker.id,
                MoveTo {
                    status: target,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    let actor_id = actor.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .claim_item(
            &at(5),
            blocker.id,
            ClaimItem {
                owner: actor_id,
                to_status: Some(done),
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    let notifications = store
        .list_inbox(
            owner_id,
            InboxFilter {
                topic: Some(Topic::DepsCleared),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(notifications.items.len(), 2);
    assert!(notifications.items.iter().all(|message| {
        message
            .subject
            .as_ref()
            .is_some_and(|subject| subject.as_str().contains("Dependencies cleared"))
            && message.body.as_str().contains("notification dependent")
    }));
    let subscriber_notifications = store
        .list_inbox(
            subscriber_id,
            InboxFilter {
                topic: Some(Topic::DepsCleared),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(subscriber_notifications.items.len(), 2);
    assert!(subscriber_notifications.items.iter().all(|message| {
        message
            .subject
            .as_ref()
            .is_some_and(|subject| subject.as_str().contains("Dependencies cleared"))
            && message.body.as_str().contains("notification dependent")
    }));
    assert_eq!(dependent.dep_count, Some(1));
    Ok(())
}

pub async fn claim_next_dependencies_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let owner = context_as(store.as_ref(), "dependency-claimer", 1)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    let mut seed = 0x5eed_u64;
    for graph in 0..8 {
        let board = make_board(&store, &format!("dependency-graph-{graph}"), 1).await?;
        let queued = board.task_statuses[1].id;
        let mut cards: Vec<board_core::ItemCard> = Vec::new();
        for index in 0..24 {
            let mut input = item_input(
                board.board.id,
                Some(queued),
                &format!("graph {graph} task {index}"),
                Position::Bottom,
                None,
                None,
            )?;
            for earlier in cards.iter().take(index) {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                if seed.is_multiple_of(19) {
                    input.dependencies.push(task_id(earlier.id)?);
                }
            }
            cards.push(store.create_item(&ctx, input, None).await?.value.item);
        }
        let blocked = store
            .list_items(
                ItemQuery {
                    board: board.board.id,
                    kind: ItemKind::Task,
                    status: None,
                    owner: board_core::OwnerFilter::Any,
                    subscriber: None,
                    project: None,
                    label: None,
                    parent: None,
                    blocked: Some(true),
                    active_before: None,
                    owner_state: None,
                    sort: board_core::ItemSort::Rank,
                    pull_request: None,
                    repo: None,
                    fields: Vec::new(),
                },
                PageRequest::first(),
            )
            .await?;
        let expected_blocked = cards
            .iter()
            .filter(|card| card.dep_count.unwrap_or(0) > 0)
            .map(|card| card.id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            blocked
                .items
                .iter()
                .map(|card| card.id)
                .collect::<std::collections::HashSet<_>>(),
            expected_blocked
        );
        let unblocked = store
            .list_items(
                ItemQuery {
                    board: board.board.id,
                    kind: ItemKind::Task,
                    status: None,
                    owner: board_core::OwnerFilter::Any,
                    subscriber: None,
                    project: None,
                    label: None,
                    parent: None,
                    blocked: Some(false),
                    active_before: None,
                    owner_state: None,
                    sort: board_core::ItemSort::Rank,
                    pull_request: None,
                    repo: None,
                    fields: Vec::new(),
                },
                PageRequest::first(),
            )
            .await?;
        let expected_unblocked = cards
            .iter()
            .filter(|card| card.dep_count.unwrap_or(0) == 0)
            .map(|card| card.id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            unblocked
                .items
                .iter()
                .map(|card| card.id)
                .collect::<std::collections::HashSet<_>>(),
            expected_unblocked
        );

        for tick in 0..24 {
            let claimed = store
                .claim_next_task(
                    &WriteCtx {
                        now: Timestamp(i64::from(tick) + 2),
                        ..ctx.clone()
                    },
                    ClaimNext {
                        board: board.board.id,
                        owner: board_core::ClaimNextOwner::Unowned(owner),
                        from: vec![queued],
                        to_status: Some(board.task_statuses[2].id),
                        project: None,
                        labels: Vec::new(),
                        min_priority: None,
                        message: None,
                        reopen: false,
                    },
                )
                .await?
                .value;
            let Some(claimed) = claimed else { break };
            assert_eq!(claimed.open_deps.unwrap_or(0), 0);
            assert!(!expected_blocked.contains(&claimed.id));
        }
    }
    Ok(())
}

pub async fn dependency_cycle_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let left_board = make_board(&store, "dependency-cycle-race-left", 1).await?;
    let right_board = make_board(&store, "dependency-cycle-race-right", 1).await?;
    let left = store
        .create_item(
            &ctx,
            item_input(
                left_board.board.id,
                None,
                "left",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let right = store
        .create_item(
            &ctx,
            item_input(
                right_board.board.id,
                None,
                "right",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = tokio::task::JoinSet::new();
    for (item, dependency) in [(left.id, task_id(right.id)?), (right.id, task_id(left.id)?)] {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .update_item(
                    &ctx,
                    item,
                    ItemPatch {
                        add_dependencies: vec![dependency],
                        ..ItemPatch::default()
                    },
                    Precondition::default(),
                )
                .await
        });
    }
    let mut successes = 0;
    let mut cycles = 0;
    while let Some(result) = jobs.join_next().await {
        match result.map_err(|error| StoreError::Internal(error.to_string()))? {
            Ok(_) => successes += 1,
            Err(StoreError::Conflict(ConflictReason::DependencyCycle { .. })) => cycles += 1,
            Err(error) => return Err(error),
        }
    }
    assert_eq!((successes, cycles), (1, 1));
    let left_detail = store.get_item(left.id).await?.value;
    let right_detail = store.get_item(right.id).await?.value;
    assert_eq!(
        left_detail.dependencies.len() + right_detail.dependencies.len(),
        1
    );
    Ok(())
}

/// A canonical whose dependencies reach more than 4,096 tasks does not
/// block a repoint: an unrelated dependent of the duplicate moves to it,
/// and one that the canonical already reaches is skipped as a cycle.
#[doc(hidden)]
pub async fn duplicate_repoint_large_closure_contract(store: Arc<dyn Store>) -> CaseResult {
    const LEAVES: usize = 4_040;
    const FAN_OUT: usize = 64;
    let ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "repoint-closure", 1).await?.board.id;
    let create = |title: String, dependencies: Vec<TaskId>| {
        let (store, ctx) = (Arc::clone(&store), ctx.clone());
        async move {
            let mut input = item_input(board, None, &title, Position::Bottom, None, None)?;
            input.dependencies = dependencies;
            let created = store.create_item(&ctx, input, None).await?;
            task_id(created.value.item.id)
        }
    };
    // Leaves in batches, so that a store with concurrent writers is not idle.
    let mut leaves = Vec::with_capacity(LEAVES);
    for batch in (0..LEAVES).collect::<Vec<_>>().chunks(32) {
        let mut jobs = tokio::task::JoinSet::new();
        for n in batch {
            let (n, job) = (*n, create(format!("leaf {n}"), Vec::new()));
            jobs.spawn(async move { job.await.map(|id| (n, id)) });
        }
        while let Some(done) = jobs.join_next().await {
            leaves.push(done.map_err(|error| StoreError::Internal(error.to_string()))??);
        }
    }
    leaves.sort_by_key(|(n, _)| *n);
    let leaves: Vec<TaskId> = leaves.into_iter().map(|(_, id)| id).collect();
    let mut middles = Vec::new();
    for (n, group) in leaves.chunks(FAN_OUT).enumerate() {
        middles.push(create(format!("middle {n}"), group.to_vec()).await?);
    }
    // 1 + 64 + 4,040 tasks: more than 4,096.
    let canonical = create("canonical".into(), middles).await?;
    let duplicate = create("duplicate".into(), Vec::new()).await?;
    let unrelated = create("unrelated dependent".into(), vec![duplicate]).await?;
    // A leaf of the canonical's closure that also depends on the duplicate:
    // repointing it would close a cycle.
    let reached = leaves[LEAVES - 1];
    let patch = ItemPatch {
        add_dependencies: vec![duplicate],
        ..ItemPatch::default()
    };
    store
        .update_item(&ctx, reached.into(), patch, Precondition::default())
        .await?;
    let mark = MarkDuplicate {
        repoint_deps: true,
        message: None,
        precondition: Precondition::default(),
    };
    let marked = store
        .mark_duplicate(&ctx, duplicate.into(), canonical.into(), mark)
        .await?
        .value;
    assert_eq!(
        marked.repointed.iter().map(|r| r.id).collect::<Vec<_>>(),
        [unrelated.into()]
    );
    assert_eq!(marked.not_repointed.len(), 1, "{:?}", marked.not_repointed);
    assert_eq!(marked.not_repointed[0].item.id, reached.into());
    assert_eq!(
        marked.not_repointed[0].reason,
        board_core::RepointReason::Cycle
    );
    let edges = |detail: board_core::ItemDetail| {
        let deps: Vec<TaskId> = detail.dependencies.iter().map(|d| d.id).collect();
        let dependents: Vec<TaskId> = detail.dependents.iter().map(|d| d.id).collect();
        (deps, dependents)
    };
    let moved = edges(store.get_item(unrelated.into()).await?.value);
    assert_eq!(moved.0, [canonical]);
    let kept = edges(store.get_item(reached.into()).await?.value);
    assert!(kept.0.contains(&duplicate), "{kept:?}");
    let left = edges(store.get_item(duplicate.into()).await?.value);
    assert_eq!(left.1, [reached]);
    Ok(())
}

/// A hosted caller whom a full dependency refuses is not told how many tasks
/// block on it, nor that the dependents are on boards it cannot read; a local
/// caller is told the count.
#[doc(hidden)]
pub async fn hosted_dependent_capacity_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    let caller = context_as(store.as_ref(), "capacity-caller", 1).await?;
    let other = context_as(store.as_ref(), "capacity-other", 1).await?;
    let caller_id = caller.actor.id().ok_or(StoreError::Unauthorized)?;
    let own = board_input("capacity-own", None)?;
    let own = store.create_board(&caller, own).await?.value.board.id;
    let away = board_input("capacity-away", None)?;
    let away = store.create_board(&other, away).await?.value.board.id;
    let mut tasks = Vec::new();
    for title in ["dependency", "late dependent"] {
        let input = item_input(own, None, title, Position::Bottom, None, None)?;
        tasks.push(store.create_item(&caller, input, None).await?.value.item.id);
    }
    for number in 0..board_core::limits::MAX_DEPENDENTS {
        let title = format!("hidden dependent {number}");
        let mut input = item_input(away, None, &title, Position::Bottom, None, None)?;
        input.dependencies.push(task_id(tasks[0])?);
        store.create_item(&other, input, None).await?;
    }
    let blocker = task_id(tasks[0])?;
    let patch = || ItemPatch {
        add_dependencies: vec![blocker],
        ..ItemPatch::default()
    };
    let target = Target::Item(ItemRef::Id(tasks[1]), None);
    store.set_admin_grants_only(true);
    let write = store.update_item(&caller, tasks[1], patch(), Precondition::default());
    let hosted = run(caller_id, "update_item", target, write).await;
    store.set_admin_grants_only(false);
    assert!(
        matches!(&hosted, Err(StoreError::Invalid(text))
            if text == "dependency cannot take more dependents"),
        "{hosted:?}"
    );
    let local = store
        .update_item(&caller, tasks[1], patch(), Precondition::default())
        .await;
    assert!(
        matches!(&local, Err(StoreError::Invalid(text))
            if text.contains("already blocks 256 tasks")),
        "{local:?}"
    );
    Ok(())
}

/// Whether the item card of an event body carries a dependency count.
fn has_counts(body: &EventBody) -> bool {
    serde_json::to_value(body).is_ok_and(|wire| {
        wire["data"]["item"].get("dep_count").is_some()
            || wire["data"]["item"].get("open_deps").is_some()
    })
}

/// Every event of a member's item history, read one event per page.
async fn history_pages(
    store: &Arc<dyn Store>,
    item: board_core::ItemId,
    member: board_core::AgentId,
    newest_first: bool,
) -> Result<Vec<board_core::Event>, StoreError> {
    let mut events = Vec::new();
    let mut after = None;
    for _ in 0..100 {
        let request = PageRequest::new(Some(1), after)?;
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            store.item_history_for_member(item, None, request, newest_first, member),
        )
        .await
        .map_err(|_| StoreError::Internal("member history page timed out".into()))??;
        assert!(page.items.len() <= 1, "{page:?}");
        events.extend(page.items);
        after = page.next;
        if after.is_none() {
            return Ok(events);
        }
    }
    Err(StoreError::Internal("member history never ended".into()))
}

/// Checks each member read event against the stored event with the same
/// position: equal to the stored event with its counts cleared by hand, and
/// equal to itself after a JSON round trip. Returns the positions of the
/// events whose stored card carried counts.
fn cleared_reads(
    stored: &[board_core::Event],
    read: &[board_core::Event],
) -> Result<Vec<board_core::Seq>, StoreError> {
    let mut counted = Vec::new();
    for event in read {
        let raw = stored
            .iter()
            .find(|raw| raw.seq == event.seq)
            .ok_or_else(|| StoreError::Internal(format!("no stored event {:?}", event.seq)))?;
        let mut cleared = raw.body.clone();
        cleared.clear_dependency_counts();
        assert_eq!(event.body, cleared);
        assert!(!has_counts(&event.body), "{event:?}");
        let wire = serde_json::to_value(&event.body)
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        let again: EventBody = serde_json::from_value(wire)
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        assert_eq!(again, cleared);
        if has_counts(&raw.body) {
            counted.push(event.seq);
        }
    }
    Ok(counted)
}

/// A member's item history and activity hold no dependency count on an event
/// card.
pub async fn member_history_dependency_counts_contract(store: Arc<dyn Store>) -> CaseResult {
    let owner = context(store.as_ref(), 1).await?;
    let reader = context_as(store.as_ref(), "history-counts-reader", 1).await?;
    let member = reader
        .actor
        .id()
        .ok_or_else(|| StoreError::Internal("reader id".into()))?;
    let source = make_board(&store, "history-counts-source", 1).await?;
    let dependent_board = make_board(&store, "history-counts-dependent", 1).await?;
    let spare = make_board(&store, "history-counts-spare", 1).await?;
    let other_board = make_board(&store, "history-counts-other", 1).await?;
    for held in [&source, &dependent_board, &spare] {
        store
            .add_member(&owner, held.board.id, AgentLookup::Id(member), None)
            .await?;
    }
    let blocker = make_item(&store, source.board.id, None, "visible blocker", 1)
        .await?
        .item;
    let other = make_item(&store, other_board.board.id, None, "other blocker", 1)
        .await?
        .item;
    let mut input = item_input(
        dependent_board.board.id,
        None,
        "dependent",
        Position::Bottom,
        None,
        None,
    )?;
    input.dependencies = vec![task_id(blocker.id)?, task_id(other.id)?];
    let dependent = store.create_item(&owner, input, None).await?.value.item;
    let done = source
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("done status".into()))?
        .id;
    let local = WriteCtx {
        actor: ActorRef::LocalAdmin,
        ..owner.clone()
    };
    let scan_start = store.head().await?;
    store.set_admin_grants_only(true);
    let moved = async {
        let none = Precondition::default();
        for (board, status) in [(spare.board.id, None), (source.board.id, Some(done))] {
            let status = status.map(StatusRef::Id);
            store
                .move_item_board(
                    &local,
                    blocker.id,
                    board,
                    status,
                    None,
                    None,
                    none,
                    u64::MAX,
                )
                .await?;
        }
        Ok::<_, StoreError>(())
    }
    .await;
    store.set_admin_grants_only(false);
    moved?;
    let retitle = ItemPatch {
        title: Some(board_core::ItemTitle::parse("dependent renamed")?),
        ..ItemPatch::default()
    };
    store
        .update_item(&owner, dependent.id, retitle, Precondition::default())
        .await?;
    let twin = make_item(&store, dependent_board.board.id, None, "twin", 1)
        .await?
        .item;
    let canonical = make_item(&store, dependent_board.board.id, None, "canonical", 1)
        .await?
        .item;
    let mut input = item_input(
        dependent_board.board.id,
        None,
        "twin child",
        Position::Bottom,
        None,
        None,
    )?;
    input.dependencies = vec![task_id(blocker.id)?];
    let child = store.create_item(&owner, input, None).await?.value.item;
    for (item, of) in [(child.id, twin.id), (twin.id, canonical.id)] {
        let mark = MarkDuplicate {
            repoint_deps: false,
            message: None,
            precondition: Precondition::default(),
        };
        store.mark_duplicate(&owner, item, of, mark).await?;
    }
    let stored = store
        .item_history(dependent.id, PageRequest::first())
        .await?
        .items;
    let stored_child = store
        .item_history(child.id, PageRequest::first())
        .await?
        .items;
    let relation = stored_child
        .iter()
        .find(|event| {
            matches!(
                &event.body,
                EventBody::RelationsChanged { item: Some(_), .. }
            ) && has_counts(&event.body)
        })
        .ok_or_else(|| StoreError::Internal("no relations event with counts".into()))?
        .seq;
    let recount = stored
        .iter()
        .find(|event| event.body.is_dependency_recount() && has_counts(&event.body))
        .ok_or_else(|| StoreError::Internal("no recount event with counts".into()))?
        .seq;
    for newest_first in [false, true] {
        let paged = history_pages(&store, dependent.id, member, newest_first).await?;
        assert!(paged.len() > 1, "{paged:?}");
        assert!(cleared_reads(&stored, &paged)?.contains(&recount));
        let paged = history_pages(&store, child.id, member, newest_first).await?;
        assert!(paged.len() > 1, "{paged:?}");
        assert!(cleared_reads(&stored_child, &paged)?.contains(&relation));
        assert!(paged.iter().any(|event| event.seq == relation
            && matches!(
                &event.body,
                EventBody::RelationsChanged { item: Some(_), .. }
            )));
    }
    for newest_first in [false, true] {
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            store.item_history_for_member(
                dependent.id,
                None,
                PageRequest::first(),
                newest_first,
                member,
            ),
        )
        .await
        .map_err(|_| StoreError::Internal("member history timed out".into()))??;
        assert!(
            page.items
                .iter()
                .any(|event| event.body.is_dependency_recount()),
            "{page:?}"
        );
        let wire = page
            .items
            .iter()
            .map(|event| serde_json::to_value(&event.body))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        for card in wire.iter().filter_map(|data| data["data"].get("item")) {
            assert!(
                card.get("dep_count").is_none() && card.get("open_deps").is_none(),
                "{card}"
            );
        }
    }
    let scopes = [
        ActivityScope::Board(dependent_board.board.id),
        ActivityScope::Item(dependent.id),
    ];
    for scope in scopes {
        let query = ActivityQuery {
            scope,
            kinds: vec![ActivityKind::Deps, ActivityKind::Edits],
            since: None,
            filters: board_core::ActivityFilters::default(),
        };
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            store.activity_for_member(query.clone(), PageRequest::first(), member),
        )
        .await
        .map_err(|_| StoreError::Internal("member activity timed out".into()))??;
        assert!(
            page.items
                .iter()
                .any(|event| event.body.is_dependency_recount()),
            "{page:?}"
        );
        for event in &page.items {
            let wire = serde_json::to_value(&event.body)
                .map_err(|error| StoreError::Internal(error.to_string()))?;
            if let Some(card) = wire["data"].get("item") {
                assert!(
                    card.get("dep_count").is_none() && card.get("open_deps").is_none(),
                    "{card}"
                );
            }
        }
        let local = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            store.activity(query, PageRequest::first()),
        )
        .await
        .map_err(|_| StoreError::Internal("activity timed out".into()))??;
        let recounts = local
            .items
            .iter()
            .filter(|event| event.body.is_dependency_recount())
            .collect::<Vec<_>>();
        assert!(
            !recounts.is_empty() && recounts.iter().all(|event| has_counts(&event.body)),
            "{local:?}"
        );
    }
    let mut scan = crate::EventFilter {
        boards: vec![dependent_board.board.id],
        ..crate::EventFilter::default()
    };
    let counted_cards = |events: &[Arc<board_core::Event>]| -> (bool, bool, bool) {
        let recount = events
            .iter()
            .any(|event| event.body.is_dependency_recount());
        let recounted = events
            .iter()
            .filter(|event| event.body.is_dependency_recount())
            .all(|event| has_counts(&event.body));
        (
            recount,
            recounted,
            events.iter().any(|event| has_counts(&event.body)),
        )
    };
    // A backend without member event scans reports the read as unsupported.
    scan.member = Some(member);
    let scanned = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        store.events_after_page(&scan_start, &scan, 100),
    )
    .await
    .map_err(|_| StoreError::Internal("member event scan timed out".into()))?;
    match scanned {
        Err(StoreError::Unsupported(_)) => return Ok(()),
        scanned => {
            let (recount, _, counted) = counted_cards(&scanned?.events);
            assert!(
                recount && !counted,
                "member scan recount {recount} counts {counted}"
            );
        }
    }
    scan.member = None;
    let local = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        store.events_after(&scan_start, &scan, 100),
    )
    .await
    .map_err(|_| StoreError::Internal("event scan timed out".into()))??;
    let (recount, recounted, _) = counted_cards(&local);
    assert!(
        recount && recounted,
        "scan recount {recount} recount counts {recounted}"
    );
    Ok(())
}
