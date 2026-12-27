//! Parent counters follow the same non-done rule as project counters.
use super::{CaseResult, context, item_input, make_board, make_item, status_input, task_id};
use crate::{Store, StoreError};
use board_core::{
    Event, EventBody, EventKind, ItemId, ItemKind, StatusCategory,
    input::{
        ClaimItem, ClaimNext, ItemPatch, MarkDuplicate, MoveTo, NewItem, Position, Precondition,
        ReleaseItem, StatusPatch,
    },
};
use std::sync::Arc;

async fn counters(store: &dyn Store, parent: ItemId, total: u64, open: u64) -> CaseResult {
    let card = store.get_item(parent).await?.value.card;
    assert_eq!(card.child_count, Some(total));
    assert_eq!(
        serde_json::to_value(&card).map_err(|e| StoreError::Internal(e.to_string()))?["open_child_count"],
        open
    );
    Ok(())
}

fn counter_event(events: &[Arc<Event>], parent: ItemId, total: u64, open: u64) -> CaseResult {
    let event = events
        .iter()
        .find(|event| {
            matches!(
                event.body, EventBody::ItemCounters { item_id, .. } if item_id == parent
            )
        })
        .ok_or_else(|| StoreError::Internal("missing parent counter event".into()))?;
    let value =
        serde_json::to_value(&event.body).map_err(|e| StoreError::Internal(e.to_string()))?;
    assert_eq!(value["data"]["child_count"], total);
    assert_eq!(value["data"]["open_child_count"], open);
    Ok(())
}

/// Checks all paths that change child membership or whether a child is open.
pub async fn open_child_count_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "child-counters", 1).await?;
    let ctx = context(store.as_ref(), 2).await?;
    let done = board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Done && s.role.is_none())
        .ok_or_else(|| StoreError::Internal("missing done status".into()))?
        .id;
    let queued = board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Queued)
        .ok_or_else(|| StoreError::Internal("missing queued status".into()))?
        .id;
    let p = make_item(&store, board.board.id, None, "parent", 2)
        .await?
        .item;
    let q = make_item(&store, board.board.id, None, "other parent", 2)
        .await?
        .item;
    counters(store.as_ref(), p.id, 0, 0).await?;
    let input = item_input(
        board.board.id,
        None,
        "child",
        Position::Bottom,
        Some(task_id(p.id)?),
        None,
    )?;
    let created = store.create_item(&ctx, input.clone(), None).await?;
    let child = created.value.item.id;
    counters(store.as_ref(), p.id, 1, 1).await?;
    counter_event(&created.events, p.id, 1, 1)?;
    let moved = store
        .move_item(
            &ctx,
            child,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    counter_event(&moved.events, p.id, 1, 0)?;
    let claimed = store
        .claim_item(
            &ctx,
            child,
            ClaimItem {
                owner: ctx
                    .actor
                    .id()
                    .ok_or_else(|| StoreError::Internal("missing actor".into()))?,
                to_status: None,
                message: None,
                steal: false,
                reopen: true,
            },
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 1).await?;
    counter_event(&claimed.events, p.id, 1, 1)?;
    let released = store
        .release_item(
            &ctx,
            child,
            ReleaseItem {
                to_status: Some(done),
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    counter_event(&released.events, p.id, 1, 0)?;
    let next = store
        .claim_next_task(
            &ctx,
            ClaimNext {
                board: board.board.id,
                owner: board_core::ClaimNextOwner::Unowned(
                    ctx.actor.id().ok_or(StoreError::Unauthorized)?,
                ),
                from: vec![done],
                to_status: None,
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: true,
            },
        )
        .await?;
    assert_eq!(
        next.value.as_ref().map(|transition| transition.item.id),
        Some(child)
    );
    counters(store.as_ref(), p.id, 1, 1).await?;
    counter_event(&next.events, p.id, 1, 1)?;
    store
        .release_item(
            &ctx,
            child,
            ReleaseItem {
                to_status: Some(done),
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    assert_eq!(store.get_item(p.id).await?.value.card.version, p.version);
    // Reparenting a done child changes only total counts.
    store
        .update_item(
            &ctx,
            child,
            ItemPatch {
                parent: Some(Some(task_id(q.id)?)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 0, 0).await?;
    counters(store.as_ref(), q.id, 1, 0).await?;
    store
        .update_item(
            &ctx,
            child,
            ItemPatch {
                parent: Some(None),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), q.id, 0, 0).await?;
    store
        .update_item(
            &ctx,
            child,
            ItemPatch {
                parent: Some(Some(task_id(p.id)?)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .move_item(
            &ctx,
            child,
            MoveTo {
                status: queued,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 1).await?;
    // Reparent an open child, then clear and restore its parent.
    for parent in [Some(task_id(q.id)?), None, Some(task_id(p.id)?)] {
        store
            .update_item(
                &ctx,
                child,
                ItemPatch {
                    parent: Some(parent),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await?;
        counters(
            store.as_ref(),
            p.id,
            u64::from(parent == Some(task_id(p.id)?)),
            u64::from(parent == Some(task_id(p.id)?)),
        )
        .await?;
        counters(
            store.as_ref(),
            q.id,
            u64::from(parent == Some(task_id(q.id)?)),
            u64::from(parent == Some(task_id(q.id)?)),
        )
        .await?;
    }
    let duplicate = store
        .mark_duplicate(
            &ctx,
            child,
            q.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    counter_event(&duplicate.events, p.id, 1, 0)?;
    store
        .move_item(
            &ctx,
            child,
            MoveTo {
                status: queued,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 1).await?;
    // A category edit changes the open state of every child in that status.
    store
        .update_status(
            &ctx,
            queued,
            StatusPatch {
                category: Some(StatusCategory::Done),
                ..StatusPatch::default()
            },
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    store
        .update_status(
            &ctx,
            queued,
            StatusPatch {
                category: Some(StatusCategory::Queued),
                ..StatusPatch::default()
            },
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 1).await?;
    store
        .move_item(
            &ctx,
            p.id,
            MoveTo {
                status: queued,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    // Put the child before its parent so deletion must not save a stale parent card.
    store
        .move_item(
            &ctx,
            child,
            MoveTo {
                status: queued,
                position: Position::Top,
            },
            None,
            Precondition::default(),
        )
        .await?;
    // Status deletion relocates children through the same counter contract.
    store.delete_status(&ctx, queued, Some(done)).await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    let target = make_board(&store, "child-counter-target", 3).await?;
    let moved = store
        .move_item_board(
            &ctx,
            child,
            target.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    counters(store.as_ref(), p.id, 0, 0).await?;
    counter_event(&moved.events, p.id, 0, 0)?;
    // Create in done and delete in done, then create and delete an open child.
    let mut input = input;
    input.status = Some(done);
    let done_child = store
        .create_item(&ctx, input.clone(), None)
        .await?
        .value
        .item;
    counters(store.as_ref(), p.id, 1, 0).await?;
    store
        .delete_item(&ctx, done_child.id, false, false, Precondition::default())
        .await?;
    counters(store.as_ref(), p.id, 0, 0).await?;
    input.status = board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Active)
        .map(|s| s.id);
    let open_child = store.create_item(&ctx, input, None).await?.value.item;
    counters(store.as_ref(), p.id, 1, 1).await?;
    // Moving an open child off the board removes its open contribution too.
    let moved = store
        .move_item_board(
            &ctx,
            open_child.id,
            target.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    counters(store.as_ref(), p.id, 0, 0).await?;
    counter_event(&moved.events, p.id, 0, 0)?;
    let open_child = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                status: board
                    .task_statuses
                    .iter()
                    .find(|s| s.category == StatusCategory::Active)
                    .map(|s| s.id),
                ..item_input(
                    board.board.id,
                    None,
                    "delete open",
                    Position::Bottom,
                    Some(task_id(p.id)?),
                    None,
                )?
            },
            None,
        )
        .await?
        .value
        .item;
    counters(store.as_ref(), p.id, 1, 1).await?;
    store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                Some(open_child.status_id),
                "grandchild",
                Position::Bottom,
                Some(task_id(open_child.id)?),
                None,
            )?,
            None,
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 1).await?;
    counters(store.as_ref(), open_child.id, 1, 1).await?;
    let deleted = store
        .delete_item(&ctx, open_child.id, true, false, Precondition::default())
        .await?;
    counters(store.as_ref(), p.id, 0, 0).await?;
    counter_event(&deleted.events, p.id, 0, 0)?;
    // Marking a child duplicate of its parent can also transfer its owner as a subscriber.
    let owned_child = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                owner: ctx.actor.id(),
                ..item_input(
                    board.board.id,
                    Some(open_child.status_id),
                    "duplicate of parent",
                    Position::Bottom,
                    Some(task_id(p.id)?),
                    None,
                )?
            },
            None,
        )
        .await?
        .value
        .item;
    counters(store.as_ref(), p.id, 1, 1).await?;
    let marked = store
        .mark_duplicate(
            &ctx,
            owned_child.id,
            p.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    counters(store.as_ref(), p.id, 1, 0).await?;
    counter_event(&marked.events, p.id, 1, 0)?;
    assert_eq!(
        serde_json::to_value(&marked.value.canonical)
            .map_err(|e| StoreError::Internal(e.to_string()))?["open_child_count"],
        0
    );
    Ok(())
}

/// A status delete that opens items writes the counters of each item's
/// project and then its parent, then the item's move, in column order.
pub(super) async fn status_delete_counter_events(store: &Arc<dyn Store>) -> CaseResult {
    let board = make_board(store, "delete-counters", 700).await?;
    let ctx = context(store.as_ref(), 701).await?;
    let closed = status_input("Closed", StatusCategory::Done)?;
    let closed = store
        .create_status(&ctx, board.board.id, ItemKind::Task, closed, None)
        .await?
        .value
        .id;
    let parent = make_item(store, board.board.id, None, "parent", 702)
        .await?
        .item
        .id;
    let mut project = item_input(
        board.board.id,
        None,
        "project",
        Position::Bottom,
        None,
        None,
    )?;
    project.kind = ItemKind::Project;
    let project = store.create_item(&ctx, project, None).await?.value.item.id;
    let ItemId::Project(project_id) = project else {
        return Err(StoreError::Internal("project fixture expected".into()));
    };
    let mut children = Vec::new();
    for title in ["first", "second"] {
        let parent = Some(task_id(parent)?);
        let mut input = item_input(
            board.board.id,
            Some(closed),
            title,
            Position::Bottom,
            parent,
            None,
        )?;
        input.project = Some(project_id);
        children.push(store.create_item(&ctx, input, None).await?.value.item.id);
    }
    let deleted = store
        .delete_status(&ctx, closed, Some(board.task_statuses[0].id))
        .await?;
    let seen: Vec<_> = deleted
        .events
        .iter()
        .map(|event| {
            let open = match &event.body {
                EventBody::ItemCounters {
                    open_child_count,
                    open_task_count,
                    ..
                } => open_child_count.or(*open_task_count),
                _ => None,
            };
            (event.body.kind(), event.item, open)
        })
        .collect();
    let counters = EventKind::ItemCounters;
    let expected = [
        (counters, Some(project), Some(1)),
        (counters, Some(parent), Some(1)),
        (EventKind::ItemMoved, Some(children[0]), None),
        (counters, Some(project), Some(2)),
        (counters, Some(parent), Some(2)),
        (EventKind::ItemMoved, Some(children[1]), None),
        (EventKind::StatusDeleted, None, None),
    ];
    assert_eq!(seen, expected);
    counters_after(store.as_ref(), parent, project).await?;
    let bound = std::time::Duration::from_secs(12);
    tokio::time::timeout(bound, parent_move_cards(store))
        .await
        .map_err(|_| StoreError::Internal("parent move cards timed out".into()))?
}

/// The events of a status delete as kind, item and the open-child count:
/// that of a counters event, and that of the card of `parent`'s move.
fn open_trace(
    events: &[Arc<Event>],
    parent: ItemId,
) -> Vec<(EventKind, Option<ItemId>, Option<u64>)> {
    let open = |body: &EventBody| match body {
        EventBody::ItemCounters {
            open_child_count, ..
        } => *open_child_count,
        EventBody::ItemMoved { item, .. } if item.id == parent => item.open_child_count,
        _ => None,
    };
    let trace = events
        .iter()
        .map(|e| (e.body.kind(), e.item, open(&e.body)));
    trace.collect()
}

/// A deleted status that holds a parent with its children: the parent's
/// move card shows the open-child count reached at that point in column
/// order, and the stored count is the final one.
async fn parent_move_cards(store: &Arc<dyn Store>) -> CaseResult {
    let board = make_board(store, "delete-parent-cards", 710).await?;
    let ctx = context(store.as_ref(), 711).await?;
    let closed = status_input("Closed", StatusCategory::Done)?;
    let closed = store
        .create_status(&ctx, board.board.id, ItemKind::Task, closed, None)
        .await?
        .value
        .id;
    let staging = status_input("Staging", StatusCategory::Backlog)?;
    let staging = store
        .create_status(&ctx, board.board.id, ItemKind::Task, staging, None)
        .await?
        .value
        .id;
    let finished = status_input("Finished", StatusCategory::Done)?;
    let finished = store
        .create_status(&ctx, board.board.id, ItemKind::Task, finished, None)
        .await?
        .value
        .id;
    let open = board.task_statuses[0].id;
    let (write, id) = (&ctx, board.board.id);
    let create = |status, title, position, parent| async move {
        let input = item_input(id, Some(status), title, position, parent, None)?;
        CaseResult::Ok(store.create_item(write, input, None).await?.value.item.id)
    };
    let (moved, counters) = (EventKind::ItemMoved, EventKind::ItemCounters);

    // Opening: the parent comes first, so its card shows 0, then 1 and 2 follow.
    let parent = create(closed, "reopened", Position::Bottom, None).await?;
    let mut kids = Vec::new();
    for title in ["first", "second"] {
        let parent = Some(task_id(parent)?);
        kids.push(create(closed, title, Position::Bottom, parent).await?);
    }
    let deleted = store.delete_status(&ctx, closed, Some(open)).await?;
    let expected = [
        (moved, Some(parent), Some(0)),
        (counters, Some(parent), Some(1)),
        (moved, Some(kids[0]), None),
        (counters, Some(parent), Some(2)),
        (moved, Some(kids[1]), None),
        (EventKind::StatusDeleted, None, None),
    ];
    assert_eq!(open_trace(&deleted.events, parent), expected);
    assert_eq!(
        store.get_item(parent).await?.value.card.open_child_count,
        Some(2)
    );

    // Closing: the parent sits between its children, so its card shows 1.
    let parent = create(staging, "closing", Position::Bottom, None).await?;
    let mut kids = Vec::new();
    for (title, position) in [("third", Position::Top), ("fourth", Position::Bottom)] {
        let parent = Some(task_id(parent)?);
        kids.push(create(staging, title, position, parent).await?);
    }
    let deleted = store.delete_status(&ctx, staging, Some(finished)).await?;
    let expected = [
        (counters, Some(parent), Some(1)),
        (moved, Some(kids[0]), None),
        (moved, Some(parent), Some(1)),
        (counters, Some(parent), Some(0)),
        (moved, Some(kids[1]), None),
        (EventKind::StatusDeleted, None, None),
    ];
    assert_eq!(open_trace(&deleted.events, parent), expected);
    assert_eq!(
        store.get_item(parent).await?.value.card.open_child_count,
        Some(0)
    );
    Ok(())
}

async fn counters_after(store: &dyn Store, parent: ItemId, project: ItemId) -> CaseResult {
    let parent = store.get_item(parent).await?.value.card;
    let project = store.get_item(project).await?.value.card;
    assert_eq!(parent.open_child_count, Some(2));
    assert_eq!(project.open_task_count, Some(2));
    Ok(())
}
