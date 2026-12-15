use super::{context, task_id};
use crate::{EventFilter, Idempotency, Store, StoreError};
use board_core::{
    BoardSlug, CommentBody, CommentKind, Cursor, Description, EventBody, Fingerprint,
    IdempotencyKey, ItemKey, ItemRef, ItemTitle, PageRequest, Priority,
    input::{ClaimItem, ItemPatch, NewBoard, NewItem, Position, Precondition},
};
use std::{collections::HashSet, sync::Arc};

type Result<T = ()> = std::result::Result<T, StoreError>;
fn item(board: board_core::BoardId, title: &str) -> Result<NewItem> {
    Ok(NewItem {
        estimate: None,
        due: None,
        creator_level: Some(board_core::CreatorLevel::None),
        pull_requests: Vec::new(),
        board,
        kind: board_core::ItemKind::Task,
        project: None,
        subscribers: vec![],
        create_missing: true,
        title: ItemTitle::parse(title)?,
        description: Description::empty(),
        status: None,
        position: Position::Bottom,
        owner: None,
        priority: Priority::None,
        labels: vec![],
        links: vec![],
        fields: board_core::ItemFields::new(),
        parent: None,
        key: None,
        dependencies: Vec::new(),
    })
}
async fn create_race_item(
    store: &dyn Store,
    board: board_core::BoardId,
    title: &str,
    now: i64,
) -> Result<board_core::ItemCard> {
    Ok(store
        .create_item(&context(store, now).await?, item(board, title)?, None)
        .await?
        .value
        .item)
}
async fn board(store: &dyn Store, slug: &str) -> Result<board_core::BoardId> {
    Ok(store
        .create_board(
            &context(store, 1).await?,
            NewBoard {
                slug: BoardSlug::parse(slug)?,
                name: slug.into(),
                description: String::new(),
                task_statuses: None,
                project_statuses: None,
                instructions: board_core::Instructions::empty(),
            },
        )
        .await?
        .value
        .board
        .id)
}
#[expect(
    clippy::needless_pass_by_value,
    reason = "Owned join-error adapter is passed directly to map_err."
)]
fn join_error(error: tokio::task::JoinError) -> StoreError {
    StoreError::Internal(error.to_string())
}

/// Checks that concurrent compare-and-set updates have one winner and that
/// concurrent idempotency/item-key retries create only one entity and event.
pub async fn precondition_and_retry_races_contract(store: Arc<dyn Store>) -> Result {
    let board = board(store.as_ref(), "retry-races").await?;
    let item_id = store
        .create_item(
            &context(store.as_ref(), 2).await?,
            item(board, "original")?,
            None,
        )
        .await?
        .value
        .item
        .id;
    let mut jobs = tokio::task::JoinSet::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    for index in 0..16 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .update_item(
                    &context(store.as_ref(), 3).await?,
                    item_id,
                    ItemPatch {
                        title: Some(ItemTitle::parse(&format!("winner-{index}"))?),
                        ..ItemPatch::default()
                    },
                    Precondition {
                        if_version: Some(1),
                        if_status: None,
                        if_owner: None,
                    },
                )
                .await
        });
    }
    let mut winners = 0;
    let mut conflicts = 0;
    while let Some(result) = jobs.join_next().await {
        match result.map_err(join_error)? {
            Ok(result) => {
                winners += 1;
                assert_eq!(result.value.item.version, 2);
                assert_eq!(result.events.len(), 1);
            }
            Err(StoreError::Conflict(board_core::ConflictReason::VersionMismatch {
                current_version: 2,
            })) => conflicts += 1,
            Err(error) => return Err(error),
        }
    }
    assert_eq!((winners, conflicts), (1, 15));
    assert_eq!(
        store
            .item_history(item_id, PageRequest::first())
            .await?
            .items
            .len(),
        2
    );

    let request = item(board, "idempotent")?;
    let mut ctx = context(store.as_ref(), 4).await?;
    ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("concurrent-create")?,
        method: "create_item".into(),
        fingerprint: Fingerprint::from_bytes([7; 32]),
    });
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut retries = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let request = request.clone();
        let ctx = ctx.clone();
        retries.spawn(async move {
            barrier.wait().await;
            store
                .create_item(&ctx, request, None)
                .await
                .map(|r| (r.value.item.id, r.cursor, r.events.len(), r.replayed))
        });
    }
    let mut ids = HashSet::new();
    let mut cursors = HashSet::new();
    let mut fresh = 0;
    let mut event_count = 0;
    while let Some(result) = retries.join_next().await {
        let (id, cursor, events, replayed) = result.map_err(join_error)??;
        ids.insert(id);
        cursors.insert(cursor);
        event_count += events;
        if !replayed {
            fresh += 1;
        }
    }
    assert_eq!(ids.len(), 1);
    assert_eq!(cursors.len(), 1);
    assert_eq!(fresh, 1);
    assert_eq!(event_count, 1);

    let mut request = item(board, "keyed")?;
    request.key = Some(ItemKey::parse("concurrent-key")?);
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut keyed = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let request = request.clone();
        keyed.spawn(async move {
            barrier.wait().await;
            store
                .create_item(
                    &context(store.as_ref(), 5).await?,
                    request,
                    Some(Fingerprint::from_bytes([8; 32])),
                )
                .await
        });
    }
    let mut ids = HashSet::new();
    let mut fresh = 0;
    let mut event_count = 0;
    while let Some(result) = keyed.join_next().await {
        let result = result.map_err(join_error)??;
        ids.insert(result.value.item.id);
        event_count += result.events.len();
        if result.value.created {
            fresh += 1;
            assert!(!result.replayed);
        } else {
            assert!(result.replayed);
        }
    }
    assert_eq!(ids.len(), 1);
    assert_eq!(fresh, 1);
    assert_eq!(event_count, 1);

    // A comment guarded by `if_version`. The item is at
    // version 2. A stale version refuses the comment and writes nothing; the
    // current version and no version add it. A comment does not change the
    // item's version.
    let comment = |version: Option<u64>, text: &'static str| {
        let store = Arc::clone(&store);
        async move {
            store
                .add_comment(
                    &context(store.as_ref(), 6).await?,
                    item_id,
                    CommentBody::parse(text)?,
                    CommentKind::Comment,
                    None,
                    Precondition {
                        if_version: version,
                        ..Precondition::default()
                    },
                )
                .await
        }
    };
    let head = store.head().await?;
    assert!(matches!(
        comment(Some(1), "stale").await,
        Err(StoreError::Conflict(
            board_core::ConflictReason::VersionMismatch { current_version: 2 }
        ))
    ));
    assert_eq!(
        store.head().await?,
        head,
        "a refused comment writes no event"
    );
    let guarded = comment(Some(2), "current").await?;
    assert_ne!(
        guarded.events.len(),
        0,
        "the guarded comment writes its event"
    );
    comment(None, "unguarded").await?;
    let comments = store
        .list_comments(item_id, PageRequest::first())
        .await?
        .items;
    let texts: Vec<&str> = comments.iter().map(|c| c.body.as_str()).collect();
    assert_eq!(texts, ["current", "unguarded"]);
    let card = store.get_item(item_id).await?.value.card;
    assert_eq!((card.version, card.comment_count), (2, 2));

    // Guarded comments race one guarded update: the update wins once. Each
    // comment either commits before it (at version 2) or is refused with
    // the new version 3, and the store keeps exactly the comments it
    // accepted. Each accepted comment committed before the update: its
    // events come before the update's events in the event order.
    let barrier = Arc::new(tokio::sync::Barrier::new(9));
    let mut race = tokio::task::JoinSet::new();
    let seqs = |events: &[Arc<board_core::Event>]| -> Vec<board_core::Seq> {
        events.iter().map(|event| event.seq).collect()
    };
    for _ in 0..8 {
        let barrier = Arc::clone(&barrier);
        let comment = comment(Some(2), "raced");
        race.spawn(async move {
            barrier.wait().await;
            comment.await.map(|written| (false, seqs(&written.events)))
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        race.spawn(async move {
            barrier.wait().await;
            store
                .update_item(
                    &context(store.as_ref(), 7).await?,
                    item_id,
                    ItemPatch {
                        title: Some(ItemTitle::parse("changed under the reply")?),
                        ..ItemPatch::default()
                    },
                    Precondition {
                        if_version: Some(2),
                        ..Precondition::default()
                    },
                )
                .await
                .map(|written| (true, seqs(&written.events)))
        });
    }
    let (mut refused, mut update_seqs, mut comment_seqs) = (0, Vec::new(), Vec::new());
    let mut accepted = 0;
    while let Some(result) = race.join_next().await {
        match result.map_err(join_error)? {
            Ok((true, events)) => update_seqs.push(events),
            Ok((false, events)) => {
                accepted += 1;
                comment_seqs.extend(events);
            }
            Err(StoreError::Conflict(board_core::ConflictReason::VersionMismatch {
                current_version: 3,
            })) => refused += 1,
            Err(error) => return Err(error),
        }
    }
    assert_eq!((update_seqs.len(), accepted + refused), (1, 8));
    let update_first = update_seqs[0]
        .iter()
        .min()
        .copied()
        .ok_or_else(|| StoreError::Internal("the update wrote no event".into()))?;
    assert!(
        comment_seqs.iter().all(|seq| *seq < update_first),
        "an accepted comment committed after the update: {comment_seqs:?} vs {update_first:?}"
    );
    let raced = store
        .list_comments(item_id, PageRequest::first())
        .await?
        .items
        .iter()
        .filter(|c| c.body.as_str() == "raced")
        .count();
    assert_eq!(raced, accepted);
    Ok(())
}

/// Serializes moves against claims, optimistic edits, dependency adds and other moves.
pub async fn move_board_races_contract(store: Arc<dyn Store>) -> Result {
    let actor = context(store.as_ref(), 10).await?;
    let source = board(store.as_ref(), "move-race-source").await?;
    let first_target = board(store.as_ref(), "move-race-first").await?;
    let second_target = board(store.as_ref(), "move-race-second").await?;
    // A claim and a move both commit against the stable item id. Whichever
    // transaction runs first, the claim remains on the moved task.
    let claim_race_item = create_race_item(store.as_ref(), source, "claim race", 11).await?;
    let claim_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut claim_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&claim_barrier);
        let ctx = actor.clone();
        let item = claim_race_item.id;
        claim_jobs.spawn(async move {
            barrier.wait().await;
            (
                0_u8,
                store
                    .move_item_board(
                        &ctx,
                        item,
                        first_target,
                        None,
                        None,
                        None,
                        Precondition::default(),
                        u64::MAX,
                    )
                    .await
                    .map(|_| ()),
            )
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&claim_barrier);
        let ctx = actor.clone();
        let item = claim_race_item.id;
        let owner = actor.actor.id().ok_or(StoreError::Unauthorized)?;
        claim_jobs.spawn(async move {
            barrier.wait().await;
            (
                1_u8,
                store
                    .claim_item(
                        &ctx,
                        item,
                        ClaimItem {
                            owner,
                            to_status: None,
                            message: None,
                            steal: false,
                            reopen: false,
                        },
                        Precondition::default(),
                    )
                    .await
                    .map(|_| ()),
            )
        });
    }
    let mut move_succeeded = false;
    let mut claim_succeeded = false;
    while let Some(result) = claim_jobs.join_next().await {
        let (kind, result) = result.map_err(join_error)?;
        result?;
        match kind {
            0 => move_succeeded = true,
            1 => claim_succeeded = true,
            _ => return Err(StoreError::Internal("unexpected move/claim result".into())),
        }
    }
    assert!(move_succeeded && claim_succeeded);
    let claim_race_final = store.get_item(claim_race_item.id).await?.value.card;
    assert_eq!(claim_race_final.board_id, first_target);
    assert_eq!(
        claim_race_final.owner.as_ref().map(|owner| owner.id),
        actor.actor.id()
    );

    // An update and a move with the same observed version cannot both win.
    let update_race_item = create_race_item(store.as_ref(), source, "version race", 12).await?;
    let update_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut update_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&update_barrier);
        let ctx = actor.clone();
        let item = update_race_item.id;
        let version = update_race_item.version;
        update_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    item,
                    second_target,
                    None,
                    None,
                    None,
                    Precondition {
                        if_version: Some(version),
                        ..Precondition::default()
                    },
                    u64::MAX,
                )
                .await
                .map(|_| "move")
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&update_barrier);
        let ctx = actor.clone();
        let item = update_race_item.id;
        let version = update_race_item.version;
        update_jobs.spawn(async move {
            barrier.wait().await;
            store
                .update_item(
                    &ctx,
                    item,
                    ItemPatch {
                        title: Some(ItemTitle::parse("updated first")?),
                        ..ItemPatch::default()
                    },
                    Precondition {
                        if_version: Some(version),
                        ..Precondition::default()
                    },
                )
                .await
                .map(|_| "update")
        });
    }
    let mut update_winners = Vec::new();
    let mut version_conflicts = 0;
    while let Some(result) = update_jobs.join_next().await {
        match result.map_err(join_error)? {
            Ok(winner) => update_winners.push(winner),
            Err(StoreError::Conflict(board_core::ConflictReason::VersionMismatch {
                current_version: 2,
            })) => version_conflicts += 1,
            Err(error) => return Err(error),
        }
    }
    assert_eq!(update_winners.len(), 1);
    assert_eq!(version_conflicts, 1);
    assert_eq!(
        store
            .get_item(update_race_item.id)
            .await?
            .value
            .card
            .version,
        2
    );

    // The edge can be inserted before the move or as a cross-board edge after it.
    let blocker = create_race_item(store.as_ref(), source, "dependency race blocker", 13).await?;
    let dependency_race_item =
        create_race_item(store.as_ref(), source, "dependency race item", 14).await?;
    let dependency_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut dependency_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&dependency_barrier);
        let ctx = actor.clone();
        let item = dependency_race_item.id;
        dependency_jobs.spawn(async move {
            barrier.wait().await;
            (
                0_u8,
                store
                    .move_item_board(
                        &ctx,
                        item,
                        first_target,
                        None,
                        None,
                        None,
                        Precondition::default(),
                        u64::MAX,
                    )
                    .await
                    .map(|_| ()),
            )
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&dependency_barrier);
        let ctx = actor.clone();
        let item = dependency_race_item.id;
        let blocker = task_id(blocker.id)?;
        dependency_jobs.spawn(async move {
            barrier.wait().await;
            (
                1_u8,
                store
                    .update_item(
                        &ctx,
                        item,
                        ItemPatch {
                            add_dependencies: vec![blocker],
                            ..ItemPatch::default()
                        },
                        Precondition::default(),
                    )
                    .await
                    .map(|_| ()),
            )
        });
    }
    let mut dependency_move_succeeded = false;
    let mut dependency_add_succeeded = false;
    while let Some(result) = dependency_jobs.join_next().await {
        let (kind, result) = result.map_err(join_error)?;
        result?;
        match kind {
            0 => dependency_move_succeeded = true,
            1 => dependency_add_succeeded = true,
            _ => {
                return Err(StoreError::Internal(
                    "unexpected move/dependency result".into(),
                ));
            }
        }
    }
    assert!(dependency_move_succeeded && dependency_add_succeeded);
    let dependency_final = store.get_item(dependency_race_item.id).await?.value;
    assert_eq!(dependency_final.card.board_id, first_target);
    assert_eq!(dependency_final.dependencies.len(), 1);
    assert_eq!(dependency_final.dependencies[0].id, task_id(blocker.id)?);

    // Two moves based on the same version have one winner and one stale caller.
    let two_move_item = create_race_item(store.as_ref(), source, "two moves", 15).await?;
    let move_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut move_jobs = tokio::task::JoinSet::new();
    for target in [first_target, second_target] {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&move_barrier);
        let ctx = actor.clone();
        let item = two_move_item.id;
        let version = two_move_item.version;
        move_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    item,
                    target,
                    None,
                    None,
                    None,
                    Precondition {
                        if_version: Some(version),
                        ..Precondition::default()
                    },
                    u64::MAX,
                )
                .await
                .map(|written| written.value.item.board_id)
        });
    }
    let mut destinations = Vec::new();
    let mut stale_moves = 0;
    while let Some(result) = move_jobs.join_next().await {
        match result.map_err(join_error)? {
            Ok(board) => destinations.push(board),
            Err(StoreError::Conflict(board_core::ConflictReason::VersionMismatch {
                current_version: 2,
            })) => stale_moves += 1,
            Err(error) => return Err(error),
        }
    }
    assert_eq!(destinations.len(), 1);
    assert_eq!(stale_moves, 1);
    assert_eq!(
        store.get_item(two_move_item.id).await?.value.card.board_id,
        destinations[0]
    );

    // Old number and key references remain resolvable while the writer moves
    // the task: the live row and its aliases change in one transaction.
    let mut resolve_race_input = item(source, "resolve during move")?;
    resolve_race_input.key = Some(ItemKey::parse("resolve-race-key")?);
    let resolve_race_item = store
        .create_item(
            &actor,
            resolve_race_input,
            Some(Fingerprint::from_bytes([91; 32])),
        )
        .await?
        .value
        .item;
    let resolve_number: ItemRef =
        format!("move-race-source#{}", resolve_race_item.number).parse()?;
    let resolve_key: ItemRef = "move-race-source/resolve-race-key".parse()?;
    let resolve_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut resolve_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&resolve_barrier);
        let number = resolve_number.clone();
        let key = resolve_key.clone();
        let id = resolve_race_item.id;
        resolve_jobs.spawn(async move {
            barrier.wait().await;
            for _ in 0..32 {
                assert_eq!(store.resolve_item(&number).await?, id);
                assert_eq!(store.resolve_item(&key).await?, id);
            }
            Result::Ok(())
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&resolve_barrier);
        let ctx = actor.clone();
        let id = resolve_race_item.id;
        resolve_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    id,
                    second_target,
                    None,
                    None,
                    None,
                    Precondition::default(),
                    u64::MAX,
                )
                .await
                .map(|_| ())
        });
    }
    while let Some(result) = resolve_jobs.join_next().await {
        result.map_err(join_error)??;
    }

    // A keyed create on the old board races the move. Whether it sees the
    // live key or its alias, it replays the same item and creates nothing.
    let keyed_move_fingerprint = Fingerprint::from_bytes([92; 32]);
    let mut keyed_move_input = item(source, "keyed create during move")?;
    keyed_move_input.key = Some(ItemKey::parse("keyed-move-race")?);
    let keyed_move_item = store
        .create_item(
            &actor,
            keyed_move_input.clone(),
            Some(keyed_move_fingerprint.clone()),
        )
        .await?
        .value
        .item;
    let keyed_move_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut keyed_move_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&keyed_move_barrier);
        let ctx = actor.clone();
        let id = keyed_move_item.id;
        keyed_move_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    id,
                    first_target,
                    None,
                    None,
                    None,
                    Precondition::default(),
                    u64::MAX,
                )
                .await
                .map(|written| ("move", written.value.item.id, false))
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&keyed_move_barrier);
        let ctx = actor.clone();
        keyed_move_jobs.spawn(async move {
            barrier.wait().await;
            store
                .create_item(&ctx, keyed_move_input, Some(keyed_move_fingerprint))
                .await
                .map(|written| ("create", written.value.item.id, written.value.created))
        });
    }
    let mut keyed_move_results = Vec::new();
    while let Some(result) = keyed_move_jobs.join_next().await {
        keyed_move_results.push(result.map_err(join_error)??);
    }
    assert_eq!(keyed_move_results.len(), 2);
    assert!(
        keyed_move_results
            .iter()
            .all(|(_, id, _)| *id == keyed_move_item.id)
    );
    let replay = keyed_move_results
        .iter()
        .find(|(kind, _, _)| *kind == "create")
        .ok_or_else(|| StoreError::Internal("keyed create result is missing".into()))?;
    assert!(!replay.2, "a raced keyed create must replay, not create");
    let count_for = |board| board_core::input::ItemQuery {
        pull_request: None,
        repo: None,
        board,
        kind: board_core::ItemKind::Task,
        project: None,
        subscriber: None,
        status: None,
        owner: board_core::OwnerFilter::Any,
        label: None,
        parent: None,
        active_before: None,
        owner_state: None,
        sort: board_core::ItemSort::Rank,
        blocked: None,
        fields: Vec::new(),
    };
    let source_items = store
        .list_items(count_for(source), PageRequest::first())
        .await?;
    let destination_items = store
        .list_items(count_for(first_target), PageRequest::first())
        .await?;
    let occurrences = source_items
        .items
        .iter()
        .chain(&destination_items.items)
        .filter(|item| item.id == keyed_move_item.id)
        .count();
    assert_eq!(occurrences, 1, "the race leaves exactly one task");

    // A delete after a move removes the live item and cascades its source alias;
    // a delete before the move makes the move observe NotFound.
    let delete_race_item = create_race_item(store.as_ref(), source, "delete race", 16).await?;
    let delete_alias: ItemRef = format!("move-race-source#{}", delete_race_item.number).parse()?;
    let delete_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut delete_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&delete_barrier);
        let ctx = actor.clone();
        let item = delete_race_item.id;
        delete_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    item,
                    first_target,
                    None,
                    None,
                    None,
                    Precondition::default(),
                    u64::MAX,
                )
                .await
                .map(|_| "move")
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&delete_barrier);
        let ctx = actor.clone();
        let item = delete_race_item.id;
        delete_jobs.spawn(async move {
            barrier.wait().await;
            store
                .delete_item(&ctx, item, false, false, Precondition::default())
                .await
                .map(|_| "delete")
        });
    }
    let mut delete_succeeded = false;
    let mut delete_move_succeeded = false;
    let mut delete_move_not_found = false;
    while let Some(result) = delete_jobs.join_next().await {
        match result.map_err(join_error)? {
            Ok("move") => delete_move_succeeded = true,
            Ok("delete") => delete_succeeded = true,
            Ok(_) => return Err(StoreError::Internal("unexpected move/delete result".into())),
            Err(StoreError::NotFound { .. }) => delete_move_not_found = true,
            Err(error) => return Err(error),
        }
    }
    assert!(delete_succeeded);
    assert_ne!(delete_move_succeeded, delete_move_not_found);
    assert!(matches!(
        store.get_item(delete_race_item.id).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.resolve_item(&delete_alias).await,
        Err(StoreError::NotFound { .. })
    ));

    // A comment racing the move is still attached to the stable item id.
    let comment_race_item = create_race_item(store.as_ref(), source, "comment race", 17).await?;
    let comment_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut comment_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&comment_barrier);
        let ctx = actor.clone();
        let item = comment_race_item.id;
        comment_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    item,
                    second_target,
                    None,
                    None,
                    None,
                    Precondition::default(),
                    u64::MAX,
                )
                .await
                .map(|_| "move")
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&comment_barrier);
        let ctx = actor.clone();
        let item = comment_race_item.id;
        let body = CommentBody::parse("comment is attached by item id")?;
        comment_jobs.spawn(async move {
            barrier.wait().await;
            store
                .add_comment(
                    &ctx,
                    item,
                    body,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await
                .map(|_| "comment")
        });
    }
    let mut comment_move_succeeded = false;
    let mut comment_succeeded = false;
    while let Some(result) = comment_jobs.join_next().await {
        match result.map_err(join_error)?? {
            "move" => comment_move_succeeded = true,
            "comment" => comment_succeeded = true,
            _ => {
                return Err(StoreError::Internal(
                    "unexpected move/comment result".into(),
                ));
            }
        }
    }
    assert!(comment_move_succeeded && comment_succeeded);
    let comments = store
        .list_comments(comment_race_item.id, PageRequest::first())
        .await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(
        comments.items[0].body.as_str(),
        "comment is attached by item id"
    );

    // Destination allocation is serialized with a concurrent create. Numbers
    // stay contiguous, and the moved task remains addressable by its old ref.
    let allocation_target = board(store.as_ref(), "move-race-allocation").await?;
    let allocation_item = create_race_item(store.as_ref(), source, "allocation race", 18).await?;
    let allocation_alias: ItemRef =
        format!("move-race-source#{}", allocation_item.number).parse()?;
    let allocation_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut allocation_jobs = tokio::task::JoinSet::new();
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&allocation_barrier);
        let ctx = actor.clone();
        let item = allocation_item.id;
        let target = allocation_target;
        allocation_jobs.spawn(async move {
            barrier.wait().await;
            store
                .move_item_board(
                    &ctx,
                    item,
                    target,
                    None,
                    None,
                    None,
                    Precondition::default(),
                    u64::MAX,
                )
                .await
                .map(|written| ("move", written.value.item.id, written.value.item.number))
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&allocation_barrier);
        let ctx = actor.clone();
        let target = allocation_target;
        allocation_jobs.spawn(async move {
            barrier.wait().await;
            store
                .create_item(&ctx, item(target, "concurrent destination create")?, None)
                .await
                .map(|created| ("create", created.value.item.id, created.value.item.number))
        });
    }
    let mut allocated_numbers = Vec::new();
    let mut allocation_move_id = None;
    while let Some(result) = allocation_jobs.join_next().await {
        let (kind, item, number) = result.map_err(join_error)??;
        allocated_numbers.push(number);
        if kind == "move" {
            allocation_move_id = Some(item);
        }
    }
    allocated_numbers.sort_unstable();
    assert_eq!(allocated_numbers, [1, 2]);
    assert_eq!(allocation_move_id, Some(allocation_item.id));
    assert_eq!(
        store.resolve_item(&allocation_alias).await?,
        allocation_item.id
    );
    Ok(())
}

/// Concurrent replies and resolution write all events in sequence without losing replies.
pub async fn comment_thread_races_contract(store: Arc<dyn Store>) -> Result {
    let ctx = context(store.as_ref(), 10).await?;
    let board = board(store.as_ref(), "comment-thread-races").await?;
    let item = create_race_item(store.as_ref(), board, "comment race", 11).await?;
    let root = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("root")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let item_id = item.id;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut jobs = tokio::task::JoinSet::new();
    for body in ["first concurrent reply", "second concurrent reply"] {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        let root = root.id;
        let body = CommentBody::parse(body)?;
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .add_comment(
                    &ctx,
                    item_id,
                    body,
                    CommentKind::Comment,
                    Some(root),
                    Precondition::default(),
                )
                .await
                .map(|written| written.events)
        });
    }
    {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        let root = root.id;
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .resolve_thread(&ctx, root, None)
                .await
                .map(|written| written.events)
        });
    }
    let mut events = Vec::new();
    while let Some(result) = jobs.join_next().await {
        events.extend(result.map_err(join_error)??);
    }
    events.sort_by_key(|event| event.seq);
    assert_eq!(events.len(), 3);
    assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.body, EventBody::CommentAdded { .. }))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.body, EventBody::ThreadResolved { .. }))
            .count(),
        1
    );
    let replies = store.list_thread(root.id, PageRequest::first()).await?;
    assert_eq!(replies.items.len(), 2);
    store.reopen_thread(&ctx, root.id).await?;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut resolves = tokio::task::JoinSet::new();
    for reply in replies.items {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        let root_id = root.id;
        resolves.spawn(async move {
            barrier.wait().await;
            store.resolve_thread(&ctx, root_id, Some(reply.id)).await
        });
    }
    let mut outcomes = Vec::new();
    while let Some(outcome) = resolves.join_next().await {
        outcomes.push(outcome.map_err(join_error)??);
    }
    assert_eq!(
        outcomes
            .iter()
            .filter(|w| w.value.changed == Some(true))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|w| w.value.changed == Some(false))
            .count(),
        1
    );
    assert_eq!(outcomes[0].value.root, outcomes[1].value.root);
    assert_eq!(outcomes.iter().map(|w| w.events.len()).sum::<usize>(), 1);
    Ok(())
}

/// Edits race replies, other edits and deletes on one comment:
/// every write commits in strict `seq` order, a stale `if_revision` loses,
/// and after a delete no event holds the text, whichever write ran first.
pub async fn comment_edit_races_contract(store: Arc<dyn Store>) -> Result {
    let ctx = context(store.as_ref(), 10).await?;
    let board = board(store.as_ref(), "comment-edit-races").await?;
    let item = create_race_item(store.as_ref(), board, "comment edit race", 11).await?;
    let item_id = item.id;
    let add = |body: String, reply_to: Option<board_core::CommentId>| {
        let store = Arc::clone(&store);
        let ctx = ctx.clone();
        async move {
            store
                .add_comment(
                    &ctx,
                    item_id,
                    CommentBody::parse(&body)?,
                    CommentKind::Comment,
                    reply_to,
                    Precondition::default(),
                )
                .await
        }
    };
    let history_text = || {
        let store = Arc::clone(&store);
        async move {
            let page = store
                .item_history(item_id, PageRequest::new(Some(500), None)?)
                .await?;
            serde_json::to_string(&page.items)
                .map_err(|error| StoreError::Internal(error.to_string()))
        }
    };
    for round in 0..8 {
        // Edit against reply: both succeed, in strict event order.
        let root = add(format!("root {round}"), None).await?.value.comment;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut jobs = tokio::task::JoinSet::new();
        {
            let (store, ctx, barrier) = (Arc::clone(&store), ctx.clone(), Arc::clone(&barrier));
            let body = CommentBody::parse(&format!("root {round} edited"))?;
            jobs.spawn(async move {
                barrier.wait().await;
                store
                    .edit_comment(&ctx, root.id, body, None)
                    .await
                    .map(|written| written.events)
            });
        }
        {
            let (store, ctx, barrier) = (Arc::clone(&store), ctx.clone(), Arc::clone(&barrier));
            let body = CommentBody::parse(&format!("reply {round}"))?;
            jobs.spawn(async move {
                barrier.wait().await;
                store
                    .add_comment(
                        &ctx,
                        item_id,
                        body,
                        CommentKind::Comment,
                        Some(root.id),
                        Precondition::default(),
                    )
                    .await
                    .map(|written| written.events)
            });
        }
        let mut events = Vec::new();
        while let Some(result) = jobs.join_next().await {
            events.extend(result.map_err(join_error)??);
        }
        events.sort_by_key(|event| event.seq);
        assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::CommentEdited { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::CommentAdded { .. }))
                .count(),
            1
        );

        // Edit against edit at the same revision: one wins, one is stale.
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut jobs = tokio::task::JoinSet::new();
        for side in ["left", "right"] {
            let (store, ctx, barrier) = (Arc::clone(&store), ctx.clone(), Arc::clone(&barrier));
            let body = CommentBody::parse(&format!("root {round} {side}"))?;
            jobs.spawn(async move {
                barrier.wait().await;
                store.edit_comment(&ctx, root.id, body, Some(1)).await
            });
        }
        let (mut won, mut stale) = (0, 0);
        while let Some(result) = jobs.join_next().await {
            match result.map_err(join_error)? {
                Ok(written) => {
                    assert_eq!(written.value.comment.revision, 2);
                    won += 1;
                }
                Err(StoreError::Conflict(board_core::ConflictReason::RevisionMismatch {
                    current_revision: 2,
                })) => stale += 1,
                Err(error) => return Err(error),
            }
        }
        assert_eq!((won, stale), (1, 1));

        // Edit against delete: the delete always succeeds; an edit after it
        // conflicts, and no event keeps either text.
        let victim = add(format!("secret-{round}-original"), None)
            .await?
            .value
            .comment;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let edit_job = {
            let (store, ctx, barrier) = (Arc::clone(&store), ctx.clone(), Arc::clone(&barrier));
            let body = CommentBody::parse(&format!("secret-{round}-edited"))?;
            tokio::spawn(async move {
                barrier.wait().await;
                store.edit_comment(&ctx, victim.id, body, None).await
            })
        };
        let delete_job = {
            let (store, ctx, barrier) = (Arc::clone(&store), ctx.clone(), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                store.delete_comment(&ctx, victim.id).await
            })
        };
        let deleted = delete_job.await.map_err(join_error)??;
        match edit_job.await.map_err(join_error)? {
            Ok(edited) => {
                let edit_seq = edited.events.iter().map(|event| event.seq).max();
                let delete_seq = deleted.events.iter().map(|event| event.seq).min();
                assert!(
                    edit_seq < delete_seq,
                    "an edit that won ran before the delete"
                );
            }
            Err(StoreError::Conflict(board_core::ConflictReason::CommentDeleted)) => {}
            Err(error) => return Err(error),
        }
        assert!(!history_text().await?.contains(&format!("secret-{round}")));
        assert_eq!(
            store.list_comment_revisions(victim.id).await?.value,
            Vec::new()
        );
    }

    // Both orders, one after the other.
    let first = add("ordered-secret-a".into(), None).await?.value.comment;
    store.delete_comment(&ctx, first.id).await?;
    assert!(matches!(
        store
            .edit_comment(
                &ctx,
                first.id,
                CommentBody::parse("ordered-secret-b")?,
                None
            )
            .await,
        Err(StoreError::Conflict(
            board_core::ConflictReason::CommentDeleted
        ))
    ));
    let second = add("ordered-secret-c".into(), None).await?.value.comment;
    store
        .edit_comment(
            &ctx,
            second.id,
            CommentBody::parse("ordered-secret-d")?,
            None,
        )
        .await?;
    store.delete_comment(&ctx, second.id).await?;
    assert!(!history_text().await?.contains("ordered-secret"));
    Ok(())
}

/// Verifies that concurrently read boards, item pages and item details agree
/// with the durable event prefix identified by each read's own cursor.
pub async fn snapshot_read_race_contract(store: Arc<dyn Store>) -> Result {
    let board = board(store.as_ref(), "snapshot-race").await?;
    let initial = store
        .create_item(
            &context(store.as_ref(), 2).await?,
            item(board, "version-1")?,
            None,
        )
        .await?;
    let card = initial.value.item;
    let start = initial.cursor;
    let item = card.id;
    let writer_store = Arc::clone(&store);
    let (started, first_write) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn(async move {
        let mut started = Some(started);
        for version in 2..=81 {
            writer_store
                .update_item(
                    &context(writer_store.as_ref(), version).await?,
                    item,
                    ItemPatch {
                        title: Some(ItemTitle::parse(&format!("version-{version}"))?),
                        ..ItemPatch::default()
                    },
                    Precondition::default(),
                )
                .await?;
            if let Some(started) = started.take() {
                let _ = started.send(());
            }
        }
        Result::Ok(())
    });
    first_write
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    for _ in 0..40 {
        let board = store
            .get_board_view(board, board_core::ItemKind::Task, 10)
            .await?;
        let observed = board
            .columns
            .iter()
            .flat_map(|column| &column.items)
            .find(|t| t.id == item)
            .ok_or_else(|| StoreError::Internal("snapshot lost its item".into()))?;
        assert_card_at(store.as_ref(), observed, board.cursor, &card, start).await?;
        let detail = store.get_item(item).await?;
        assert_card_at(
            store.as_ref(),
            &detail.value.card,
            detail.cursor,
            &card,
            start,
        )
        .await?;
        let page = store
            .list_items(
                board_core::input::ItemQuery {
                    pull_request: None,
                    repo: None,
                    board: board.board.id,
                    kind: board_core::ItemKind::Task,
                    project: None,
                    subscriber: None,
                    status: None,
                    owner: board_core::OwnerFilter::Any,
                    label: None,
                    parent: None,
                    active_before: None,
                    owner_state: None,
                    sort: board_core::ItemSort::Rank,
                    blocked: None,
                    fields: Vec::new(),
                },
                PageRequest::first(),
            )
            .await?;
        assert_eq!(page.items.len(), 1);
        assert_card_at(store.as_ref(), &page.items[0], page.cursor, &card, start).await?;
    }
    writer.await.map_err(join_error)??;
    assert_eq!(store.get_item(item).await?.value.card.version, 81);
    Ok(())
}
async fn assert_card_at(
    store: &dyn Store,
    observed: &board_core::ItemCard,
    cursor: Cursor,
    initial: &board_core::ItemCard,
    start: Cursor,
) -> Result {
    let events = store
        .events_after(
            &start,
            &EventFilter {
                boards: vec![],
                item: Some(initial.id),
                member: None,
            },
            500,
        )
        .await?;
    let expected = events
        .iter()
        .rev()
        .filter(|event| event.seq <= cursor.seq)
        .find_map(|event| match &event.body {
            EventBody::ItemUpdated { item, .. } => Some(item),
            _ => None,
        })
        .unwrap_or(initial);
    assert_eq!(
        observed, expected,
        "card must match its cursor's event prefix"
    );
    Ok(())
}

/// One write of a `query_items` race batch.
#[derive(Debug, Clone, Copy)]
enum RaceWrite {
    /// A status move within the card's board.
    Move(board_core::ItemId, board_core::StatusId),
    /// A priority change: the card changes its `unified` level.
    Priority(board_core::ItemId, Priority),
    /// A board transfer.
    Transfer(board_core::ItemId, board_core::BoardId),
    /// A deletion.
    Delete(board_core::ItemId),
    /// A new card, on this board, with this priority.
    Insert(board_core::BoardId, Priority),
}

impl RaceWrite {
    /// Applies the write. Returns the card that it wrote.
    async fn apply(
        self,
        store: Arc<dyn Store>,
        ctx: crate::WriteCtx,
    ) -> Result<board_core::ItemId> {
        use board_core::input::MoveTo;
        Ok(match self {
            Self::Move(item, status) => {
                store
                    .move_item(
                        &ctx,
                        item,
                        MoveTo {
                            status,
                            position: Position::Bottom,
                        },
                        None,
                        Precondition::default(),
                    )
                    .await?;
                item
            }
            Self::Priority(item, priority) => {
                store
                    .update_item(
                        &ctx,
                        item,
                        ItemPatch {
                            priority: Some(priority),
                            ..ItemPatch::default()
                        },
                        Precondition::default(),
                    )
                    .await?;
                item
            }
            Self::Transfer(item, board) => {
                store
                    .move_item_board(
                        &ctx,
                        item,
                        board,
                        None,
                        None,
                        None,
                        Precondition::default(),
                        u64::MAX,
                    )
                    .await?;
                item
            }
            Self::Delete(item) => {
                store
                    .delete_item(&ctx, item, false, false, Precondition::default())
                    .await?;
                item
            }
            Self::Insert(board, priority) => {
                let mut input =
                    super::item_input(board, None, "race insert", Position::Top, None, None)?;
                input.priority = priority;
                store.create_item(&ctx, input, None).await?.value.item.id
            }
        })
    }

    /// The index of this kind of write in the per-kind counts.
    const fn kind(self) -> usize {
        match self {
            Self::Move(..) => 0,
            Self::Priority(..) => 1,
            Self::Transfer(..) => 2,
            Self::Delete(..) => 3,
            Self::Insert(..) => 4,
        }
    }
}

/// How the pages of one [`query_items_paging_race_contract`] walk read.
/// Each mode has its own boards and its own creator agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RacePages {
    /// `priority>=low` on each page. No condition can select rows through
    /// an index.
    Usual,
    /// `creator:<agent> priority>=low` on each page. The SQLite store reads
    /// it as a small set: the creator condition has an index and few rows.
    SmallSet,
    /// The pages change between the small-set filter and the same filter
    /// with the creator condition in an OR group, which reads the usual way.
    /// The first page reads the small set.
    SmallSetThenUsual,
    /// The same, but the first page reads the usual way.
    ///
    /// A batch deletes the token's card at each even boundary. So in this
    /// mode that deletion comes before a small-set page, and in
    /// [`Self::SmallSetThenUsual`] it comes before a usual page. Together,
    /// the two modes put each kind of write before each switch direction.
    UsualThenSmallSet,
}

impl RacePages {
    const ALL: [Self; 4] = [
        Self::Usual,
        Self::SmallSet,
        Self::SmallSetThenUsual,
        Self::UsualThenSmallSet,
    ];

    /// The creator agent and the board slugs of this mode.
    const fn names(self) -> (&'static str, [&'static str; 2]) {
        match self {
            Self::Usual => ("board-store-conformance", ["qr-two", "qr-one"]),
            Self::SmallSet => ("qr-small", ["qr-two-small", "qr-one-small"]),
            Self::SmallSetThenUsual => ("qr-switch", ["qr-two-switch", "qr-one-switch"]),
            Self::UsualThenSmallSet => ("qr-back", ["qr-two-back", "qr-one-back"]),
        }
    }

    /// The filter of each page: page `n` uses `filters[n % filters.len()]`.
    /// Every filter matches the same cards: the cards of `creator` with
    /// priority low or higher (for [`Self::Usual`], every card with priority
    /// low or higher).
    fn filters(self, creator: board_core::AgentId) -> Vec<board_core::filter::ResolvedFilter> {
        use board_core::filter::{
            FilterField, FilterOp, PredicateClass, ResolvedCondition, ResolvedFilter, ResolvedTerm,
            ResolvedValues,
        };
        let priority = ResolvedTerm::Condition(ResolvedCondition {
            field: FilterField::Priority,
            key: None,
            op: FilterOp::AtLeast,
            values: ResolvedValues::Priorities(vec![Priority::Low]),
            class: PredicateClass::Card,
        });
        let by_creator = ResolvedCondition {
            field: FilterField::Creator,
            key: None,
            op: FilterOp::Is,
            values: ResolvedValues::Agents(vec![creator]),
            class: PredicateClass::Card,
        };
        let small = ResolvedFilter {
            all: vec![
                ResolvedTerm::Condition(by_creator.clone()),
                priority.clone(),
            ],
        };
        // A condition in an OR group selects no rows through an index.
        let usual = ResolvedFilter {
            all: vec![
                ResolvedTerm::Any {
                    any: vec![by_creator.clone(), by_creator],
                },
                priority.clone(),
            ],
        };
        match self {
            Self::Usual => vec![ResolvedFilter {
                all: vec![priority],
            }],
            Self::SmallSet => vec![small],
            Self::SmallSetThenUsual => vec![small, usual],
            Self::UsualThenSmallSet => vec![usual, small],
        }
    }
}

/// Checks `query_items` paging while writes land between its pages,
/// for the updated, unified and rank orders over a
/// filtered set. Each walk runs in each [`RacePages`] mode: the usual
/// reads, the small set of a store that has one, and changes between the
/// two. The changes come at each page, in both directions. A store with no
/// small set reads each mode the usual way.
///
/// The walk forces its interleaving. After each page, one batch of writes
/// runs (its writes concurrently), and the next page starts only when the
/// whole batch committed. Each batch mixes a status move, a priority change
/// (a new `unified` level), a board transfer, a deletion (sometimes of the
/// card that the token names) and an insert. Then:
///
/// - Each page's cursor is after the previous page's cursor.
/// - No page lists a card twice.
/// - A deleted card is in no page that starts after its deletion.
/// - The walk lists each card that no write touched exactly once, in the
///   baseline order.
/// - The events after the first page's cursor name every card a write
///   touched, so a client reconciles them in one stream catch-up.
pub async fn query_items_paging_race_contract(store: Arc<dyn Store>) -> Result {
    for mode in RacePages::ALL {
        Box::pin(paging_race_walks(&store, mode)).await?;
    }
    Ok(())
}

/// The walks of [`query_items_paging_race_contract`] in one mode, on two new
/// boards.
async fn paging_race_walks(store: &Arc<dyn Store>, mode: RacePages) -> Result {
    use board_core::filter::{Direction, QueryOrder};
    use board_core::{BoardId, ItemId};
    use std::collections::HashMap;
    const TASKS: usize = 60;
    const PAGE: u32 = 6;
    let (agent, slugs) = mode.names();

    let statuses = || -> Result<_> {
        Ok(Some(vec![
            super::status_input("Todo", board_core::StatusCategory::Queued)?,
            super::status_input("Doing", board_core::StatusCategory::Active)?,
            super::status_input("Done", board_core::StatusCategory::Done)?,
        ]))
    };
    let mut boards = Vec::new();
    for slug in slugs {
        boards.push(
            store
                .create_board(
                    &super::context_as(store.as_ref(), agent, 1).await?,
                    super::board_input(slug, statuses()?)?,
                )
                .await?
                .value,
        );
    }
    let levels = [
        Priority::None,
        Priority::Low,
        Priority::Medium,
        Priority::High,
        Priority::Urgent,
    ];
    // Where each live card is, and its priority: a batch picks its writes
    // from these.
    let mut board_of: HashMap<ItemId, BoardId> = HashMap::new();
    let mut priority_of: HashMap<ItemId, Priority> = HashMap::new();
    for board in &boards {
        for n in 0..TASKS {
            let mut input = super::item_input(
                board.board.id,
                Some(board.task_statuses[n % 2].id),
                &format!("race {n}"),
                Position::Bottom,
                None,
                None,
            )?;
            input.priority = levels[n % levels.len()];
            let now = 10 + i64::try_from(n).map_err(|e| StoreError::Internal(e.to_string()))?;
            let card = store
                .create_item(
                    &super::context_as(store.as_ref(), agent, now).await?,
                    input,
                    None,
                )
                .await?
                .value
                .item;
            board_of.insert(card.id, board.board.id);
            priority_of.insert(card.id, card.priority);
        }
    }
    let statuses_of = |board: BoardId| -> Result<Vec<board_core::StatusId>> {
        boards
            .iter()
            .find(|b| b.board.id == board)
            .map(|b| b.task_statuses.iter().map(|s| s.id).collect())
            .ok_or_else(|| StoreError::Internal("unknown board".into()))
    };
    let other_board = |board: BoardId| {
        if board == boards[0].board.id {
            boards[1].board.id
        } else {
            boards[0].board.id
        }
    };
    // Priority low or higher: four in five cards match. The writes use the
    // mode's creator, so an inserted card matches too.
    let base_ctx = super::context_as(store.as_ref(), agent, 1_000).await?;
    let creator = base_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let filters = mode.filters(creator);
    let mut clock: i64 = 2_000;
    let cases = [
        (QueryOrder::Updated(Direction::Desc), Vec::new()),
        (QueryOrder::Unified, Vec::new()),
        (QueryOrder::Rank, vec![boards[0].board.id]),
    ];
    for (order, scope) in cases {
        let query = |n: usize| crate::FilterQuery {
            boards: scope.clone(),
            kind: board_core::ItemKind::Task,
            filter: filters[n % filters.len()].clone(),
            order,
            now: board_core::Timestamp(1_000),
        };
        // Page `n` reads with the filter of page `n`.
        let read = |after, n: usize| {
            let store = Arc::clone(store);
            let query = query(n);
            async move {
                store
                    .query_items(query, PageRequest { limit: PAGE, after })
                    .await
            }
        };
        // The order before any write, in one page.
        let baseline: Vec<ItemId> = store
            .query_items(
                query(0),
                PageRequest {
                    limit: board_core::limits::MAX_BOARD_PER_STATUS,
                    after: None,
                },
            )
            .await?
            .items
            .iter()
            .map(|card| card.id)
            .collect();
        assert!(baseline.len() > 30, "{mode:?} {order}: a set of many pages");
        let home = scope.first().copied();

        let mut touched: HashSet<ItemId> = HashSet::new();
        let mut deleted: HashSet<ItemId> = HashSet::new();
        let mut kinds = [0_usize; 5];
        let mut listed: Vec<ItemId> = Vec::new();
        let mut page = read(None, 0).await?;
        let first_cursor = page.cursor;
        for boundary in 0..500_usize {
            let mut seen = HashSet::new();
            for card in &page.items {
                assert!(
                    seen.insert(card.id),
                    "{mode:?} {order}: a page lists a card twice"
                );
                assert!(
                    !deleted.contains(&card.id),
                    "{mode:?} {order}: a page lists a card deleted before it"
                );
            }
            listed.extend(page.items.iter().map(|card| card.id));
            let Some(next) = page.next.take() else { break };

            // The batch of this boundary. It picks cards that no write
            // touched yet: ahead of the token, behind it, and the token's card.
            let listed_set: HashSet<ItemId> = listed.iter().copied().collect();
            let fresh = |id: &&ItemId| !touched.contains(*id);
            let ahead: Vec<ItemId> = baseline
                .iter()
                .filter(fresh)
                .filter(|id| !listed_set.contains(*id))
                .copied()
                .collect();
            let behind: Vec<ItemId> = listed.iter().filter(fresh).copied().collect();
            let token_card = page
                .items
                .last()
                .map(|card| card.id)
                .filter(|id| !touched.contains(id));
            let mut batch = Vec::new();
            if let Some(&item) = ahead.first() {
                let statuses = statuses_of(board_of[&item])?;
                batch.push(RaceWrite::Move(item, statuses[boundary % statuses.len()]));
            }
            let lifted = behind.first().or_else(|| ahead.get(1));
            if let Some(&item) = lifted.filter(|id| Some(**id) != token_card) {
                let priority = match priority_of[&item] {
                    Priority::Urgent => Priority::Low,
                    _ if boundary % 3 == 2 => Priority::None,
                    _ => Priority::Urgent,
                };
                batch.push(RaceWrite::Priority(item, priority));
            }
            if let Some(&item) = ahead.get(2) {
                batch.push(RaceWrite::Transfer(item, other_board(board_of[&item])));
            }
            let doomed = if boundary % 2 == 0 {
                token_card
            } else {
                ahead.get(3).copied()
            };
            if let Some(item) = doomed {
                batch.push(RaceWrite::Delete(item));
            }
            let target = home.unwrap_or(boards[boundary % 2].board.id);
            batch.push(RaceWrite::Insert(target, levels[1 + boundary % 4]));

            // Release the batch. The next page waits for all of it.
            let mut jobs = tokio::task::JoinSet::new();
            for write in batch {
                kinds[write.kind()] += 1;
                let mut ctx = base_ctx.clone();
                clock += 1;
                ctx.now = board_core::Timestamp(clock);
                let store = Arc::clone(store);
                jobs.spawn(async move { (write, write.apply(store, ctx).await) });
            }
            while let Some(job) = jobs.join_next().await {
                let (write, id) = job.map_err(join_error)?;
                let id = id?;
                touched.insert(id);
                match write {
                    RaceWrite::Priority(item, priority) => {
                        priority_of.insert(item, priority);
                    }
                    RaceWrite::Transfer(item, board) => {
                        board_of.insert(item, board);
                    }
                    RaceWrite::Delete(item) => {
                        deleted.insert(item);
                        board_of.remove(&item);
                        priority_of.remove(&item);
                    }
                    RaceWrite::Insert(board, priority) => {
                        board_of.insert(id, board);
                        priority_of.insert(id, priority);
                    }
                    RaceWrite::Move(..) => {}
                }
            }

            let previous = page.cursor;
            page = read(Some(next), boundary + 1).await?;
            assert!(
                page.cursor.seq > previous.seq,
                "{mode:?} {order}: the batch committed between two pages"
            );
        }
        assert!(page.next.is_none(), "{mode:?} {order}: the walk ends");
        for (kind, count) in ["move", "priority", "transfer", "delete", "insert"]
            .iter()
            .zip(kinds)
        {
            assert!(
                count >= 2,
                "{mode:?} {order}: the batches hold {kind} writes"
            );
        }

        let untouched = |list: &[ItemId]| -> Vec<ItemId> {
            list.iter()
                .filter(|id| !touched.contains(id))
                .copied()
                .collect()
        };
        assert!(
            untouched(&baseline).len() > 10,
            "{mode:?} {order}: untouched cards"
        );
        assert_eq!(
            untouched(&listed),
            untouched(&baseline),
            "{mode:?} {order}: every untouched card once, in order"
        );
        // One catch-up from the first page's cursor names every touched card.
        let events = store
            .events_after(
                &first_cursor,
                &EventFilter {
                    boards: Vec::new(),
                    item: None,
                    member: None,
                },
                500,
            )
            .await?;
        assert!(
            events.len() < 500,
            "{mode:?} {order}: one catch-up holds every event"
        );
        let reported: HashSet<ItemId> = events.iter().filter_map(|event| event.item).collect();
        assert!(
            touched.iter().all(|id| reported.contains(id)),
            "{mode:?} {order}: the events name every touched card"
        );
    }
    Ok(())
}

/// A resolver for [`query_items_scope_snapshot_contract`]: it starts
/// `change` on the runtime and waits for its end, then resolves
/// `status:Review` against the catalog that it gets. So the change runs after
/// the catalog read and before the page, in this order, every time.
fn changing_resolver(
    change: impl std::future::Future<Output = Result> + Send + 'static,
    boards: Option<Vec<board_core::BoardId>>,
) -> crate::ScopeResolver {
    use board_core::filter::{Catalog, Direction, QueryOrder};
    let (go, start) = tokio::sync::oneshot::channel::<()>();
    let (finished, done) = std::sync::mpsc::channel::<Result>();
    tokio::spawn(async move {
        if start.await.is_ok() {
            let _ = finished.send(change.await);
        }
    });
    Box::new(move |scope| {
        let _ = go.send(());
        done.recv()
            .map_err(|e| StoreError::Internal(e.to_string()))??;
        let mut catalog = Catalog::new(None, board_core::Timestamp(1_000));
        catalog.boards = scope.boards;
        catalog.statuses = scope.statuses;
        catalog.labels = scope.labels;
        let expr = board_core::filter::parse("status:Review")
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        Ok(crate::FilterQuery {
            boards: boards.unwrap_or_default(),
            kind: board_core::ItemKind::Task,
            filter: board_core::filter::resolve(&expr, &catalog)?,
            order: QueryOrder::Updated(Direction::Desc),
            now: board_core::Timestamp(1_000),
        })
    })
}

/// [`Store::query_items_in_scope`]: the catalog, the name
/// resolution and the page read one snapshot. The resolver runs between the
/// catalog read and the page. So the case makes its catalog changes there,
/// in a forced order, not by a race:
///
/// - Every board, `status:Review`: a new board with a `Review` status, and a
///   card in that status.
/// - One board, `status:Review`: `Review` gets a new name, then the `Todo`
///   status takes the name `Review`.
///
/// Each page must be consistent with its cursor. The changes come after the
/// cursor, and the events after the cursor name them. The page lists the
/// cards that matched `status:Review` before the changes, no other card.
pub async fn query_items_scope_snapshot_contract(store: Arc<dyn Store>) -> Result {
    use crate::{CatalogQuery, ScopedQueryError};
    use board_core::{BoardRef, EventKind, StatusCategory, StatusName, input::StatusPatch};

    let statuses = || -> Result<_> {
        Ok(Some(vec![
            super::status_input("Todo", StatusCategory::Queued)?,
            super::status_input("Review", StatusCategory::Active)?,
            super::status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let ctx = context(store.as_ref(), 1).await?;
    let first = store
        .create_board(&ctx, super::board_input("snap-one", statuses()?)?)
        .await?
        .value;
    let (todo, review) = (first.task_statuses[0].id, first.task_statuses[1].id);
    let mut in_review = HashSet::new();
    for n in 0..6 {
        let status = if n % 2 == 0 { review } else { todo };
        let card = store
            .create_item(
                &context(store.as_ref(), 10 + n).await?,
                super::item_input(
                    first.board.id,
                    Some(status),
                    &format!("snap {n}"),
                    Position::Bottom,
                    None,
                    None,
                )?,
                None,
            )
            .await?
            .value
            .item;
        if status == review {
            in_review.insert(card.id);
        }
    }
    let page = PageRequest {
        limit: 50,
        after: None,
    };
    let unwrap = |error: ScopedQueryError| match error {
        ScopedQueryError::Store(error) => error,
        ScopedQueryError::Resolve(error) => StoreError::Invalid(error.to_string()),
        ScopedQueryError::Group(error) => StoreError::Invalid(error.to_string()),
    };

    // Every board: a new board with a matching status and a card.
    let writer = Arc::clone(&store);
    let change = async move {
        let ctx = context(writer.as_ref(), 100).await?;
        let second = writer
            .create_board(&ctx, super::board_input("snap-two", statuses()?)?)
            .await?
            .value;
        writer
            .create_item(
                &ctx,
                super::item_input(
                    second.board.id,
                    Some(second.task_statuses[1].id),
                    "snap new",
                    Position::Bottom,
                    None,
                    None,
                )?,
                None,
            )
            .await?;
        Ok(())
    };
    let head = store.head().await?;
    let all = store
        .query_items_in_scope(
            CatalogQuery {
                boards: None,
                member: None,
                statuses: true,
                labels: false,
                item_names: std::collections::BTreeSet::new(),
            },
            changing_resolver(change, None),
            page.clone(),
        )
        .await
        .map_err(unwrap)?;
    assert_eq!(
        all.cursor, head,
        "every board: the new board comes after the page's cursor"
    );
    let listed: HashSet<_> = all.items.iter().map(|card| card.id).collect();
    assert_eq!(listed, in_review, "every board: the cards of the snapshot");
    let events = store
        .events_after(&all.cursor, &EventFilter::default(), 100)
        .await?;
    assert!(
        events
            .iter()
            .any(|event| event.body.kind() == EventKind::BoardCreated)
            && events
                .iter()
                .any(|event| event.body.kind() == EventKind::ItemCreated),
        "the events after the cursor name the new board and its card"
    );

    // One board: a rename of the status and removal of the reader.
    let named = all
        .items
        .first()
        .ok_or_else(|| StoreError::Internal("missing named task".into()))?;
    let (name, named) = (format!("#{}", named.number), named.id);
    let reader = super::context_as(store.as_ref(), "snap-reader", 190).await?;
    store.join_board(&reader, first.board.id).await?;
    let member = reader.actor.id();
    let board_id = first.board.id;
    let writer = Arc::clone(&store);
    let change = async move {
        let ctx = context(writer.as_ref(), 200).await?;
        let rename = |name: &str| -> Result<StatusPatch> {
            Ok(StatusPatch {
                name: Some(StatusName::parse(name)?),
                ..StatusPatch::default()
            })
        };
        writer
            .update_status(&ctx, review, rename("Checked")?)
            .await?;
        writer.update_status(&ctx, todo, rename("Review")?).await?;
        writer.leave_board(&reader, board_id).await?;
        Ok(())
    };
    let head = store.head().await?;
    let resolve = changing_resolver(change, Some(vec![first.board.id]));
    let one = store
        .query_items_in_scope(
            CatalogQuery {
                boards: Some(vec![BoardRef::Slug(BoardSlug::parse("snap-one")?)]),
                member,
                statuses: true,
                labels: false,
                item_names: [name.clone()].into_iter().collect(),
            },
            Box::new(move |catalog| {
                assert_eq!(catalog.items.get(&name), Some(&named));
                resolve(catalog)
            }),
            page,
        )
        .await
        .map_err(unwrap)?;
    assert_eq!(
        one.cursor, head,
        "one board: the renames come after the page's cursor"
    );
    let listed: HashSet<_> = one.items.iter().map(|card| card.id).collect();
    assert_eq!(listed, in_review, "one board: the cards of the snapshot");
    let renames = store
        .events_after(&one.cursor, &EventFilter::default(), 100)
        .await?
        .iter()
        .filter(|event| event.body.kind() == EventKind::StatusUpdated)
        .count();
    assert_eq!(renames, 2, "the events after the cursor name both renames");
    let scoped = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![BoardRef::Id(board_id)]),
            member,
            statuses: false,
            labels: false,
            item_names: std::collections::BTreeSet::new(),
        })
        .await;
    assert!(
        matches!(scoped, Err(StoreError::Conflict(board_core::ConflictReason::NotAMember { board })) if board == board_id)
    );
    Ok(())
}

/// Concurrent child transitions keep exact parent counters and ordered events.
pub async fn open_child_count_races_contract(store: Arc<dyn Store>) -> Result {
    let board = board(store.as_ref(), "child-counter-race").await?;
    let parent = create_race_item(store.as_ref(), board, "parent", 2).await?;
    let ctx = context(store.as_ref(), 3).await?;
    let statuses = store.get_board(board).await?.value.task_statuses;
    let done = statuses
        .iter()
        .find(|s| s.category == board_core::StatusCategory::Done && s.role.is_none())
        .ok_or_else(|| StoreError::Internal("missing done status".into()))?
        .id;
    let mut children = Vec::new();
    for index in 0..16 {
        let mut new = item(board, &format!("child-{index}"))?;
        new.parent = Some(task_id(parent.id)?);
        children.push(store.create_item(&ctx, new, None).await?.value.item);
    }
    let mut cursor = store.head().await?;
    for target in [done, children[0].status_id] {
        let barrier = Arc::new(tokio::sync::Barrier::new(children.len()));
        let mut jobs = tokio::task::JoinSet::new();
        for child in &children {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let ctx = ctx.clone();
            let id = child.id;
            jobs.spawn(async move {
                barrier.wait().await;
                store
                    .move_item(
                        &ctx,
                        id,
                        board_core::input::MoveTo {
                            status: target,
                            position: Position::Bottom,
                        },
                        None,
                        Precondition::default(),
                    )
                    .await
            });
        }
        while let Some(job) = jobs.join_next().await {
            job.map_err(join_error)??;
        }
        let expected = if target == done { 0 } else { 16 };
        let card = store.get_item(parent.id).await?.value.card;
        assert_eq!(
            serde_json::to_value(&card).map_err(|e| StoreError::Internal(e.to_string()))?["open_child_count"],
            expected
        );
        assert_eq!(card.child_count, Some(16));
        let events = store
            .events_after(
                &cursor,
                &EventFilter {
                    boards: vec![board],
                    item: None,
                    member: None,
                },
                100,
            )
            .await?;
        assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        let counters = events.iter().filter(|event| matches!(event.body, board_core::EventBody::ItemCounters { item_id, .. } if item_id == parent.id)).collect::<Vec<_>>();
        assert_eq!(counters.len(), 16);
        for (index, event) in counters.into_iter().enumerate() {
            let open = if target == done {
                15 - index
            } else {
                index + 1
            };
            assert_eq!(
                serde_json::to_value(&event.body)
                    .map_err(|e| StoreError::Internal(e.to_string()))?["data"]["open_child_count"],
                open
            );
        }
        cursor = store.head().await?;
    }
    Ok(())
}

/// The `waiting_on` change of a write: the `wait_id` of the wait it ended
/// or replaced (`from`), of the new wait (`to`), and the event's actor.
type WaitChange = (
    Option<board_core::WaitId>,
    Option<board_core::WaitId>,
    Option<board_core::AgentId>,
);

fn wait_change(events: &[Arc<board_core::Event>]) -> Option<WaitChange> {
    events.iter().find_map(|event| match &event.body {
        EventBody::ItemUpdated {
            changes: Some(changes),
            ..
        } => changes.iter().find_map(|change| match change {
            board_core::ItemChange::WaitingOn { from, to, .. } => Some((
                from.as_ref().and_then(|wait| wait.wait_id),
                to.as_ref().and_then(|wait| wait.wait_id),
                event.actor,
            )),
            _ => None,
        }),
        _ => None,
    })
}

/// Checks wait identity (feature `wait.identity`):
///
/// - Every wait has a `wait_id`, a plain wait too; a replacement gets a new
///   one, and its event names the old and the new wait.
/// - Each end of a wait names the ended wait and the actor: a clear, and a
///   comment by the waited-on agent.
/// - A clear with an expected wait clears only that wait: a replaced wait or
///   no wait is `Conflict(WaitCleared)` with no event. Without one, a clear
///   of no wait is a no-op, as before.
/// - A clear of the wait that a caller read races a replacement: either the
///   clear commits first (it names the read wait, and the replacement then
///   sets a new wait from none), or it is refused with `WaitCleared` and the
///   replacement stays.
pub async fn wait_identity_contract(store: Arc<dyn Store>) -> Result {
    let board = board(store.as_ref(), "wait-identity").await?;
    let asker = context(store.as_ref(), 2).await?;
    let asker_id = asker.actor.id().ok_or(StoreError::Unauthorized)?;
    let target_ctx = super::context_as(store.as_ref(), "wait-identity-target", 3).await?;
    let target = target_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let other = super::context_as(store.as_ref(), "wait-identity-other", 3)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    let item_id = create_race_item(store.as_ref(), board, "wait identity", 4)
        .await?
        .id;
    let set = |agent: board_core::AgentId, now: i64| {
        let store = Arc::clone(&store);
        async move {
            store
                .set_waiting(
                    &context(store.as_ref(), now).await?,
                    item_id,
                    board_core::SetWaiting {
                        agent,
                        question: board_core::WaitingQuestion::parse("ready?")
                            .map_err(|error| StoreError::Invalid(error.to_string()))?,
                        questions: None,
                    },
                    Precondition::default(),
                )
                .await
        }
    };
    let clear = |expected: Option<board_core::WaitId>, now: i64| {
        let store = Arc::clone(&store);
        async move {
            store
                .clear_waiting(
                    &context(store.as_ref(), now).await?,
                    item_id,
                    expected,
                    Precondition::default(),
                )
                .await
        }
    };
    let wait_cleared = |result: &std::result::Result<_, StoreError>| {
        matches!(
            result,
            Err(StoreError::Conflict(
                board_core::ConflictReason::WaitCleared
            ))
        )
    };

    // A plain wait has an identity; its event names it as the new wait.
    let first = set(target, 10).await?;
    let first_wait = first
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("a plain wait has no wait_id".into()))?;
    assert_eq!(
        wait_change(&first.events),
        Some((None, Some(first_wait), Some(asker_id)))
    );
    // A replacement gets a new identity and names the old one.
    let second = set(other, 11).await?;
    let second_wait = second
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("a replacement has no wait_id".into()))?;
    assert_ne!(second_wait, first_wait);
    assert_eq!(
        wait_change(&second.events),
        Some((Some(first_wait), Some(second_wait), Some(asker_id)))
    );
    let event = second
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .ok_or_else(|| StoreError::Internal("missing replacement".into()))?;
    let mut recipients = [target, other];
    recipients.sort_unstable();
    let notices = board_core::notifications(board_core::NotificationChange {
        event: &event.body,
        board: &store.get_board(board).await?.value.board.summary(),
        related_board_slug: None,
        duplicate_canonical: None,
        duplicate_canonical_owner: None,
        before: None,
        after: None,
        members: &[],
        active_agents: &recipients,
        thread_participants: &[],
        reaction_recipient: None,
        actor: event.actor,
        actor_name: &event.actor_name,
        notify_self: false,
        seq: event.seq,
        counterpart_hidden: false,
    });
    assert_eq!(notices.len(), 2);
    let requested = format!("Waiting on you (from @{})", event.actor_name);
    for (agent, wait, topic, subject) in [
        (
            target,
            first_wait,
            board_core::Topic::WaitingOn,
            "No longer waiting on you",
        ),
        (
            other,
            second_wait,
            board_core::Topic::WaitRequested,
            requested.as_str(),
        ),
    ] {
        assert!(notices.iter().any(|notice| notice.recipient == agent
            && notice.reference.wait == Some(wait)
            && notice.topic == topic
            && notice.subject.as_str().ends_with(subject)));
    }
    // A clear of the replaced wait is refused and writes nothing.
    let head = store.head().await?;
    assert!(
        wait_cleared(&clear(Some(first_wait), 12).await),
        "a stale expected wait"
    );
    assert_eq!(store.head().await?, head, "a refused clear writes no event");
    // With the version read together with the replaced wait (both stale),
    // the answer is still `WaitCleared`: the wait check comes first.
    let stale_both = store
        .clear_waiting(
            &context(store.as_ref(), 12).await?,
            item_id,
            Some(first_wait),
            Precondition {
                if_version: Some(first.value.version),
                ..Precondition::default()
            },
        )
        .await;
    assert!(
        wait_cleared(&stale_both),
        "a stale wait and a stale version: {stale_both:?}"
    );
    assert_eq!(store.head().await?, head, "a refused clear writes no event");
    // The current wait clears; the event names it and the actor.
    let cleared = clear(Some(second_wait), 13).await?;
    assert_eq!(cleared.value.waiting_on, None);
    assert_eq!(
        wait_change(&cleared.events),
        Some((Some(second_wait), None, Some(asker_id)))
    );
    // No wait: an expected wait is refused; no expected wait is a no-op.
    let head = store.head().await?;
    assert!(
        wait_cleared(&clear(Some(second_wait), 14).await),
        "no wait to clear"
    );
    assert!(
        clear(None, 15).await?.events.is_empty(),
        "a clear of no wait is a no-op"
    );
    assert_eq!(store.head().await?, head);

    // A comment by the waited-on agent ends the wait and names it.
    let third = set(target, 20).await?;
    let third_wait = third
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("no wait_id".into()))?;
    let mut target_now = target_ctx.clone();
    target_now.now = board_core::Timestamp(21);
    let reply = store
        .add_comment(
            &target_now,
            item_id,
            CommentBody::parse("done").map_err(|error| StoreError::Invalid(error.to_string()))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        wait_change(&reply.events),
        Some((Some(third_wait), None, Some(target)))
    );

    // A clear of the read wait races a replacement, 8 rounds.
    for round in 0..8_i64 {
        let now = 100 + round * 10;
        let read = set(target, now)
            .await?
            .value
            .wait_id
            .ok_or_else(|| StoreError::Internal("no wait_id".into()))?;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let racing_clear = {
            let barrier = Arc::clone(&barrier);
            let clear = clear(Some(read), now + 1);
            tokio::spawn(async move {
                barrier.wait().await;
                clear.await
            })
        };
        let racing_set = {
            let barrier = Arc::clone(&barrier);
            let set = set(other, now + 2);
            tokio::spawn(async move {
                barrier.wait().await;
                set.await
            })
        };
        let cleared = racing_clear.await.map_err(join_error)?;
        let replaced = racing_set.await.map_err(join_error)??;
        let new_wait = replaced
            .value
            .wait_id
            .ok_or_else(|| StoreError::Internal("no wait_id".into()))?;
        let card = store.get_item(item_id).await?.value.card;
        assert_eq!(card.wait_id, Some(new_wait), "the replacement stays");
        match cleared {
            Ok(written) => {
                // The clear committed first: it ended the read wait, and the
                // replacement set its wait from none, after it.
                assert_eq!(
                    wait_change(&written.events),
                    Some((Some(read), None, Some(asker_id)))
                );
                assert_eq!(
                    wait_change(&replaced.events).map(|change| change.0),
                    Some(None)
                );
                let clear_seq = written.events.iter().map(|event| event.seq).max();
                let set_seq = replaced.events.iter().map(|event| event.seq).min();
                assert!(
                    clear_seq < set_seq,
                    "the clear committed before the replacement"
                );
            }
            Err(StoreError::Conflict(board_core::ConflictReason::WaitCleared)) => {
                // The replacement committed first and named the read wait.
                assert_eq!(
                    wait_change(&replaced.events).map(|change| change.0),
                    Some(Some(read))
                );
            }
            Err(error) => return Err(error),
        }
        clear(None, now + 5).await?;
    }
    Ok(())
}

/// Multi-wait key `(item, recipient, asker)`, replace vs add, deliberate
/// third-party force clear, comment `clear_wait`, project structured waits,
/// and concurrent ask/clear races across backends.
pub async fn multi_wait_contract(store: Arc<dyn Store>) -> Result {
    use crate::{ClearWaiting, CommentOptions, ForbiddenReason, WaitFilter, WriteCtx};
    use board_core::{
        AnswerWait, ConflictReason, ItemKind, SetWaiting, Timestamp, WaitAnswer, WaitClearKind,
        WaitOption, WaitQuestion, WaitState, WaitingQuestion,
    };

    let board = board(store.as_ref(), "mw-races").await?;
    let asker_a = super::context_as(store.as_ref(), "mw-asker-a", 10).await?;
    let asker_b = super::context_as(store.as_ref(), "mw-asker-b", 11).await?;
    let target = super::context_as(store.as_ref(), "mw-target", 12).await?;
    let bystander = super::context_as(store.as_ref(), "mw-bystander", 13).await?;
    let asker_b_id = asker_b.actor.id().ok_or(StoreError::Unauthorized)?;
    let target_id = target.actor.id().ok_or(StoreError::Unauthorized)?;
    for ctx in [&asker_a, &asker_b, &target, &bystander] {
        store.join_board(ctx, board).await?;
    }
    let task_id = create_race_item(store.as_ref(), board, "Multi-wait task", 14)
        .await?
        .id;
    let mut project_input = item(board, "Multi-wait project")?;
    project_input.kind = ItemKind::Project;
    project_input.owner = bystander.actor.id();
    let project_id = store
        .create_item(&asker_a, project_input, None)
        .await?
        .value
        .item
        .id;

    let q =
        |text: &str| WaitingQuestion::parse(text).map_err(|e| StoreError::Invalid(e.to_string()));
    let at = |ctx: &WriteCtx, ts: i64| WriteCtx {
        now: Timestamp(ts),
        ..ctx.clone()
    };

    // Two askers concurrently hold waits on the same recipient and task.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let ask_a = {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = at(&asker_a, 100);
        let question = q("Question from A")?;
        tokio::spawn(async move {
            barrier.wait().await;
            store
                .set_waiting(
                    &ctx,
                    task_id,
                    SetWaiting {
                        agent: target_id,
                        question,
                        questions: None,
                    },
                    Precondition::default(),
                )
                .await
        })
    };
    let ask_b = {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = at(&asker_b, 200);
        let question = q("Question from B")?;
        tokio::spawn(async move {
            barrier.wait().await;
            store
                .set_waiting(
                    &ctx,
                    task_id,
                    SetWaiting {
                        agent: target_id,
                        question,
                        questions: None,
                    },
                    Precondition::default(),
                )
                .await
        })
    };
    ask_a.await.map_err(join_error)??;
    ask_b.await.map_err(join_error)??;

    let detail = store.get_item(task_id).await?.value;
    assert_eq!(detail.card.waits.len(), 2);
    assert_eq!(detail.active_waits.len(), 2);
    assert_eq!(detail.card.waits[0].since, Timestamp(100));
    assert_eq!(detail.card.waits[1].since, Timestamp(200));
    let wid_a = detail.card.waits[0].wait_id;
    let wid_b = detail.card.waits[1].wait_id;
    assert_eq!(
        detail.card.wait_id,
        Some(wid_a),
        "single-wait field shows the oldest active wait"
    );

    // Filtered get_wait returns only the matching asker's wait.
    let filtered = store
        .get_wait_filtered(
            task_id,
            WaitFilter {
                asker: Some(asker_b_id),
                ..WaitFilter::default()
            },
        )
        .await?;
    assert_eq!(filtered.waits.len(), 1);
    assert_eq!(filtered.waits[0].wait_id, wid_b);

    // Replace own wait with matching replace_wait; stale replace_wait fails.
    let stale = store
        .set_waiting_with_replace(
            &at(&asker_a, 210),
            task_id,
            SetWaiting {
                agent: target_id,
                question: q("Stale replace")?,
                questions: None,
            },
            Some(wid_b),
            Precondition::default(),
        )
        .await;
    assert!(matches!(
        stale,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let replaced = store
        .set_waiting_with_replace(
            &at(&asker_a, 220),
            task_id,
            SetWaiting {
                agent: target_id,
                question: q("Updated from A")?,
                questions: None,
            },
            Some(wid_a),
            Precondition::default(),
        )
        .await?;
    assert_eq!(replaced.value.waits.len(), 2);
    assert_eq!(replaced.value.wait_id, Some(wid_b));
    let wid_a2 = replaced.value.waits[1].wait_id;
    assert_ne!(wid_a2, wid_a);

    // Ambiguous clear without wait id is refused; plain comment with 2 waits clears none.
    let ambig = store
        .clear_waiting(&at(&target, 230), task_id, None, Precondition::default())
        .await;
    assert!(matches!(
        ambig,
        Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
            count: 2
        }))
    ));
    store
        .add_comment_with_options(
            &at(&target, 235),
            task_id,
            CommentBody::parse("general comment")
                .map_err(|e| StoreError::Invalid(e.to_string()))?,
            CommentOptions::default(),
        )
        .await?;
    assert_eq!(store.get_item(task_id).await?.value.card.waits.len(), 2);

    // Comment with explicit clear_wait clears only that wait; non-target is forbidden.
    let bad_comment = store
        .add_comment_with_options(
            &at(&bystander, 238),
            task_id,
            CommentBody::parse("not mine").map_err(|e| StoreError::Invalid(e.to_string()))?,
            CommentOptions {
                clear_wait: Some(wid_b),
                ..CommentOptions::default()
            },
        )
        .await;
    assert!(matches!(
        bad_comment,
        Err(StoreError::Forbidden(ForbiddenReason::WaitTargetOnly))
    ));
    store
        .add_comment_with_options(
            &at(&target, 240),
            task_id,
            CommentBody::parse("answering B").map_err(|e| StoreError::Invalid(e.to_string()))?,
            CommentOptions {
                clear_wait: Some(wid_b),
                ..CommentOptions::default()
            },
        )
        .await?;
    assert_eq!(store.get_item(task_id).await?.value.card.waits.len(), 1);

    // Deliberate third-party clear requires force and records reason.
    let no_force = store
        .clear_waiting_with_options(
            &at(&bystander, 250),
            task_id,
            ClearWaiting {
                wait: Some(wid_a2),
                ..ClearWaiting::default()
            },
            Precondition::default(),
        )
        .await;
    assert!(matches!(
        no_force,
        Err(StoreError::Forbidden(
            ForbiddenReason::WaitClearRequiresForce { .. }
        ))
    ));
    store
        .clear_waiting_with_options(
            &at(&bystander, 255),
            task_id,
            ClearWaiting {
                wait: Some(wid_a2),
                force: true,
                reason: Some("reassigned".into()),
                ..ClearWaiting::default()
            },
            Precondition::default(),
        )
        .await?;
    let forced_view = store
        .get_wait_filtered(
            task_id,
            WaitFilter {
                wait: Some(wid_a2),
                ..WaitFilter::default()
            },
        )
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("forced wait missing".into()))?;
    assert_eq!(forced_view.state, WaitState::Cleared);
    assert_eq!(forced_view.clear_kind, Some(WaitClearKind::Forced));
    assert_eq!(forced_view.reason.as_deref(), Some("reassigned"));
    assert!(matches!(
        store
            .reactivate_wait(
                &at(&asker_a, 260),
                task_id,
                Some(wid_a2),
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));

    // Structured wait on a project: withdraw -> reactivate works, answer after withdraw fails,
    // and active structured answer succeeds.
    let questions = vec![WaitQuestion {
        id: "go".into(),
        header: "Launch".into(),
        question: "Proceed with release?".into(),
        context: None,
        options: vec![
            WaitOption {
                label: "Yes".into(),
                description: None,
            },
            WaitOption {
                label: "No".into(),
                description: None,
            },
        ],
        multi_select: false,
        recommended: None,
    }];
    let pre = Precondition::default();
    let structured = SetWaiting {
        agent: target_id,
        question: q("Release sign-off")?,
        questions: Some(questions),
    };
    let proj_wait = store
        .set_waiting(&at(&asker_a, 300), project_id, structured.clone(), pre)
        .await?
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("project wait_id missing".into()))?;
    store
        .clear_waiting_with_options(
            &at(&asker_a, 310),
            project_id,
            ClearWaiting {
                wait: Some(proj_wait),
                ..Default::default()
            },
            pre,
        )
        .await?;
    let ans = |wid| AnswerWait {
        wait: Some(wid),
        answers: vec![WaitAnswer {
            question_id: "go".into(),
            selected: vec![0],
            freeform: None,
        }],
    };
    assert!(matches!(
        store
            .answer_wait(
                &at(&target, 315),
                project_id,
                ans(proj_wait),
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    store
        .reactivate_wait(
            &at(&asker_a, 320),
            project_id,
            Some(proj_wait),
            Precondition::default(),
        )
        .await?;
    let answered = store
        .answer_wait(
            &at(&target, 330),
            project_id,
            ans(proj_wait),
            Precondition::default(),
        )
        .await?;
    assert_eq!(answered.value.item.waits.len(), 0);
    assert_eq!(answered.value.item.waiting_on, None);
    let done_view = store
        .get_wait_filtered(
            project_id,
            WaitFilter {
                wait: Some(proj_wait),
                ..WaitFilter::default()
            },
        )
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("answered project wait missing".into()))?;
    assert_eq!(done_view.state, WaitState::Answered);
    assert_eq!(done_view.clear_kind, Some(WaitClearKind::Answered));

    let late = store
        .set_waiting(&at(&asker_a, 331), project_id, structured, pre)
        .await?
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("project wait_id missing".into()))?;
    store
        .clear_waiting(&at(&asker_a, 332), project_id, Some(late), pre)
        .await?;
    let reply = store
        .answer_wait(&at(&target, 333), project_id, ans(late), pre)
        .await?;
    assert!(reply.value.comment.structured.is_some());
    let ask = SetWaiting {
        agent: target_id,
        question: q("Ready?")?,
        questions: None,
    };
    let owner = at(&bystander, 350);
    store
        .set_waiting(&asker_a, project_id, ask.clone(), pre)
        .await?;
    let cleared = store.clear_waiting(&owner, project_id, None, pre).await?;
    assert_eq!(cleared.value.waits, []);
    for actor in [
        board_core::ActorRef::LocalAdmin,
        board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: owner
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
    ] {
        store
            .set_waiting(&asker_a, project_id, ask.clone(), pre)
            .await?;
        let admin = WriteCtx {
            actor,
            ..owner.clone()
        };
        let cleared = store
            .clear_waiting_with_options(&admin, project_id, ClearWaiting::default(), pre)
            .await?;
        assert_eq!(cleared.value.waits, []);
    }
    for agent in [target_id, asker_b_id] {
        let next = SetWaiting {
            agent,
            ..ask.clone()
        };
        store
            .set_waiting_with_replace(&asker_a, task_id, next, None, pre)
            .await?;
    }
    assert!(matches!(
        store.set_waiting(&asker_a, task_id, ask, pre).await,
        Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
            count: 2
        }))
    ));
    Ok(())
}
