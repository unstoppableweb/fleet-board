use std::{cmp::Reverse, collections::HashSet, sync::Arc};

use board_core::{
    BoardId, ItemCard, ItemId, PageRequest, PageToken, Priority, StatusCategory,
    input::{ItemPatch, MoveTo, Position, Precondition},
};

use super::{CaseResult, board_input, context, item_input, item_query, status_input};
use crate::{BoardWithStatuses, Store, StoreError, UnifiedColumnQuery};

/// A unified column's documented sort key, built from the boards and cards
/// independently of the backend's query.
type Key = (Reverse<i64>, String, BoardId, i64, String, String, String);

fn key(boards: &[BoardWithStatuses], card: &ItemCard) -> CaseResult<Key> {
    let board = boards
        .iter()
        .find(|board| board.board.id == card.board_id)
        .ok_or_else(|| StoreError::Internal("card of an unknown board".into()))?;
    let status = board
        .task_statuses
        .iter()
        .find(|status| status.id == card.status_id)
        .ok_or_else(|| StoreError::Internal("card in an unknown status".into()))?;
    Ok((
        Reverse(card.priority.level()),
        board.board.slug.as_str().to_owned(),
        board.board.id,
        i64::from(status.position),
        status.id.to_string(),
        card.rank.as_str().to_owned(),
        card.id.to_string(),
    ))
}

/// Every task of `category` on `boards`, in the documented order.
async fn model(
    store: &Arc<dyn Store>,
    boards: &[BoardWithStatuses],
    category: StatusCategory,
) -> CaseResult<Vec<ItemId>> {
    let mut cards = Vec::new();
    for board in boards {
        for status in board
            .task_statuses
            .iter()
            .filter(|status| status.category == category)
        {
            let page = store
                .list_items(
                    item_query(board.board.id, Some(status.id)),
                    PageRequest {
                        limit: 500,
                        after: None,
                    },
                )
                .await?;
            for card in page.items {
                cards.push((key(boards, &card)?, card.id));
            }
        }
    }
    cards.sort();
    Ok(cards.into_iter().map(|(_, id)| id).collect())
}

/// Reads the whole column in pages of `limit`, returning the ids in order.
async fn read_all(
    store: &Arc<dyn Store>,
    query: &UnifiedColumnQuery,
    limit: u32,
) -> CaseResult<Vec<ItemId>> {
    let mut ids = Vec::new();
    let mut after = None;
    for _ in 0..200 {
        let page = store
            .unified_column(query.clone(), PageRequest { limit, after })
            .await?;
        assert!(page.items.len() <= usize::try_from(limit).unwrap_or(usize::MAX));
        for card in &page.items {
            assert_eq!(card.status_category, Some(query.category));
            assert_eq!(card.kind, board_core::ItemKind::Task);
        }
        ids.extend(page.items.iter().map(|card| card.id));
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(ids),
        }
    }
    Err(StoreError::Internal(
        "the column never ended: a token repeats a page".into(),
    ))
}

async fn task(
    store: &Arc<dyn Store>,
    board: &BoardWithStatuses,
    status: usize,
    title: &str,
    priority: Priority,
    now: i64,
) -> CaseResult<ItemCard> {
    let mut input = item_input(
        board.board.id,
        Some(board.task_statuses[status].id),
        title,
        Position::default(),
        None,
        None,
    )?;
    input.priority = priority;
    Ok(store
        .create_item(&context(store.as_ref(), now).await?, input, None)
        .await?
        .value
        .item)
}

/// Checks `unified_column`: the cross-board order (priority, board slug,
/// status position, rank), paging that neither repeats nor skips a card that
/// did not move while others move between pages, the board filter, and the
/// request bounds.
pub async fn unified_column_contract(store: Arc<dyn Store>) -> CaseResult {
    // Two active statuses per board, so status position orders within a
    // board; created in reverse slug order, so creation order is not the order.
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Todo", StatusCategory::Queued)?,
            status_input("Doing", StatusCategory::Active)?,
            status_input("Testing", StatusCategory::Active)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let mut boards = Vec::new();
    for slug in ["uni-zeta", "uni-alpha", "uni-mid"] {
        boards.push(
            store
                .create_board(
                    &context(store.as_ref(), 1).await?,
                    board_input(slug, statuses()?)?,
                )
                .await?
                .value,
        );
    }
    let priorities = [
        Priority::None,
        Priority::Urgent,
        Priority::Low,
        Priority::High,
        Priority::Medium,
    ];
    let mut now = 10;
    for (b, board) in boards.iter().enumerate() {
        for n in 0..10 {
            now += 1;
            let status = if n % 3 == 0 { 2 } else { 1 };
            let priority = priorities[(n + b) % priorities.len()];
            task(&store, board, status, &format!("t-{b}-{n}"), priority, now).await?;
        }
        // Other categories stay out of the active column.
        task(
            &store,
            board,
            0,
            &format!("queued-{b}"),
            Priority::Urgent,
            now,
        )
        .await?;
        task(
            &store,
            board,
            3,
            &format!("done-{b}"),
            Priority::Urgent,
            now,
        )
        .await?;
    }
    // A project in a project status of the same category is not a task.
    let project_status = boards[0]
        .project_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Active)
        .map(|status| status.id);
    if let Some(project_status) = project_status {
        let mut input = item_input(
            boards[0].board.id,
            Some(project_status),
            "a project",
            Position::default(),
            None,
            None,
        )?;
        input.kind = board_core::ItemKind::Project;
        store
            .create_item(&context(store.as_ref(), now).await?, input, None)
            .await?;
    }

    let all = UnifiedColumnQuery {
        category: StatusCategory::Active,
        boards: Vec::new(),
    };
    let expected = model(&store, &boards, StatusCategory::Active).await?;
    assert_eq!(expected.len(), 30);
    // One page, then pages of every size from 1: the same order.
    assert_eq!(read_all(&store, &all, 200).await?, expected);
    for limit in [1, 2, 3, 7, 29, 30, 31] {
        assert_eq!(
            read_all(&store, &all, limit).await?,
            expected,
            "limit {limit}"
        );
    }
    // The order really is priority first, then board slug.
    let first = store
        .unified_column(
            all.clone(),
            PageRequest {
                limit: 30,
                after: None,
            },
        )
        .await?;
    let levels: Vec<i64> = first
        .items
        .iter()
        .map(|card| card.priority.level())
        .collect();
    assert!(
        levels.windows(2).all(|pair| pair[0] >= pair[1]),
        "{levels:?}"
    );
    let urgent: Vec<&str> = first
        .items
        .iter()
        .filter(|card| card.priority == Priority::Urgent)
        .map(|card| {
            boards
                .iter()
                .find(|board| board.board.id == card.board_id)
                .map_or("", |board| board.board.slug.as_str())
        })
        .collect();
    assert!(
        urgent.windows(2).all(|pair| pair[0] <= pair[1]),
        "{urgent:?}"
    );
    assert_eq!(first.next, None);
    // Every category's columns hold every task exactly once, and no project.
    let mut seen = HashSet::new();
    for category in [
        StatusCategory::Backlog,
        StatusCategory::Queued,
        StatusCategory::Active,
        StatusCategory::Review,
        StatusCategory::Blocked,
        StatusCategory::Done,
    ] {
        let query = UnifiedColumnQuery {
            category,
            boards: Vec::new(),
        };
        let ids = read_all(&store, &query, 4).await?;
        assert_eq!(ids, model(&store, &boards, category).await?, "{category:?}");
        for id in ids {
            assert!(seen.insert(id), "a task in two columns");
        }
    }
    assert_eq!(seen.len(), 36);

    // Paging while cards move between pages: a card that did not change is
    // listed exactly once, and in order; a changed card at most once per
    // position it held.
    let mut after: Option<PageToken> = None;
    let mut listed = Vec::new();
    let mut changed = HashSet::new();
    let mut round = 0;
    loop {
        assert!(round < 50, "the column never ended while cards moved");
        let page = store
            .unified_column(
                all.clone(),
                PageRequest {
                    limit: 4,
                    after: after.take(),
                },
            )
            .await?;
        listed.extend(page.items.iter().map(|card| card.id));
        let Some(next) = page.next else { break };
        after = Some(next);
        round += 1;
        let now = 1_000 + round * 10;
        let current = model(&store, &boards, StatusCategory::Active).await?;
        let ahead: Vec<ItemId> = current
            .iter()
            .filter(|id| !listed.contains(id) && !changed.contains(*id))
            .copied()
            .collect();
        // Raise a card not yet listed above the token (it is skipped: it moved).
        if let Some(&id) = ahead.last() {
            let card = store.get_item(id).await?.value.card;
            store
                .update_item(
                    &context(store.as_ref(), now).await?,
                    id,
                    ItemPatch {
                        priority: Some(Priority::Urgent),
                        ..ItemPatch::default()
                    },
                    Precondition::default(),
                )
                .await?;
            changed.insert(card.id);
        }
        // Drop a listed card below the token (it may be listed again: it moved).
        if let Some(&id) = listed.iter().find(|id| !changed.contains(*id)) {
            store
                .update_item(
                    &context(store.as_ref(), now + 1).await?,
                    id,
                    ItemPatch {
                        priority: Some(Priority::None),
                        ..ItemPatch::default()
                    },
                    Precondition::default(),
                )
                .await?;
            changed.insert(id);
        }
        // Move a card to the other active status, and one out of the category.
        if let Some(&id) = ahead.first() {
            let card = store.get_item(id).await?.value.card;
            let board = boards
                .iter()
                .find(|board| board.board.id == card.board_id)
                .ok_or_else(|| StoreError::Internal("unknown board".into()))?;
            let other = if card.status_id == board.task_statuses[1].id {
                2
            } else {
                3
            };
            store
                .move_item(
                    &context(store.as_ref(), now + 2).await?,
                    id,
                    MoveTo {
                        status: board.task_statuses[other].id,
                        position: Position::default(),
                    },
                    None,
                    Precondition::default(),
                )
                .await?;
            changed.insert(id);
        }
        // A new card anywhere is a change too.
        let created = task(
            &store,
            &boards[1],
            1,
            &format!("new-{round}"),
            Priority::High,
            now + 3,
        )
        .await?;
        changed.insert(created.id);
    }
    assert!(round >= 3, "the column spans several pages");
    let unchanged: Vec<ItemId> = expected
        .iter()
        .filter(|id| !changed.contains(*id))
        .copied()
        .collect();
    let listed_unchanged: Vec<ItemId> = listed
        .iter()
        .filter(|id| !changed.contains(*id))
        .copied()
        .collect();
    assert_eq!(
        listed_unchanged, unchanged,
        "unchanged cards: once each, in order"
    );
    let mut once = HashSet::new();
    assert!(
        listed
            .iter()
            .all(|id| once.insert(*id) || changed.contains(id))
    );

    // The board filter: only the named boards, in the same order; duplicates
    // name a board once.
    let chosen = [boards[0].clone(), boards[2].clone()];
    let filtered = UnifiedColumnQuery {
        category: StatusCategory::Active,
        boards: vec![boards[2].board.id, boards[0].board.id, boards[2].board.id],
    };
    let expected = model(&store, &chosen, StatusCategory::Active).await?;
    assert_eq!(read_all(&store, &filtered, 200).await?, expected);
    assert_eq!(read_all(&store, &filtered, 3).await?, expected);
    assert!(
        expected.len() > 10,
        "both boards' active cards, less any moved out"
    );

    // Bounds: an unknown board, the unknown category, page sizes and tokens.
    let missing = UnifiedColumnQuery {
        category: StatusCategory::Active,
        boards: vec![BoardId::new()],
    };
    assert!(matches!(
        store
            .unified_column(
                missing,
                PageRequest {
                    limit: 10,
                    after: None
                }
            )
            .await,
        Err(StoreError::NotFound { .. })
    ));
    let unknown = UnifiedColumnQuery {
        category: StatusCategory::Unknown,
        boards: Vec::new(),
    };
    assert!(matches!(
        store
            .unified_column(
                unknown,
                PageRequest {
                    limit: 10,
                    after: None
                }
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    for limit in [0, board_core::limits::MAX_BOARD_PER_STATUS + 1] {
        assert!(matches!(
            store
                .unified_column(all.clone(), PageRequest { limit, after: None })
                .await,
            Err(StoreError::Invalid(_))
        ));
    }
    let too_many = UnifiedColumnQuery {
        category: StatusCategory::Active,
        boards: (0..=board_core::limits::MAX_UNIFIED_BOARDS)
            .map(|_| BoardId::new())
            .collect(),
    };
    assert!(matches!(
        store
            .unified_column(
                too_many,
                PageRequest {
                    limit: 10,
                    after: None
                }
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .unified_column(
                all,
                PageRequest {
                    limit: 10,
                    after: Some(PageToken("not a token".into())),
                },
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    Ok(())
}
