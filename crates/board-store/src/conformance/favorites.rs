use std::{sync::Arc, time::Duration};

use board_core::{
    ActorRef, AgentLookup, BoardRef, Cursor, EventTag, Fingerprint, IdempotencyKey, InboxEventBody,
    ItemId, ItemKind, ItemRef, PageRequest, PageToken, StoreId,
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
    let mut input = item_input(board, None, "Project", Position::Bottom, None, None)?;
    input.kind = ItemKind::Project;
    let extra = store.create_item(&owner, input.clone(), None).await?.value;
    let hidden_project = extra.item.id;
    let project = store.create_item(&owner, input, None).await?.value.item.id;
    let start = store.inbox_head(agent).await?;
    let shared = store.head().await?;
    let empty = store
        .list_favorites(&reader.actor, false, None, None)
        .await?;
    assert!(store.supports_favorites());
    let gaps = store.gaps();
    if ["parse_filter", "query_items", "facet_counts"]
        .iter()
        .any(|method| gaps.methods.contains(method))
    {
        assert!(gaps.features.contains(&"favorites.v1"));
    }
    assert_eq!(empty.items.len(), 0);
    assert!(empty.next.is_none());
    assert_eq!(empty.inbox_cursor, start);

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
    let one = store
        .list_favorites(&reader.actor, false, None, None)
        .await?;
    assert_eq!(one.items, [task]);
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
    let attributed = reader.actor.as_agent().ok_or(StoreError::Unauthorized)?;
    for actor in [
        ActorRef::LocalAdminOnBehalfOf {
            agent: attributed.clone(),
        },
        ActorRef::LocalAdmin,
    ] {
        let mut admin = WriteCtx {
            actor,
            ..reader.clone()
        };
        let add = store.favorite(&admin, ItemRef::Id(hidden_project)).await;
        assert!(
            matches!(add, Err(StoreError::Unauthorized)),
            "only an authenticated agent can add a favorite"
        );
        let remove = store.unfavorite(&admin, ItemRef::Id(task)).await;
        assert!(matches!(remove, Err(StoreError::Unauthorized)));
        let list = store.list_favorites(&admin.actor, false, None, None).await;
        assert_eq!(list, Err(StoreError::Unauthorized));
        admin.idempotency.clone_from(&keyed.idempotency);
        let retry = store.favorite(&admin, ItemRef::Id(project)).await;
        assert!(matches!(retry, Err(StoreError::Unauthorized)));
    }
    let invalid = ActorRef::Agent {
        agent: attributed.clone(),
        token_digest: board_core::TokenDigest::new([91; 32]),
    };
    assert_eq!(
        store.list_favorites(&invalid, false, None, None).await,
        Err(StoreError::Unauthorized)
    );
    let both = store.inbox_head(agent).await?;
    assert_eq!(added.inbox_cursor, Some(both));
    check_pages(store.as_ref(), &reader.actor, task, project, both).await?;
    let isolated = store
        .list_favorites(&owner.actor, false, None, None)
        .await?;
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
    let hidden = store
        .list_favorites(&reader.actor, false, None, None)
        .await?;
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
    let visible = store
        .list_favorites(&reader.actor, true, None, None)
        .await?;
    assert_eq!(visible.items, [project]);
    hosted_add(store.as_ref(), &reader, hidden_project).await?;
    let hosted = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("task-add")?,
            method: "favorite".into(),
            fingerprint: Fingerprint::from_bytes([12; 32]),
        }),
        ..reader.clone()
    };
    let saved = hosted_add(store.as_ref(), &hosted, task).await?;
    assert!(saved.inbox_cursor.is_some());
    let admin = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: attributed.clone(),
        },
        ..hosted.clone()
    };
    let retry = run(
        agent,
        "favorite",
        Target::Item(ItemRef::Id(task), None),
        store.lookup_scoped_idempotency(&admin),
    )
    .await;
    assert_eq!(retry, Err(StoreError::Unauthorized));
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
    let actor = &reader.actor;
    let hidden = store.list_favorites(actor, true, Some(task), None).await?;
    assert_eq!(hidden.items.len(), 0);
    assert!(matches!(
        hosted_add(store.as_ref(), &hosted, task).await,
        Err(StoreError::NotFound { .. })
    ));
    grant(destination).await?;
    let visible = store.list_favorites(actor, true, Some(task), None).await?;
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
    let page = store.list_favorites(actor, true, None, first).await?;
    assert_eq!(page.items, [task], "filter hidden favorites before paging");
    assert!(page.next.is_none());
    assert!(matches!(
        hosted_add(store.as_ref(), &hosted, task).await,
        Err(StoreError::NotFound { .. })
    ));
    grant(board).await?;
    let visible = store.list_favorites(actor, true, None, None).await?;
    let mut expected = [project, hidden_project, task];
    expected.sort_by_key(ToString::to_string);
    assert_eq!(visible.items, expected);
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

#[doc(hidden)]
pub async fn board_delete_favorites_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "delete-favorites", 1).await?.board.id;
    let owner = context(store.as_ref(), 2).await?;
    let reader = context_as(store.as_ref(), "reader", 3).await?;
    let observer = context_as(store.as_ref(), "observer", 4).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    for ctx in [&reader, &observer] {
        let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
        store
            .add_member(&owner, board, AgentLookup::Id(agent), None)
            .await?;
    }
    let first = make_item(&store, board, None, "First", 5).await?.item.id;
    let second = make_item(&store, board, None, "Second", 6).await?.item.id;
    store.set_admin_grants_only(true);
    for ctx in [&owner, &reader] {
        for item in [first, second] {
            hosted_add(store.as_ref(), ctx, item).await?;
        }
    }
    let mut recipients = Vec::new();
    for (ctx, count) in [(&owner, 1), (&reader, 1), (&observer, 0)] {
        let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
        recipients.push((agent, store.inbox_head(agent).await?, count));
    }
    run(
        owner_id,
        "delete_board",
        Target::AdminBoard(BoardRef::Id(board)),
        store.delete_board(&owner, board),
    )
    .await?;
    for (agent, before, count) in recipients {
        let events = store.inbox_after(agent, &before, 10).await?;
        assert_eq!(events.len(), count + 1, "board delete events for {agent}");
        assert!(events.iter().all(|event| event.recipient == agent));
        assert!(
            events[..count]
                .iter()
                .all(|event| matches!(event.body, InboxEventBody::FavoritesChanged {}))
        );
        assert!(matches!(
            events[count].body,
            InboxEventBody::BoardAccessEnded {}
        ));
    }
    Ok(())
}

async fn check_pages(
    store: &dyn Store,
    actor: &ActorRef,
    task: ItemId,
    project: ItemId,
    head: Cursor,
) -> CaseResult {
    assert_eq!(FavoritesPage::bounds(None, None)?, (50, None));
    let page = |limit, after| PageRequest { limit, after };
    let list = |request| store.list_favorites(actor, false, None, Some(request));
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
    let exact = store.list_favorites(actor, false, Some(task), None).await?;
    assert_eq!(exact.items, [task]);
    assert!(exact.next.is_none());
    let invalid = store.list_favorites(actor, false, Some(task), Some(page(1, None)));
    assert!(matches!(invalid.await, Err(StoreError::Invalid(_))));
    let hidden = store.list_favorites(actor, true, None, None).await?;
    assert_eq!(hidden.items.len(), 0);
    Ok(())
}
