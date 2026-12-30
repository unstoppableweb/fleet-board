//! `resolve_items`: a batch of item references resolves from one snapshot,
//! enforcing board membership when scoped to a hosted member.

use super::{
    Arc, CaseResult, Store, StoreError, context, context_as, item_input, make_board, make_item,
};
use crate::BoardWithStatuses;
use board_core::{
    AgentLookup, BoardPatch, BoardSlug, Color, ConflictReason, EventBody, Fingerprint, ItemCard,
    ItemChange, ItemKind, ItemRef, PageRequest, RefItem, ResolvedRef, StatusCategory, StatusId,
    StatusRole,
    appearance::ProjectAppearancePatch,
    input::{ItemPatch, MarkDuplicate, Position, Precondition},
    limits,
};

fn category(
    board: &BoardWithStatuses,
    kind: ItemKind,
    status: StatusId,
) -> CaseResult<StatusCategory> {
    let statuses = match kind {
        ItemKind::Project => &board.project_statuses,
        _ => &board.task_statuses,
    };
    statuses
        .iter()
        .find(|candidate| candidate.id == status)
        .map(|found| found.category)
        .ok_or_else(|| StoreError::Internal("a fixture item's status is missing".into()))
}

fn expected(
    reference: &str,
    card: &ItemCard,
    slug: &BoardSlug,
    status_category: StatusCategory,
) -> ResolvedRef {
    ResolvedRef {
        reference: reference.to_owned(),
        item: RefItem {
            appearance: card.appearance.clone(),
            id: card.id,
            board_id: card.board_id,
            board_slug: slug.clone(),
            number: card.number,
            kind: card.kind,
            title: card.title.clone(),
            status_category,
            status_role: None,
        },
    }
}

/// Resolves a task, a project, a moved task under its former number and an
/// item on a renamed board under its former slug, by number, id and key, in
/// request order. Leaves out a deleted item, an unknown number or board, a
/// reference that does not parse and a repeated reference, with no error.
/// More than [`limits::MAX_RESOLVE_REFS`] references is `Invalid`.
///
/// When `member` is `Some`, enforces hosted board membership on both the
/// referenced board (including aliases) and the item's current board, leaving
/// unreadable items and aliases out with no error.
#[doc(hidden)]
pub async fn resolve_items_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(resolve_items_cases(store, true)).await
}

/// The `resolve_items` contract without its `delete_item` assertion, for
/// a store that serves reference resolution without item deletion.
#[doc(hidden)]
pub async fn resolve_items_without_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(resolve_items_cases(store, false)).await
}

async fn resolve_items_cases(store: Arc<dyn Store>, include_delete: bool) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let home = make_board(&store, "resolve-home", 2).await?;
    let target = make_board(&store, "resolve-target", 3).await?;
    let renamed = make_board(&store, "resolve-renamed", 4).await?;

    // Every fixture exists before the delete and the move, so no later item
    // can take a number that the case expects to stay unresolved.
    let task = store
        .create_item(
            &actor,
            item_input(
                home.board.id,
                None,
                "Live task",
                Position::Bottom,
                None,
                Some("live-key"),
            )?,
            // A keyed create needs the request's fingerprint.
            Some(Fingerprint::from_bytes([121; 32])),
        )
        .await?
        .value
        .item;
    let mut styled_task = item_input(
        home.board.id,
        None,
        "Styled task",
        Position::Bottom,
        None,
        None,
    )?;
    styled_task.appearance.icon = Some("folder".into());
    assert!(matches!(
        store.create_item(&actor, styled_task, None).await,
        Err(StoreError::Invalid(_))
    ));
    for appearance in [
        ProjectAppearancePatch {
            icon: Some(Some("folder".into())),
            color: None,
        },
        ProjectAppearancePatch {
            icon: None,
            color: Some(Some(Color::parse("#112233")?)),
        },
        ProjectAppearancePatch {
            icon: Some(None),
            color: None,
        },
        ProjectAppearancePatch {
            icon: None,
            color: Some(None),
        },
    ] {
        assert!(matches!(
            store
                .update_item(
                    &actor,
                    task.id,
                    ItemPatch {
                        appearance,
                        ..Default::default()
                    },
                    Precondition::default()
                )
                .await,
            Err(StoreError::Invalid(_))
        ));
    }
    let mut project_input = item_input(
        home.board.id,
        None,
        "Live project",
        Position::Bottom,
        None,
        None,
    )?;
    project_input.kind = ItemKind::Project;
    project_input.appearance.icon = Some("folder".into());
    project_input.appearance.color = Some(Color::parse("#ABC")?);
    let project_write = store.create_item(&actor, project_input, None).await?;
    assert!(
        matches!(&project_write.events[..], [event] if matches!(&event.body,
            EventBody::ItemCreated { fields, changes: Some(changes), .. }
                if fields == &["icon", "color"]
                    && matches!(&changes[..], [ItemChange::Icon { .. }, ItemChange::Color { .. }])
        ))
    );
    let project = project_write.value.item;
    assert_eq!(project.appearance.icon.as_deref(), Some("folder"));
    assert_eq!(project.appearance.color, Some(Color::parse("#aabbcc")?));
    let deleted = if include_delete {
        Some(
            make_item(&store, home.board.id, None, "Deleted task", 5)
                .await?
                .item,
        )
    } else {
        None
    };
    let moving = store
        .create_item(
            &actor,
            item_input(
                home.board.id,
                None,
                "Moved task",
                Position::Bottom,
                None,
                Some("moved-key"),
            )?,
            Some(Fingerprint::from_bytes([122; 32])),
        )
        .await?
        .value
        .item;
    let on_renamed = make_item(&store, renamed.board.id, None, "Renamed board task", 7)
        .await?
        .item;
    if let Some(deleted) = &deleted {
        store
            .delete_item(&actor, deleted.id, false, false, Precondition::default())
            .await?;
    }
    let moved = store
        .move_item_board(
            &actor,
            moving.id,
            target.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?
        .value
        .item;
    let renamed_slug: BoardSlug = "resolve-renamed-now".parse()?;
    store
        .update_board(
            &actor,
            renamed.board.id,
            BoardPatch {
                slug: Some(renamed_slug.clone()),
                ..BoardPatch::default()
            },
        )
        .await?;

    let home_slug = &home.board.slug;
    let task_number = format!("{home_slug}#{}", task.number);
    let task_id_ref = task.id.to_string();
    let project_id = project.id.to_string();
    let moved_former = format!("{home_slug}#{}", moving.number);
    let moved_former_key = format!("{home_slug}/moved-key");
    let moved_current = format!("{}#{}", target.board.slug, moved.number);
    let moved_id_ref = moved.id.to_string();
    let task_key = format!("{home_slug}/live-key");
    let renamed_former = format!("resolve-renamed#{}", on_renamed.number);
    let renamed_id_ref = on_renamed.id.to_string();
    let mut refs = vec![task_number.clone(), project_id.clone()];
    if let Some(deleted) = &deleted {
        refs.push(format!("{home_slug}#{}", deleted.number));
        refs.push(deleted.id.to_string());
    }
    refs.extend([
        moved_former.clone(),
        moved_former_key.clone(),
        format!("{home_slug}#999"),
        "resolve-nowhere#1".to_owned(),
        "not a ref".to_owned(),
        String::new(),
        format!("{home_slug}#0"),
        format!("{home_slug}#{}", u64::MAX),
        task_key.clone(),
        renamed_former.clone(),
        task_number.clone(),
    ]);
    let resolved = store.resolve_items(&refs, None).await?;
    let head = store.get_item(task.id).await?.cursor;
    assert_eq!(
        resolved.cursor, head,
        "the batch reads the current snapshot"
    );
    let task_expected = expected(
        &task_number,
        &task,
        home_slug,
        category(&home, ItemKind::Task, task.status_id)?,
    );
    let project_expected = expected(
        &project_id,
        &project,
        home_slug,
        category(&home, ItemKind::Project, project.status_id)?,
    );
    let moved_former_expected = expected(
        &moved_former,
        &moved,
        &target.board.slug,
        category(&target, ItemKind::Task, moved.status_id)?,
    );
    let moved_former_key_expected = expected(
        &moved_former_key,
        &moved,
        &target.board.slug,
        category(&target, ItemKind::Task, moved.status_id)?,
    );
    let task_key_expected = expected(
        &task_key,
        &task,
        home_slug,
        category(&home, ItemKind::Task, task.status_id)?,
    );
    let renamed_former_expected = expected(
        &renamed_former,
        &on_renamed,
        &renamed_slug,
        category(&renamed, ItemKind::Task, on_renamed.status_id)?,
    );
    assert_eq!(
        resolved.value,
        vec![
            task_expected.clone(),
            project_expected.clone(),
            // The former number names the moved task, with its current
            // board and number.
            moved_former_expected.clone(),
            moved_former_key_expected.clone(),
            task_key_expected.clone(),
            renamed_former_expected.clone(),
        ]
    );
    assert_ne!(moved.board_id, moving.board_id);

    // Hosted board-grant access: an unreadable board shows no title, id or
    // alias (including moved-item aliases across granted and ungranted boards).
    let reader = context_as(store.as_ref(), "resolve-reader", 10)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    let scoped_refs = vec![
        task_number.clone(),
        task_id_ref.clone(),
        project_id.clone(),
        task_key,
        moved_former,
        moved_former_key,
        moved_current.clone(),
        moved_id_ref.clone(),
        renamed_former.clone(),
        renamed_id_ref,
    ];
    assert!(
        store
            .resolve_items(&scoped_refs, Some(reader))
            .await?
            .value
            .is_empty(),
        "an agent with no board memberships resolves nothing"
    );

    // Granting only `home` resolves live items on `home`, but omits `moved`
    // (even via its former alias on `home`) and omits items on `renamed`.
    store
        .add_member(&actor, home.board.id, AgentLookup::Id(reader), None)
        .await?;
    let home_only = store.resolve_items(&scoped_refs, Some(reader)).await?;
    assert_eq!(
        home_only.value,
        vec![
            task_expected.clone(),
            expected(
                &task_id_ref,
                &task,
                home_slug,
                category(&home, ItemKind::Task, task.status_id)?,
            ),
            project_expected.clone(),
            task_key_expected.clone(),
        ]
    );

    // Granting both `home` and `target` resolves `moved` by former alias,
    // current number and id; `renamed` stays hidden.
    store
        .add_member(&actor, target.board.id, AgentLookup::Id(reader), None)
        .await?;
    let moved_current_expected = expected(
        &moved_current,
        &moved,
        &target.board.slug,
        category(&target, ItemKind::Task, moved.status_id)?,
    );
    let moved_id_expected = expected(
        &moved_id_ref,
        &moved,
        &target.board.slug,
        category(&target, ItemKind::Task, moved.status_id)?,
    );
    let both_granted = store.resolve_items(&scoped_refs, Some(reader)).await?;
    assert_eq!(
        both_granted.value,
        vec![
            task_expected,
            expected(
                &task_id_ref,
                &task,
                home_slug,
                category(&home, ItemKind::Task, task.status_id)?,
            ),
            project_expected,
            task_key_expected,
            moved_former_expected,
            moved_former_key_expected,
            moved_current_expected.clone(),
            moved_id_expected.clone(),
        ]
    );

    let history =
        || store.item_history_for_member(project.id, None, PageRequest::first(), false, reader);
    assert!(history().await?.items.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCreated { item, .. }
            if item.id == project.id && item.title == project.title && item.appearance == project.appearance
    )));

    // Removing `home` leaves `target` granted: `moved` resolves by `target`
    // number and id, and its former alias on ungranted `home` is omitted.
    store
        .remove_member(&actor, home.board.id, AgentLookup::Id(reader), false)
        .await?;
    assert!(matches!(
        store
            .get_item_for_member(&ItemRef::Id(project.id), reader)
            .await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(history().await, Err(StoreError::NotFound { .. })));
    let target_only = store.resolve_items(&scoped_refs, Some(reader)).await?;
    assert_eq!(
        target_only.value,
        vec![moved_current_expected, moved_id_expected]
    );

    let former_slug_ref = std::slice::from_ref(&renamed_former);
    let ungranted = store.resolve_items(former_slug_ref, Some(reader)).await?;
    assert_eq!(ungranted.value, [] as [ResolvedRef; 0]);
    store
        .add_member(&actor, renamed.board.id, AgentLookup::Id(reader), None)
        .await?;
    let granted = store.resolve_items(former_slug_ref, Some(reader)).await?;
    assert_eq!(granted.value, vec![renamed_former_expected]);

    assert!(matches!(
        store.resolve_items(&[], None).await,
        Err(StoreError::Invalid(_))
    ));
    let too_many = vec![task_number; limits::MAX_RESOLVE_REFS + 1];
    assert!(
        matches!(
            store.resolve_items(&too_many, None).await,
            Err(StoreError::Invalid(_))
        ),
        "more than the limit is invalid"
    );
    let at_limit = vec![project_id; limits::MAX_RESOLVE_REFS];
    assert_eq!(store.resolve_items(&at_limit, None).await?.value.len(), 1);
    let title = board_core::ItemTitle::parse("Renamed project")?;
    let update = |icon: &str| {
        store.update_item(
            &actor,
            project.id,
            ItemPatch {
                title: Some(title.clone()),
                appearance: ProjectAppearancePatch {
                    icon: Some(Some(icon.into())),
                    color: Some(None),
                },
                ..Default::default()
            },
            Precondition {
                if_version: Some(project.version),
                ..Default::default()
            },
        )
    };
    let (a, b) = tokio::join!(update("gem"), update("rocket"));
    let (winner, other) = if a.is_ok() { (a?, b) } else { (b?, a) };
    assert!(matches!(
        other,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
    ));
    assert_eq!(winner.value.item.version, project.version + 1);
    assert_eq!(winner.value.item.appearance.color, None);
    assert!(
        matches!(&winner.events[..], [event] if matches!(&event.body,
            EventBody::ItemUpdated { item, fields, changes: Some(changes), .. }
                if item.appearance == winner.value.item.appearance
                    && fields == &["title", "icon", "color"]
                    && matches!(&changes[..], [ItemChange::Title { .. }, ItemChange::Icon { .. }, ItemChange::Color { to: None, .. }])
        ))
    );
    let resolved = store.resolve_items(&at_limit[..1], None).await?;
    assert_eq!(
        resolved.value[0].item.appearance,
        winner.value.item.appearance
    );
    let before = store.head().await?;
    let unchanged = store
        .update_item(
            &actor,
            project.id,
            ItemPatch {
                appearance: ProjectAppearancePatch {
                    icon: Some(winner.value.item.appearance.icon.clone()),
                    color: Some(None),
                },
                ..Default::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(unchanged.events, []);
    assert_eq!(unchanged.value.item.version, winner.value.item.version);
    assert_eq!(store.head().await?, before);

    let canonical = make_item(&store, target.board.id, None, "Canonical task", 11).await?;
    store
        .mark_duplicate(
            &actor,
            moved.id,
            canonical.item.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let duplicate = store
        .resolve_items(&[moved_id_ref], Some(reader))
        .await?
        .value;
    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate[0].item.status_category, StatusCategory::Done);
    assert_eq!(duplicate[0].item.status_role, Some(StatusRole::Duplicate));
    Ok(())
}
