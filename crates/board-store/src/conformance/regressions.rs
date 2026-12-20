use std::sync::Arc;

use board_core::{
    EventBody, EventKind, ItemId, PageRequest, StatusCategory,
    input::{MoveTo, Position, Precondition},
};

use super::{CaseResult, context, item_input, item_query, make_board, make_item, status_input};
use crate::{Store, StoreError};

/// Checks a move that forces re-spacing and produces the item's pre-spacing rank.
pub async fn move_rerank_old_rank_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "move-rerank-collision", 1).await?;
    let status = board.task_statuses[0].id;
    let lower = make_item(&store, board.board.id, Some(status), "lower", 2)
        .await?
        .item;
    let upper = make_item(&store, board.board.id, Some(status), "upper", 3)
        .await?
        .item;
    let moving = store
        .create_item(
            &context(store.as_ref(), 4).await?,
            item_input(
                board.board.id,
                Some(status),
                "moving",
                Position::After(lower.id),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    assert_eq!(moving.rank.as_str(), "a0V");
    let mut gap_ids = Vec::with_capacity(371);
    for index in 0..371 {
        let inserted = store
            .create_item(
                &context(store.as_ref(), 5 + i64::from(index)).await?,
                item_input(
                    board.board.id,
                    Some(status),
                    &format!("gap-{index}"),
                    Position::After(lower.id),
                    None,
                    None,
                )?,
                None,
            )
            .await?;
        assert!(
            inserted
                .events
                .iter()
                .all(|event| event.body.kind() != EventKind::ColumnReranked),
            "setup must leave re-spacing to the move"
        );
        gap_ids.push(inserted.value.item.id);
    }
    let moved = store
        .move_item(
            &context(store.as_ref(), 1000).await?,
            moving.id,
            MoveTo {
                status,
                position: Position::After(lower.id),
            },
            None,
            Precondition {
                if_version: Some(moving.version),
                if_status: Some(status),
                if_owner: None,
            },
        )
        .await?;
    assert!(moved.events.iter().any(
        |event| matches!(&event.body,EventBody::ColumnReranked {status_id} if *status_id==status)
    ));
    assert_eq!(
        moved.value.rank, moving.rank,
        "requested rank deliberately collides with the stale pre-spacing rank"
    );
    let persisted = store.get_item(moving.id).await?.value.card;
    assert_eq!(
        persisted, moved.value.item,
        "the returned move must be persisted after re-spacing"
    );
    assert_eq!(persisted.version, moving.version + 1);
    assert_eq!(
        persisted.updated_at,
        context(store.as_ref(), 1000).await?.now
    );
    assert!(
        matches!(moved.events.last().map(|event|&event.body),Some(EventBody::ItemMoved {item,from_status,..}) if item==&persisted && *from_status==status)
    );
    let history = store.item_history(moving.id, PageRequest::first()).await?;
    assert!(
        matches!(history.items.last().map(|event|&event.body),Some(EventBody::ItemMoved {item,..}) if item==&persisted)
    );
    let page = store
        .list_items(
            item_query(board.board.id, Some(status)),
            PageRequest {
                limit: 500,
                after: None,
            },
        )
        .await?;
    let mut expected = vec![lower.id, moving.id];
    expected.extend(gap_ids.into_iter().rev());
    expected.push(upper.id);
    assert_eq!(
        page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        expected
    );
    Ok(())
}

enum Renumber {
    Reorder,
    Insert,
    DeleteEmpty,
}

/// Checks column and unfiltered page continuation across status renumbering,
/// including board-generated tokens and rejection of a deleted anchor status.
pub async fn item_page_status_anchor_contract(store: Arc<dyn Store>) -> CaseResult {
    for filtered in [true, false] {
        for (name, change) in [
            ("reorder", Renumber::Reorder),
            ("insert", Renumber::Insert),
            ("delete", Renumber::DeleteEmpty),
        ] {
            let board = make_board(&store, &format!("token-{name}-{filtered}"), 1).await?;
            let empty = board.task_statuses[0].id;
            let queued = board.task_statuses[1].id;
            let active = board.task_statuses[2].id;
            let review = board.task_statuses[3].id;
            let mut expected = Vec::<ItemId>::new();
            for index in 0..4 {
                expected.push(
                    make_item(
                        &store,
                        board.board.id,
                        Some(queued),
                        &format!("queued-{index}"),
                        2,
                    )
                    .await?
                    .item
                    .id,
                );
            }
            let mut active_ids = Vec::new();
            for index in 0..3 {
                let item = make_item(
                    &store,
                    board.board.id,
                    Some(active),
                    &format!("active-{index}"),
                    3,
                )
                .await?
                .item;
                active_ids.push(item.id);
                if !filtered {
                    expected.push(item.id);
                }
            }
            let mut review_ids = Vec::new();
            for index in 0..2 {
                let item = make_item(
                    &store,
                    board.board.id,
                    Some(review),
                    &format!("review-{index}"),
                    3,
                )
                .await?
                .item;
                review_ids.push(item.id);
                if !filtered {
                    expected.push(item.id);
                }
            }
            let query = item_query(board.board.id, filtered.then_some(queued));
            let first = store
                .list_items(
                    query.clone(),
                    PageRequest {
                        limit: 2,
                        after: None,
                    },
                )
                .await?;
            let mut after = first.next;
            if filtered {
                let board = store
                    .get_board_view(board.board.id, board_core::ItemKind::Task, 2, None)
                    .await?;
                let column = board
                    .columns
                    .iter()
                    .find(|column| column.status.id == queued)
                    .ok_or_else(|| StoreError::Internal("board omitted anchor column".into()))?;
                assert_eq!(column.items, first.items);
                assert_eq!(column.next, after);
                after = column.next.clone();
            }
            assert!(after.is_some());
            match change {
                Renumber::Reorder => {
                    let mut statuses = board
                        .task_statuses
                        .iter()
                        .map(|status| status.id)
                        .collect::<Vec<_>>();
                    statuses.swap(0, 1);
                    statuses.swap(2, 3);
                    if !filtered {
                        expected.truncate(4);
                        expected.extend(review_ids);
                        expected.extend(active_ids);
                    }
                    store
                        .reorder_statuses(
                            &context(store.as_ref(), 4).await?,
                            board.board.id,
                            board_core::ItemKind::Task,
                            statuses,
                        )
                        .await?;
                }
                Renumber::Insert => {
                    store
                        .create_status(
                            &context(store.as_ref(), 4).await?,
                            board.board.id,
                            board_core::ItemKind::Task,
                            status_input("Inserted", StatusCategory::Backlog)?,
                            Some(empty),
                        )
                        .await?;
                }
                Renumber::DeleteEmpty => {
                    store
                        .delete_status(&context(store.as_ref(), 4).await?, empty, None)
                        .await?;
                }
            }
            let mut observed = first
                .items
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>();
            while after.is_some() {
                let page = store
                    .list_items(query.clone(), PageRequest { limit: 2, after })
                    .await?;
                observed.extend(page.items.into_iter().map(|item| item.id));
                after = page.next;
                assert!(
                    observed.len() <= expected.len(),
                    "continuation must not repeat earlier pages"
                );
            }
            assert_eq!(
                observed, expected,
                "status renumbering must neither repeat nor skip items: {name}, filtered={filtered}"
            );
        }
    }
    let board = make_board(&store, "token-deleted-anchor", 10).await?;
    let anchor = board.task_statuses[1].id;
    for index in 0..3 {
        make_item(
            &store,
            board.board.id,
            Some(anchor),
            &format!("deleted-{index}"),
            11,
        )
        .await?;
    }
    let first = store
        .list_items(
            item_query(board.board.id, Some(anchor)),
            PageRequest {
                limit: 1,
                after: None,
            },
        )
        .await?;
    assert!(first.next.is_some());
    store
        .delete_status(
            &context(store.as_ref(), 12).await?,
            anchor,
            Some(board.task_statuses[2].id),
        )
        .await?;
    for status in [None, Some(anchor)] {
        let result = store
            .list_items(
                item_query(board.board.id, status),
                PageRequest {
                    limit: 1,
                    after: first.next.clone(),
                },
            )
            .await;
        assert!(
            matches!(result,Err(StoreError::Invalid(message)) if message=="page token refers to a deleted status; re-read the board")
        );
    }
    Ok(())
}
