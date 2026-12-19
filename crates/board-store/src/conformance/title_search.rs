use std::sync::Arc;

use board_core::{
    BoardId, ItemCard, ItemId, ItemKind, ItemSort, PageRequest, PageToken, StatusCategory,
    TitleQuery, input::Position,
};

use super::{CaseResult, context, item_input, make_board, owner};
use crate::{FindItemsQuery, ItemSearch, Store, StoreError};

fn title_query(
    text: &str,
    kind: Option<ItemKind>,
    prefer: Option<BoardId>,
) -> CaseResult<FindItemsQuery> {
    let mut query = FindItemsQuery::from_search(ItemSearch {
        title: Some(TitleQuery::parse(text)?),
        ..ItemSearch::default()
    });
    query.kind = kind;
    query.prefer_board = prefer;
    Ok(query)
}

/// Reads every page of `query` with `limit`, returning the cards in order.
async fn read_all(
    store: &Arc<dyn Store>,
    query: &FindItemsQuery,
    limit: u32,
) -> CaseResult<Vec<ItemCard>> {
    let mut cards = Vec::new();
    let mut after: Option<PageToken> = None;
    for _ in 0..100 {
        let page = store
            .find_items(query.clone(), PageRequest { limit, after })
            .await?;
        cards.extend(page.items);
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(cards),
        }
    }
    Err(StoreError::Internal(
        "find_items never ended: a token repeats a page".into(),
    ))
}

fn ids(cards: &[ItemCard]) -> Vec<ItemId> {
    cards.iter().map(|card| card.id).collect()
}

/// The documented order of a title search: `(board, number)`, or the
/// preferred board's matches first.
fn ordered(mut cards: Vec<ItemCard>, prefer: Option<BoardId>) -> Vec<ItemId> {
    cards.sort_by_key(|card| {
        (
            prefer.is_some_and(|board| board != card.board_id),
            card.board_id,
            card.number,
        )
    });
    ids(&cards)
}

/// Checks `find_items { title }`: case-insensitive substring and prefix
/// matching (Unicode included), the kind filter, combining with other
/// criteria, the preferred board first, paging, long titles and the
/// criterion's bounds.
pub async fn title_search_contract(store: Arc<dyn Store>) -> CaseResult {
    let first = make_board(&store, "title-a", 1).await?;
    let second = make_board(&store, "title-b", 2).await?;
    // A third board, so some preferred board has boards both before and after it.
    let third = make_board(&store, "title-c", 3).await?;
    let owner_id = owner(store.as_ref(), "title-owner").await?;
    let queued = |board: &crate::BoardWithStatuses| {
        board
            .task_statuses
            .iter()
            .find(|status| status.category == StatusCategory::Queued)
            .map(|status| status.id)
    };
    let long_title = format!("{}needle at the end", "x".repeat(283));
    assert_eq!(
        long_title.chars().count(),
        board_core::limits::MAX_TITLE_LEN
    );
    let mut created = Vec::new();
    for (index, (board, title, kind, in_queued, owned)) in [
        (&first, "Fix login bug", ItemKind::Task, true, false),
        (&first, "LOGIN page redesign", ItemKind::Task, false, true),
        (&first, "Écrire la doc ÉTÉ", ItemKind::Task, false, false),
        (&first, "Unrelated chore", ItemKind::Task, false, false),
        (&first, "Login project", ItemKind::Project, false, true),
        (&second, "login audit", ItemKind::Task, true, true),
        (&second, "Logout flow", ItemKind::Task, true, false),
        (&second, "Pre-login checks", ItemKind::Task, false, false),
        (&second, long_title.as_str(), ItemKind::Task, false, false),
        (&third, "Third board login", ItemKind::Task, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut input = item_input(
            board.board.id,
            if in_queued { queued(board) } else { None },
            title,
            Position::default(),
            None,
            None,
        )?;
        input.kind = kind;
        if kind == ItemKind::Project {
            input.status = None;
        }
        if owned {
            input.owner = Some(owner_id);
        }
        let card = store
            .create_item(
                &context(store.as_ref(), 10 + i64::try_from(index).unwrap_or(0)).await?,
                input,
                None,
            )
            .await?
            .value
            .item;
        created.push(card);
    }
    let matching = |predicate: &dyn Fn(&ItemCard) -> bool| -> Vec<ItemCard> {
        created
            .iter()
            .filter(|card| predicate(card))
            .cloned()
            .collect()
    };
    let has = |card: &ItemCard, text: &str| card.title.as_str().to_lowercase().contains(text);

    // Case-insensitive substring: every kind, in (board, number) order.
    let login = read_all(&store, &title_query("LoGiN", None, None)?, 50).await?;
    assert_eq!(ids(&login), ordered(matching(&|c| has(c, "login")), None));
    assert_eq!(
        login.len(),
        6,
        "Fix login, LOGIN page, Login project, login audit, Pre-login"
    );
    for card in &login {
        assert!(
            card.status_category.is_some(),
            "cards carry their status category"
        );
    }
    // The kind filter keeps tasks.
    let tasks = read_all(
        &store,
        &title_query("login", Some(ItemKind::Task), None)?,
        50,
    )
    .await?;
    assert_eq!(
        ids(&tasks),
        ordered(
            matching(&|c| c.kind == ItemKind::Task && has(c, "login")),
            None
        )
    );
    // A prefix, a middle substring and Unicode case folding.
    assert_eq!(
        ids(&read_all(&store, &title_query("fix l", None, None)?, 50).await?),
        ordered(matching(&|c| c.title.as_str() == "Fix login bug"), None)
    );
    assert_eq!(
        ids(&read_all(&store, &title_query("page RED", None, None)?, 50).await?),
        ordered(
            matching(&|c| c.title.as_str() == "LOGIN page redesign"),
            None
        )
    );
    assert_eq!(
        ids(&read_all(&store, &title_query("été", None, None)?, 50).await?),
        ordered(matching(&|c| c.title.as_str() == "Écrire la doc ÉTÉ"), None)
    );
    assert_eq!(
        read_all(&store, &title_query("no such title", None, None)?, 50)
            .await?
            .len(),
        0
    );

    // Combined with other criteria, every one holds.
    let mut queued_login = title_query("log", None, None)?;
    queued_login.search.category = Some(StatusCategory::Queued);
    assert_eq!(
        ids(&read_all(&store, &queued_login, 50).await?),
        ordered(
            matching(&|c| has(c, "log") && queued(&first) == Some(c.status_id)
                || has(c, "log") && queued(&second) == Some(c.status_id)),
            None
        )
    );
    // An owner state is a filter on a title search: owned projects match, and
    // the kind filter narrows them as it does any other criterion.
    let mut active_login = title_query("login", None, None)?;
    active_login.owner_state = Some(board_core::AgentState::Active);
    assert_eq!(
        ids(&read_all(&store, &active_login, 50).await?),
        ordered(matching(&|c| has(c, "login") && c.owner.is_some()), None)
    );
    active_login.kind = Some(ItemKind::Project);
    assert_eq!(
        ids(&read_all(&store, &active_login, 50).await?),
        ordered(
            matching(&|c| c.kind == ItemKind::Project && has(c, "login") && c.owner.is_some()),
            None
        )
    );
    assert_eq!(read_all(&store, &active_login, 50).await?.len(), 1);
    // A selective kind or owner state with no other criterion is checked on
    // each row read. A page can be short, and the walk to the end gives the
    // same cards at every page size and preferred board.
    let expected_tasks = ordered(
        matching(&|c| c.kind == ItemKind::Task && has(c, "login")),
        None,
    );
    for limit in [1, 2, 50] {
        assert_eq!(
            ids(&read_all(
                &store,
                &title_query("login", Some(ItemKind::Task), None)?,
                limit
            )
            .await?),
            expected_tasks,
            "kind task, limit {limit}"
        );
    }
    for prefer in [
        None,
        Some(first.board.id),
        Some(second.board.id),
        Some(third.board.id),
    ] {
        active_login.prefer_board = prefer;
        let expected = ordered(
            matching(&|c| c.kind == ItemKind::Project && has(c, "login") && c.owner.is_some()),
            prefer,
        );
        assert_eq!(expected.len(), 1);
        for limit in [1, 3, 50] {
            assert_eq!(
                ids(&read_all(&store, &active_login, limit).await?),
                expected,
                "owned project, {prefer:?}, limit {limit}"
            );
        }
    }
    active_login.prefer_board = None;
    let mut owned_login = title_query("login", None, None)?;
    owned_login.search.owner = Some(owner_id);
    assert_eq!(
        ids(&read_all(&store, &owned_login, 50).await?),
        ordered(
            matching(&|c| has(c, "login") && c.owner.as_ref().map(|o| o.id) == Some(owner_id)),
            None
        )
    );

    // The preferred board's matches come first; pages of one keep every order.
    for prefer in [
        None,
        Some(first.board.id),
        Some(second.board.id),
        Some(third.board.id),
    ] {
        let query = title_query("login", None, prefer)?;
        let expected = ordered(matching(&|c| has(c, "login")), prefer);
        assert_eq!(
            ids(&read_all(&store, &query, 50).await?),
            expected,
            "{prefer:?}"
        );
        for limit in [1, 2, 4] {
            assert_eq!(
                ids(&read_all(&store, &query, limit).await?),
                expected,
                "{prefer:?} limit {limit}"
            );
        }
    }
    let preferred = read_all(
        &store,
        &title_query("login", None, Some(second.board.id))?,
        50,
    )
    .await?;
    assert_eq!(
        preferred.first().map(|card| card.board_id),
        Some(second.board.id)
    );

    // A long title matches at its end, and a 256-character criterion is accepted.
    assert_eq!(
        ids(&read_all(&store, &title_query("NEEDLE AT THE END", None, None)?, 50).await?),
        ordered(matching(&|c| c.title.as_str() == long_title), None)
    );
    let longest = format!("{}needle at the", "x".repeat(243));
    assert_eq!(
        longest.chars().count(),
        board_core::limits::MAX_TITLE_QUERY_CHARS
    );
    assert_eq!(
        read_all(&store, &title_query(&longest, None, None)?, 50)
            .await?
            .len(),
        1
    );

    // Bounds: a longer or blank criterion is refused before any store, the
    // preferred board needs the rank sort, and the unknown kind is refused.
    assert!(TitleQuery::parse(&format!("{longest}x")).is_err());
    assert!(TitleQuery::parse("   ").is_err());
    assert!(TitleQuery::parse("").is_err());
    let mut by_activity = title_query("login", None, Some(first.board.id))?;
    by_activity.sort = ItemSort::Activity;
    assert!(matches!(
        store.find_items(by_activity, PageRequest::first()).await,
        Err(StoreError::Invalid(_))
    ));
    let unknown_kind = title_query("login", Some(ItemKind::Unknown), None)?;
    assert!(matches!(
        store.find_items(unknown_kind, PageRequest::first()).await,
        Err(StoreError::Invalid(_))
    ));
    // A title orders by board and number: activity order is refused (its
    // keyset is no index range, so a deep page would re-read what it skipped).
    let mut activity = title_query("login", None, None)?;
    activity.sort = ItemSort::Activity;
    assert!(matches!(
        store.find_items(activity, PageRequest::first()).await,
        Err(StoreError::Invalid(_))
    ));
    Ok(())
}
