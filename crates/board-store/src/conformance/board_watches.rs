//! Board watch storage, notification and cleanup contracts.
use super::{
    AgentId, Arc, CaseResult, EventBody, PageRequest, Position, Precondition, Store, StoreError,
    Timestamp, WriteCtx, context, context_as, item_input, make_board,
};
use crate::{EventFilter, InboxFilter};
use board_core::{
    ActorRef, AgentKind, AgentLookup, AgentName, AgentRef, BoardWatchLevel, ConflictReason,
    ItemKind, Message, NewAgent, StatusCategory, StatusMessage, SubscriptionLevel, TokenDigest,
    Topic, input::MoveTo,
};

async fn add_watcher(
    store: &dyn Store,
    board: board_core::BoardId,
    name: &str,
    level: BoardWatchLevel,
    now: i64,
) -> CaseResult<(WriteCtx, board_core::BoardWatch)> {
    let watcher = context_as(store, name, now).await?;
    store.join_board(&watcher, board).await?;
    let written = store.watch_board(&watcher, board, level).await?;
    Ok((watcher, written.value))
}

async fn item_notices(
    store: &dyn Store,
    agent: AgentId,
    item: board_core::ItemId,
) -> CaseResult<Vec<Message>> {
    Ok(store
        .list_inbox(
            agent,
            InboxFilter {
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::new(Some(500), None)?,
        )
        .await?
        .items
        .into_iter()
        .filter(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.item == Some(item))
        })
        .collect())
}

/// Watches are member-gated, evented, levelled, and omit the acting agent.
pub async fn board_watch_levels_and_membership_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "board-watch-levels", 2).await?.board;
    let (new_agent, new_watch) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-new",
        BoardWatchLevel::New,
        3,
    )
    .await?;
    let (all_agent, all_watch) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-all",
        BoardWatchLevel::All,
        4,
    )
    .await?;
    let (none_agent, none_watch) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-none",
        BoardWatchLevel::None,
        5,
    )
    .await?;
    assert_eq!(new_watch.level, BoardWatchLevel::New);
    assert_eq!(all_watch.level, BoardWatchLevel::All);
    assert_eq!(none_watch.level, BoardWatchLevel::None);
    let new_agent_id = actor_id(&new_agent)?;
    let none_agent_id = actor_id(&none_agent)?;

    let changed = store
        .watch_board(&new_agent, board.id, BoardWatchLevel::All)
        .await?;
    assert!(changed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::BoardWatchChanged {
            board_id,
            agent,
            level: Some(BoardWatchLevel::All),
        } if *board_id == board.id && agent.id == new_agent_id
    )));
    let unchanged = store
        .watch_board(&new_agent, board.id, BoardWatchLevel::All)
        .await?;
    assert!(unchanged.events.is_empty(), "an unchanged watch is a no-op");
    store
        .watch_board(&new_agent, board.id, BoardWatchLevel::New)
        .await?;

    let listed = store
        .list_board_watches(new_agent_id, PageRequest::first())
        .await?;
    assert_eq!(listed.items, [new_watch]);
    assert_eq!(
        store
            .watch_board(&new_agent, board.id, BoardWatchLevel::New)
            .await?
            .events,
        Vec::new()
    );

    let outsider = context_as(store.as_ref(), "watch-outsider", 6).await?;
    assert!(matches!(
        store
            .watch_board(&outsider, board.id, BoardWatchLevel::New)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: id })) if id == board.id
    ));

    // The board creator watches and is automatically subscribed, but its own
    // create is excluded by the default `inbox.notify_self=false` rule.
    let admin_id = admin.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .watch_board(&admin, board.id, BoardWatchLevel::New)
        .await?;
    let creator = context(store.as_ref(), 7).await?;
    let mut created_input = item_input(
        board.id,
        None,
        "watched create",
        Position::Bottom,
        None,
        None,
    )?;
    created_input.creator_level = None;
    let created = store
        .create_item(&creator, created_input, None)
        .await?
        .value
        .item;
    let creator_id = actor_id(&creator)?;
    let detail = store.get_item(created.id).await?.value;
    assert_eq!(detail.subscribers.len(), 1, "the creator is subscribed");
    let creator_subscription = detail
        .subscribers
        .into_iter()
        .find(|subscription| subscription.agent.id == creator_id)
        .map(|subscription| subscription.level);
    assert_eq!(creator_subscription, Some(SubscriptionLevel::All));
    for (agent, expected) in [
        (&new_agent, Topic::ItemCreated),
        (&all_agent, Topic::ItemCreated),
    ] {
        let messages = item_notices(
            store.as_ref(),
            agent.actor.id().ok_or(StoreError::Unauthorized)?,
            created.id,
        )
        .await?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].topic, Some(expected));
    }
    assert_eq!(
        item_notices(store.as_ref(), none_agent_id, created.id).await?,
        Vec::new()
    );
    assert_eq!(
        item_notices(store.as_ref(), admin_id, created.id).await?,
        Vec::new()
    );

    let done = store
        .list_statuses(board.id, ItemKind::Task)
        .await?
        .value
        .into_iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Internal("default Done status missing".into()))?;
    store
        .move_item(
            &admin,
            created.id,
            MoveTo {
                status: done.id,
                position: Position::Bottom,
            },
            Some(StatusMessage::parse("Shipped behind the watch flag")?),
            Precondition::default(),
        )
        .await?;
    assert!(
        item_notices(store.as_ref(), actor_id(&new_agent)?, created.id)
            .await?
            .iter()
            .all(|message| message.topic != Some(Topic::Status))
    );
    let done_notices = item_notices(store.as_ref(), actor_id(&all_agent)?, created.id)
        .await?
        .into_iter()
        .filter(|message| message.topic == Some(Topic::Status))
        .collect::<Vec<_>>();
    assert_eq!(done_notices.len(), 1);
    assert!(
        done_notices[0]
            .body
            .as_str()
            .contains("Shipped behind the watch flag"),
        "a done-move watch notice carries the mover's status message"
    );
    assert!(
        item_notices(store.as_ref(), actor_id(&none_agent)?, created.id)
            .await?
            .iter()
            .all(|message| message.topic != Some(Topic::Status))
    );
    let unwatched = store.unwatch_board(&none_agent, board.id).await?;
    assert!(unwatched.events.iter().any(|event| matches!(
        &event.body,
        EventBody::BoardWatchChanged {
            board_id,
            agent,
            level: None,
        } if *board_id == board.id && agent.id == none_agent_id
    )));
    assert_eq!(
        store
            .list_board_watches(none_agent_id, PageRequest::first())
            .await?
            .items,
        Vec::new()
    );
    assert_eq!(
        store.unwatch_board(&none_agent, board.id).await?.events,
        Vec::new()
    );
    Ok(())
}

/// Item-specific and sent addressed notices suppress the board-watch notice.
pub async fn board_watch_deduplication_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "board-watch-dedup", 10).await?.board;
    let (owner, _) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-owner",
        BoardWatchLevel::New,
        11,
    )
    .await?;
    let (subscriber, _) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-subscriber",
        BoardWatchLevel::New,
        12,
    )
    .await?;
    let (mentioned, _) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-mentioned",
        BoardWatchLevel::New,
        13,
    )
    .await?;
    let creator = context(store.as_ref(), 14).await?;
    store
        .watch_board(&creator, board.id, BoardWatchLevel::New)
        .await?;
    let creator_id = actor_id(&creator)?;
    let mut item = item_input(
        board.id,
        None,
        "created and watched",
        Position::Bottom,
        None,
        None,
    )?;
    item.owner = Some(actor_id(&owner)?);
    item.subscribers = vec![actor_id(&subscriber)?];
    item.title = board_core::ItemTitle::parse("New work for @watch-mentioned")?;
    // No explicit level selects the daemon's default creator subscription.
    item.creator_level = None;
    let created = store.create_item(&creator, item, None).await?.value.item;
    let detail = store.get_item(created.id).await?.value;
    assert_eq!(
        detail.subscribers.len(),
        3,
        "creator, named subscriber and mention"
    );
    assert!(detail.subscribers.iter().any(|subscription| {
        subscription.agent.id == creator_id && subscription.level == SubscriptionLevel::All
    }));

    for (agent, expected) in [
        (&owner, Topic::Owner),
        (&subscriber, Topic::Subscribe),
        (&mentioned, Topic::Mentioned),
    ] {
        let messages = item_notices(store.as_ref(), actor_id(agent)?, created.id).await?;
        assert_eq!(messages.len(), 1, "one notice per recipient and event");
        assert_eq!(messages[0].topic, Some(expected));
    }
    assert_eq!(
        item_notices(store.as_ref(), creator_id, created.id).await?,
        Vec::new(),
        "the creator's automatic subscription and board watch do not notify them"
    );
    Ok(())
}

/// Local-admin attribution persists the selected actor and suppresses its self-notice.
pub async fn admin_on_behalf_of_event_and_self_notice_contract(
    store: Arc<dyn Store>,
) -> CaseResult {
    let member = context(store.as_ref(), 17).await?;
    let board = make_board(&store, "admin-attribution", 18).await?.board;
    let member_id = actor_id(&member)?;
    store.join_board(&member, board.id).await?;
    store
        .watch_board(&member, board.id, BoardWatchLevel::New)
        .await?;
    let actor = ActorRef::LocalAdminOnBehalfOf {
        agent: member
            .actor
            .as_agent()
            .cloned()
            .ok_or(StoreError::Unauthorized)?,
    };
    let attributed = WriteCtx {
        actor,
        now: Timestamp(19),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let item = store
        .create_item(
            &attributed,
            item_input(
                board.id,
                None,
                "created through local administration",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let events = store
        .events_after(
            &board_core::Cursor::start(store.store_id()),
            &EventFilter {
                boards: vec![board.id],
                item: Some(item.id),
                member: None,
            },
            20,
        )
        .await?;
    let event = events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemCreated { .. }))
        .ok_or_else(|| StoreError::Internal("attributed item event missing".into()))?;
    assert_eq!(event.actor, Some(member_id));
    assert_eq!(event.actor_name, member.actor.name());
    assert_eq!(event.via, Some(board_core::EventVia::LocalAdmin));
    assert_eq!(
        item_notices(store.as_ref(), member_id, item.id).await?,
        Vec::new(),
        "the attributed actor's board watch and creator subscription do not notify them"
    );
    Ok(())
}

/// Leaving a board and a delegate's expiry remove its watches atomically.
/// (Admin removal arrives with admin member management and reuses this.)
pub async fn board_watch_membership_cleanup_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "board-watch-cleanup", 21).await?.board;

    let (leaver, _) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-leaver",
        BoardWatchLevel::New,
        22,
    )
    .await?;
    store.leave_board(&leaver, board.id).await?;
    assert_eq!(
        store
            .list_board_watches(actor_id(&leaver)?, PageRequest::first())
            .await?
            .items,
        Vec::new()
    );
    assert!(matches!(
        store
            .watch_board(&leaver, board.id, BoardWatchLevel::New)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));

    let parent = context_as(store.as_ref(), "watch-expiry-parent", 24).await?;
    let admin_ctx = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let parent_id = actor_id(&parent)?;
    let delegate_input = NewAgent {
        name: AgentName::parse("watch-expiry-delegate")?,
        parent: Some(AgentLookup::Id(parent_id)),
        ttl_secs: Some(60),
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let delegate_input = delegate_input.validate().map_err(StoreError::from)?;
    let digest = TokenDigest::new([73; 32]);
    let delegate = store
        .register_agent(&admin_ctx, delegate_input, digest)
        .await?
        .value;
    let delegate_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&delegate),
            token_digest: digest,
        },
        now: admin_ctx.now,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&delegate_ctx, board.id).await?;
    store
        .watch_board(&delegate_ctx, board.id, BoardWatchLevel::New)
        .await?;
    let expires_at = delegate
        .expires_at
        .ok_or_else(|| StoreError::Internal("delegate expiry missing".into()))?;
    assert_eq!(store.next_agent_expiry().await?, Some(expires_at));
    let expired = store
        .expire_agents(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: expires_at,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            10,
        )
        .await?;
    assert_eq!(expired.value, vec![delegate.id]);
    assert_eq!(store.next_agent_expiry().await?, None);
    assert_eq!(
        store
            .list_board_watches(delegate.id, PageRequest::first())
            .await?
            .items,
        Vec::new()
    );
    Ok(())
}

/// Concurrent creates each produce exactly one durable notice to every watcher.
pub async fn board_watch_create_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "board-watch-race", 30).await?.board;
    let (watcher, _) = add_watcher(
        store.as_ref(),
        board.id,
        "watch-race-agent",
        BoardWatchLevel::New,
        31,
    )
    .await?;
    let count = 24;
    let barrier = Arc::new(tokio::sync::Barrier::new(count));
    let mut jobs = tokio::task::JoinSet::new();
    for index in 0..count {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            let item = item_input(
                board.id,
                None,
                &format!("racing watched create {index}"),
                Position::Bottom,
                None,
                None,
            )?;
            store
                .create_item(
                    &context(
                        store.as_ref(),
                        32 + i64::try_from(index)
                            .map_err(|error| StoreError::Invalid(error.to_string()))?,
                    )
                    .await?,
                    item,
                    None,
                )
                .await
        });
    }
    while let Some(result) = jobs.join_next().await {
        result.map_err(|error| StoreError::Internal(error.to_string()))??;
    }
    let messages = store
        .list_inbox(
            actor_id(&watcher)?,
            InboxFilter {
                topic: Some(Topic::ItemCreated),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::new(Some(500), None)?,
        )
        .await?
        .items;
    assert_eq!(messages.len(), count);
    let mut items = messages
        .iter()
        .filter_map(|message| message.reference.as_ref()?.item)
        .collect::<Vec<_>>();
    items.sort_unstable();
    items.dedup();
    assert_eq!(items.len(), count, "every item has one watcher message");
    Ok(())
}

/// Creates one item as `creator`, with the write time `now`.
async fn create_at(
    store: &dyn Store,
    creator: &WriteCtx,
    board: board_core::BoardId,
    (title, now): (&str, Timestamp),
) -> CaseResult<board_core::ItemId> {
    let ctx = WriteCtx {
        now,
        ..creator.clone()
    };
    let input = item_input(board, None, title, Position::Bottom, None, None)?;
    Ok(store.create_item(&ctx, input, None).await?.value.item.id)
}

/// A board watch notice goes to a watcher that is active at the write
/// time. One tick before the expiry of the watcher it is sent. At the
/// expiry and after it, it is not, while the stored state of the agent
/// is still active.
pub async fn board_watch_expiry_boundary_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "board-watch-boundary", 2).await?.board;
    let parent = context_as(store.as_ref(), "watch-boundary-parent", 3).await?;
    let admin_ctx = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let input = NewAgent {
        name: AgentName::parse("watch-boundary-delegate")?,
        parent: Some(AgentLookup::Id(actor_id(&parent)?)),
        ttl_secs: Some(600),
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let input = input.validate().map_err(StoreError::from)?;
    let digest = TokenDigest::new([79; 32]);
    let delegate = store.register_agent(&admin_ctx, input, digest).await?.value;
    let delegate_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&delegate),
            token_digest: digest,
        },
        now: admin_ctx.now,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&delegate_ctx, board.id).await?;
    store
        .watch_board(&delegate_ctx, board.id, BoardWatchLevel::New)
        .await?;
    let expires_at = delegate
        .expires_at
        .ok_or_else(|| StoreError::Internal("delegate expiry missing".into()))?;
    let creator = context(store.as_ref(), 4).await?;

    let tick = Timestamp(expires_at.0 - 1);
    let early = create_at(store.as_ref(), &creator, board.id, ("Before", tick)).await?;
    let sent = item_notices(store.as_ref(), delegate.id, early).await?;
    assert_eq!(sent.len(), 1, "an active watcher gets the notice");
    assert_eq!(sent[0].topic, Some(Topic::ItemCreated));

    let after = Timestamp(expires_at.0 + 1_000);
    for (title, now) in [("At", expires_at), ("After", after)] {
        let late = create_at(store.as_ref(), &creator, board.id, (title, now)).await?;
        assert_eq!(
            item_notices(store.as_ref(), delegate.id, late).await?,
            Vec::new(),
            "{title}: an expired watcher gets no notice"
        );
    }
    let stored = store.get_agent(&AgentLookup::Id(delegate.id)).await?;
    assert_eq!(stored.state, board_core::AgentState::Active);
    Ok(())
}

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}
