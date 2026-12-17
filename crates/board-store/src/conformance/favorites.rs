use std::{sync::Arc, time::Duration};

use board_core::{
    ActorRef, AgentId, AgentLookup, BoardRef, Cursor, EventTag, Fingerprint, IdempotencyKey,
    InboxEventBody, ItemId, ItemKind, ItemRef, PageRequest, PageToken, StoreId,
    input::{Position, Precondition},
};
use tokio::time::timeout;

use super::{CaseResult, context, context_as, item_input, make_board, make_item};
use crate::{
    FavoritesPage, Idempotency, Store, StoreError, WriteCtx, Written,
    write_scope::{Target, run},
};

#[doc(hidden)]
pub async fn favorites_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "favorites", 1).await?.board.id;
    let owner = context(store.as_ref(), 2).await?;
    let other = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let reader = context_as(store.as_ref(), "reader", 3).await?;
    let agent = reader.actor.id().ok_or(StoreError::Unauthorized)?;
    let task = make_item(&store, board, None, "Task", 4).await?.item.id;
    let mut hidden_input = item_input(board, None, "Hidden one", Position::Bottom, None, None)?;
    hidden_input.kind = ItemKind::Project;
    let hidden_one = store
        .create_item(&owner, hidden_input, None)
        .await?
        .value
        .item
        .id;
    let mut hidden_input = item_input(board, None, "Hidden two", Position::Bottom, None, None)?;
    hidden_input.kind = ItemKind::Project;
    let hidden_two = store
        .create_item(&owner, hidden_input, None)
        .await?
        .value
        .item
        .id;
    let mut input = item_input(board, None, "Project", Position::Bottom, None, None)?;
    input.kind = ItemKind::Project;
    let project = store.create_item(&owner, input, None).await?.value.item.id;
    let start = store.inbox_head(agent).await?;
    let shared = store.head().await?;
    let empty = store.list_favorites(agent, false, None, None).await?;
    assert!(store.supports_favorites());
    assert_eq!(empty.items.len(), 0);
    assert!(empty.next.is_none());
    assert_eq!(empty.inbox_cursor, start);

    let agent_ref = reader
        .actor
        .as_agent()
        .ok_or(StoreError::Unauthorized)?
        .clone();
    for actor in [
        ActorRef::LocalAdmin,
        ActorRef::LocalAdminOnBehalfOf {
            agent: agent_ref.clone(),
        },
    ] {
        let context = WriteCtx {
            actor,
            ..reader.clone()
        };
        assert!(matches!(
            store.favorite(&context, ItemRef::Id(task)).await,
            Err(StoreError::Unauthorized)
        ));
    }

    let mut feed = store.inbox_feed();
    let add = || store.favorite(&reader, ItemRef::Id(task));
    let (first, second) = tokio::join!(add(), add());
    let writes = [first?, second?];
    let head = store.inbox_head(agent).await?;
    assert_eq!(head.seq.0, start.seq.0 + 1);
    let changes: Vec<_> = writes
        .iter()
        .filter_map(|write| write.inbox_cursor)
        .collect();
    assert_eq!(changes, [head]);
    for write in writes {
        assert_eq!(write.cursor, shared);
        assert_eq!(write.events.len(), 0);
    }
    let one = store.list_favorites(agent, false, None, None).await?;
    assert_eq!(one.items, [task]);
    for actor in [
        ActorRef::LocalAdmin,
        ActorRef::LocalAdminOnBehalfOf {
            agent: agent_ref.clone(),
        },
    ] {
        let context = WriteCtx {
            actor,
            ..reader.clone()
        };
        assert!(matches!(
            store.unfavorite(&context, ItemRef::Id(task)).await,
            Err(StoreError::Unauthorized)
        ));
    }
    assert_eq!(one.inbox_cursor, head);
    assert_eq!(store.inbox_after(agent, &start, 10).await?.len(), 1);
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("project-add")?,
            method: "favorite".into(),
            fingerprint: Fingerprint::from_bytes([11; 32]),
        }),
        ..reader.clone()
    };
    let added = store.favorite(&keyed, ItemRef::Id(project)).await?;
    assert!(!added.replayed);
    let both = store.inbox_head(agent).await?;
    assert_eq!(added.inbox_cursor, Some(both));
    check_pages(store.as_ref(), agent, task, project, both).await?;
    let isolated = store.list_favorites(other, false, None, None).await?;
    assert_eq!(isolated.items.len(), 0);
    assert_eq!(store.inbox_after(other, &start, 10).await?.len(), 0);
    assert_eq!(
        store.inbox_after(other, &head, 10).await,
        Err(StoreError::SnapshotRequired)
    );

    let remove = || store.unfavorite(&reader, ItemRef::Id(task));
    let removed = remove().await?;
    assert_eq!(remove().await?.inbox_cursor, None);
    let replay = store.favorite(&keyed, ItemRef::Id(project)).await?;
    assert!(replay.replayed);
    assert_eq!(replay.inbox_cursor, Some(both));
    assert_eq!(replay.cursor, shared);
    let end = store.inbox_head(agent).await?;
    assert_eq!(removed.inbox_cursor, Some(end));
    assert_eq!(store.head().await?, shared);
    let events = store.inbox_after(agent, &start, 10).await?;
    assert_eq!(events.len(), 3);
    assert_eq!(store.inbox_after(agent, &head, 1).await?, events[1..2]);
    assert_eq!(store.inbox_after(agent, &end, 10).await?.len(), 0);
    for (event, cursor) in events.iter().zip([head, both, end]) {
        assert_eq!(event.recipient, agent);
        assert_eq!(event.body, InboxEventBody::FavoritesChanged {});
        assert_eq!((event.seq, event.tag), (cursor.seq, cursor.tag));
        let received = timeout(Duration::from_secs(5), feed.recv())
            .await
            .map_err(|_| StoreError::Internal("missing private event".into()))?;
        assert_eq!(received, Ok(Arc::clone(event)));
    }
    assert!(
        timeout(Duration::from_millis(20), feed.recv())
            .await
            .is_err()
    );
    for invalid in [
        Cursor {
            store_id: StoreId::new(),
            ..head
        },
        Cursor {
            tag: EventTag(head.tag.0 ^ 1),
            ..head
        },
    ] {
        assert_eq!(
            store.inbox_after(agent, &invalid, 10).await,
            Err(StoreError::SnapshotRequired)
        );
    }
    let destination = make_board(&store, "destination", 5).await?.board.id;
    store.set_admin_grants_only(true);
    let hidden = store.list_favorites(agent, false, None, None).await?;
    assert_eq!(hidden.items.len(), 0);
    assert_eq!(hidden.inbox_cursor, end);
    let denied = hosted_add(store.as_ref(), &reader, task).await;
    assert!(matches!(denied, Err(StoreError::NotFound { .. })));
    let denied = run(
        agent,
        "unfavorite",
        Target::Item(ItemRef::Id(project), None),
        store.unfavorite(&reader, ItemRef::Id(project)),
    )
    .await;
    assert!(matches!(denied, Err(StoreError::NotFound { .. })));
    let grant = |target| {
        run(
            other,
            "add_member",
            Target::AdminBoard(BoardRef::Id(target)),
            store.add_member(&owner, target, AgentLookup::Id(agent), None),
        )
    };
    grant(board).await?;
    hosted_add(store.as_ref(), &reader, hidden_one).await?;
    hosted_add(store.as_ref(), &reader, hidden_two).await?;
    let visible = store.list_favorites(agent, true, None, None).await?;
    assert_eq!(visible.items, [hidden_one, hidden_two, project]);
    let hosted = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("task-add")?,
            method: "favorite".into(),
            fingerprint: Fingerprint::from_bytes([12; 32]),
        }),
        ..reader
    };
    let saved = hosted_add(store.as_ref(), &hosted, task).await?;
    assert!(saved.inbox_cursor.is_some());
    run(
        other,
        "move_item_board",
        Target::Move(ItemRef::Id(task), BoardRef::Id(destination)),
        store.move_item_board(
            &owner,
            task,
            destination,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        ),
    )
    .await?;
    let hidden = store.list_favorites(agent, true, Some(task), None).await?;
    assert_eq!(hidden.items.len(), 0);
    assert!(matches!(
        hosted_add(store.as_ref(), &hosted, task).await,
        Err(StoreError::NotFound { .. })
    ));
    grant(destination).await?;
    let visible = store.list_favorites(agent, true, Some(task), None).await?;
    assert_eq!(visible.items, [task]);
    let replay = hosted_add(store.as_ref(), &hosted, task).await?;
    assert!(replay.replayed);
    assert_eq!(replay.inbox_cursor, saved.inbox_cursor);
    run(
        other,
        "remove_member",
        Target::AdminBoard(BoardRef::Id(board)),
        store.remove_member(&owner, board, AgentLookup::Id(agent), false),
    )
    .await?;
    let first = Some(PageRequest::new(Some(1), None)?);
    let page = store.list_favorites(agent, true, None, first).await?;
    assert_eq!(page.items, [task]);
    assert!(page.next.is_none());
    assert!(matches!(
        hosted_add(store.as_ref(), &hosted, task).await,
        Err(StoreError::NotFound { .. })
    ));
    grant(board).await?;
    let visible = store.list_favorites(agent, true, None, None).await?;
    assert_eq!(visible.items, [project, task]);
    assert!(hosted_add(store.as_ref(), &hosted, task).await?.replayed);
    Ok(())
}

async fn hosted_add(store: &dyn Store, ctx: &WriteCtx, task: ItemId) -> CaseResult<Written<()>> {
    run(
        ctx.actor.id().ok_or(StoreError::Unauthorized)?,
        "favorite",
        Target::Item(ItemRef::Id(task), None),
        store.favorite(ctx, ItemRef::Id(task)),
    )
    .await
}

async fn check_pages(
    store: &dyn Store,
    agent: AgentId,
    task: ItemId,
    project: ItemId,
    head: Cursor,
) -> CaseResult {
    assert_eq!(FavoritesPage::bounds(None, None)?, (50, None));
    let page = |limit, after| PageRequest { limit, after };
    let list = |request| store.list_favorites(agent, false, None, Some(request));
    let first = list(page(1, None)).await?;
    assert_eq!(first.items, [project]);
    assert_eq!(first.inbox_cursor, head);
    assert_eq!(first.next, Some(PageToken(project.to_string())));
    let last = list(page(1, first.next)).await?;
    assert_eq!(last.items, [task]);
    assert!(last.next.is_none());
    let both = list(page(200, None)).await?;
    assert_eq!(both.items, [project, task]);
    assert!(both.next.is_none());
    let beyond = list(page(1, Some(PageToken(task.to_string())))).await?;
    assert_eq!(beyond.items.len(), 0);
    for invalid in [
        page(0, None),
        page(201, None),
        page(1, Some(PageToken("bad".into()))),
    ] {
        assert!(matches!(list(invalid).await, Err(StoreError::Invalid(_))));
    }
    let exact = store.list_favorites(agent, false, Some(task), None).await?;
    assert_eq!(exact.items, [task]);
    assert!(exact.next.is_none());
    let invalid = store.list_favorites(agent, false, Some(task), Some(page(1, None)));
    assert!(matches!(invalid.await, Err(StoreError::Invalid(_))));
    let hidden = store.list_favorites(agent, true, None, None).await?;
    assert_eq!(hidden.items.len(), 0);
    Ok(())
}
