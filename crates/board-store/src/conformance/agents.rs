use super::{CaseResult, board_input, context, context_as, item_input};
use crate::{
    AgentListQuery, EventFilter, Idempotency, InboxFilter, MemberListQuery, Store, StoreError,
    WriteCtx,
};
use board_core::{
    ActorRef, AgentKind, AgentLookup, AgentName, AgentPatch, AgentRef, AgentState, BoardId,
    ConflictReason, Cursor, EventBody, Fingerprint, IdempotencyKey, NewAgent, PageRequest,
    PresenceState, ReleaseDetail, Timestamp, TokenDigest, Topic, input::Position,
};
use std::sync::Arc;

fn new_agent(name: &str) -> Result<NewAgent, StoreError> {
    Ok(NewAgent {
        name: AgentName::parse(name)?,
        parent: None,
        ttl_secs: None,
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    })
}
fn admin() -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

/// Agent uniqueness races, indexed credentials, metadata, telemetry and pagination.
pub async fn agents_contract(store: Arc<dyn Store>) -> CaseResult {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = tokio::task::JoinSet::new();
    for index in 0..2_u8 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .register_agent(
                    &admin(),
                    new_agent(if index == 0 { "Builder" } else { "builder" })?,
                    TokenDigest::new([index; 32]),
                )
                .await
        });
    }
    let mut winner = None;
    let mut conflicts = 0;
    while let Some(result) = jobs.join_next().await {
        match result.map_err(|e| StoreError::Internal(e.to_string()))? {
            Ok(w) => {
                assert_eq!(w.events.len(), 1);
                assert_eq!(w.events[0].actor, None);
                assert_eq!(w.events[0].actor_name, "local-admin");
                assert!(matches!(
                    w.events[0].body,
                    EventBody::AgentRegistered { .. }
                ));
                winner = Some(w.value);
            }
            Err(StoreError::Conflict(ConflictReason::NameTaken)) => conflicts += 1,
            Err(e) => return Err(e),
        }
    }
    assert_eq!(conflicts, 1);
    let agent = winner.ok_or_else(|| StoreError::Internal("missing registration winner".into()))?;
    assert_eq!(agent.name.as_str(), "builder");
    let mut old_digest = None;
    for index in 0..2_u8 {
        let digest = TokenDigest::new([index; 32]);
        if store.agent_by_token(&digest).await?.is_some() {
            old_digest = Some(digest);
        }
    }
    let old_digest = old_digest.ok_or_else(|| StoreError::Internal("missing credential".into()))?;
    assert_eq!(
        store.agent_by_token(&TokenDigest::new([22; 32])).await?,
        None
    );
    assert_eq!(
        store
            .get_agent(&AgentLookup::Name(AgentName::parse("BUILDER")?))
            .await?,
        agent
    );
    let new_digest = TokenDigest::new([33; 32]);
    let rotated = store
        .rotate_agent_token(&admin(), agent.id, new_digest)
        .await?;
    assert_eq!(rotated.events.len(), 1);
    assert_eq!(store.agent_by_token(&old_digest).await?, None);
    assert_eq!(
        store.agent_by_token(&new_digest).await?,
        Some(agent.clone())
    );
    let ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: agent.id,
                name: agent.name.clone(),
                presence: None,
            },
            token_digest: new_digest,
        },
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let updated = store
        .update_agent(
            &ctx,
            agent.id,
            AgentPatch {
                display_name: Some(Some("Builder One".into())),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert_eq!(updated.events[0].actor, Some(agent.id));
    assert_eq!(updated.events[0].actor_name, "builder");
    let head = store.head().await?;
    store.touch_agent(agent.id, Timestamp(60000)).await?;
    assert_eq!(
        store.head().await?,
        head,
        "last_seen telemetry must not emit events"
    );
    assert_eq!(
        store
            .get_agent(&AgentLookup::Id(agent.id))
            .await?
            .last_seen_at,
        Some(Timestamp(60000))
    );
    store.touch_agent(agent.id, Timestamp(1)).await?;
    assert_eq!(
        store
            .get_agent(&AgentLookup::Id(agent.id))
            .await?
            .last_seen_at,
        Some(Timestamp(60000))
    );
    let disabled = store.disable_agent(&admin(), agent.id).await?;
    assert_eq!(disabled.value.state, AgentState::Disabled);
    assert_eq!(
        store.agent_by_token(&new_digest).await?.map(|a| a.state),
        Some(AgentState::Disabled)
    );
    for (i, name) in ["alpha", "zeta"].into_iter().enumerate() {
        let mut digest = [44; 32];
        digest[0] = u8::try_from(i).map_err(|e| StoreError::Internal(e.to_string()))?;
        store
            .register_agent(&admin(), new_agent(name)?, TokenDigest::new(digest))
            .await?;
    }
    let mut after = None;
    let mut names = Vec::new();
    loop {
        let page = store.list_agents(PageRequest::new(Some(1), after)?).await?;
        names.extend(page.items.into_iter().map(|a| a.name.to_string()));
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(names, vec!["alpha", "builder", "zeta"]);

    let presence_at = Timestamp::now();
    let at = |offset| Timestamp(presence_at.0 + offset);
    let after_expiry = at(70_000);
    let board_ctx = super::context(store.as_ref(), presence_at.0).await?;
    let board = store
        .create_board(&board_ctx, board_input("presence-contract", None)?)
        .await?
        .value
        .board;
    let board_agent = board_ctx
        .actor
        .as_agent()
        .ok_or_else(|| StoreError::Internal("board creator must be an agent".into()))?;
    store.touch_agent(board_agent.id, presence_at).await?;
    let identities = [
        ("presence-a-disabled", [71; 32], None),
        ("presence-b-inactive", [72; 32], None),
        ("presence-c-active", [73; 32], None),
        ("presence-d-connected", [74; 32], None),
        ("presence-e-expired", [75; 32], Some(60)),
    ];
    let mut agents = Vec::new();
    for (name, digest, ttl_secs) in identities {
        let token_digest = TokenDigest::new(digest);
        let mut input = new_agent(name)?;
        input.ttl_secs = ttl_secs;
        let registered = store
            .register_agent(
                &WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    now: at(1),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                input,
                token_digest,
            )
            .await?;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: AgentRef::from(&registered.value),
                token_digest,
            },
            now: at(1),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        store
            .join_board(&ctx, board.id)
            .await
            .map_err(|error| StoreError::Internal(format!("join {name}: {error}")))?;
        agents.push((registered.value, token_digest));
    }
    store.touch_agent(agents[2].0.id, presence_at).await?;
    store.touch_agent(agents[3].0.id, at(-59_000)).await?;
    store.disable_agent(&admin(), agents[0].0.id).await?;
    let recent_agents = vec![board_agent.id, agents[2].0.id];

    let active_page = |after| {
        Ok::<_, StoreError>(AgentListQuery {
            page: PageRequest::new(Some(1), after)?,
            parent: None,
            presence: Some(vec![PresenceState::Active]),
            board: Some(board.id),
            connected_agents: vec![agents[3].0.id],
            recent_agents: recent_agents.clone(),
            now: after_expiry,
        })
    };
    let mut active_after = None;
    let mut active_names = Vec::new();
    loop {
        let page = store
            .list_agents_filtered(active_page(active_after.clone())?)
            .await?;
        active_names.extend(page.items.into_iter().map(|agent| agent.name.to_string()));
        active_after = page.next;
        if active_after.is_none() {
            break;
        }
    }
    assert_eq!(
        active_names,
        vec![
            "board-store-conformance",
            "presence-c-active",
            "presence-d-connected"
        ],
        "presence filtering must run before name-keyset paging and include connected agents"
    );
    for (state, expected) in [
        (PresenceState::Inactive, "presence-b-inactive"),
        (PresenceState::Disabled, "presence-a-disabled"),
    ] {
        let page = store
            .list_agents_filtered(AgentListQuery {
                page: PageRequest::first(),
                parent: None,
                presence: Some(vec![state]),
                board: Some(board.id),
                connected_agents: vec![agents[3].0.id],
                recent_agents: recent_agents.clone(),
                now: after_expiry,
            })
            .await?;
        assert_eq!(
            page.items
                .iter()
                .map(|agent| agent.name.as_str())
                .collect::<Vec<_>>(),
            vec![expected]
        );
    }
    let expired_page = store
        .list_agents_filtered(AgentListQuery {
            page: PageRequest::first(),
            parent: None,
            presence: Some(vec![PresenceState::Expired]),
            board: Some(board.id),
            connected_agents: vec![agents[3].0.id],
            recent_agents: recent_agents.clone(),
            now: after_expiry,
        })
        .await?;
    assert_eq!(
        expired_page
            .items
            .iter()
            .map(|agent| agent.name.as_str())
            .collect::<Vec<_>>(),
        vec!["presence-e-expired"],
        "expiry wins even before the agent has been disabled by the expiry sweep"
    );

    let mut repeated_states = active_page(None)?;
    repeated_states.page = PageRequest::new(Some(10), None)?;
    repeated_states.presence = Some(vec![
        PresenceState::Active;
        board_core::limits::MAX_PRESENCE_FILTER_STATES
    ]);
    let repeated_page = store.list_agents_filtered(repeated_states.clone()).await?;
    assert_eq!(
        repeated_page
            .items
            .iter()
            .map(|agent| agent.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "board-store-conformance",
            "presence-c-active",
            "presence-d-connected"
        ],
        "repeated presence states collapse to one filter"
    );

    let mut too_many_states = repeated_states;
    too_many_states.presence = Some(vec![
        PresenceState::Active;
        board_core::limits::MAX_PRESENCE_FILTER_STATES + 1
    ]);
    assert!(matches!(
        store.list_agents_filtered(too_many_states).await,
        Err(StoreError::Invalid(_))
    ));

    let mut member_after = None;
    let mut member_names = Vec::new();
    loop {
        let page = store
            .list_members_with_presence(MemberListQuery {
                board: board.id,
                page: PageRequest::new(Some(1), member_after.clone())?,
                connected_agents: vec![agents[3].0.id],
                recent_agents: recent_agents.clone(),
                now: after_expiry,
                delivery_reader: crate::DeliveryReader::Nobody,
            })
            .await?;
        member_names.extend(
            page.items
                .into_iter()
                .map(|member| member.agent.name.to_string()),
        );
        member_after = page.next;
        if member_after.is_none() {
            break;
        }
    }
    assert_eq!(
        member_names,
        vec![
            "board-store-conformance",
            "presence-c-active",
            "presence-d-connected",
            "presence-b-inactive",
            "presence-a-disabled",
            "presence-e-expired",
        ],
        "member keysets include the presence state and order active members first"
    );
    let missing_board = store
        .list_members_with_presence(MemberListQuery {
            board: BoardId::new(),
            page: PageRequest::first(),
            connected_agents: Vec::new(),
            recent_agents: recent_agents.clone(),
            now: after_expiry,
            delivery_reader: crate::DeliveryReader::All,
        })
        .await;
    assert!(
        matches!(missing_board, Err(StoreError::NotFound { what: "board" })),
        "presence member listing rejects a missing board"
    );

    // The `delivery` summary uses the request time
    // (`query.now`), as presence does, never the store's clock. The expiring
    // agent has no channel before expiry and is inactive after expiry.
    for (now, state) in [
        (at(40_000), board_core::ReachState::NoChannel),
        (after_expiry, board_core::ReachState::Inactive),
    ] {
        let members = store
            .list_members_with_presence(MemberListQuery {
                board: board.id,
                page: PageRequest::new(Some(50), None)?,
                connected_agents: Vec::new(),
                recent_agents: Vec::new(),
                now,
                delivery_reader: crate::DeliveryReader::All,
            })
            .await?;
        let delivery = members
            .items
            .iter()
            .find(|member| member.agent.id == agents[4].0.id)
            .and_then(|member| member.delivery)
            .ok_or_else(|| StoreError::Internal("summary missing for All".into()))?;
        assert_eq!(delivery.state, state, "delivery state at {now:?}");
    }
    Ok(())
}

/// Delegate metadata, event attribution and expiry cleanup are store-atomic.
pub async fn delegate_expiry_contract(store: Arc<dyn Store>) -> CaseResult {
    // Writes check credential expiry at the later of `now` and the store
    // clock. The case starts at the current time.
    let now = Timestamp::now().0;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let parent_digest = TokenDigest::new([61; 32]);
    let parent = store
        .register_agent(&admin, new_agent("delegate-parent")?, parent_digest)
        .await?
        .value;
    let mut missing_parent_input = new_agent("delegate-missing-parent")?;
    missing_parent_input.parent = Some(AgentLookup::Name(AgentName::parse("not-registered")?));
    assert!(matches!(
        store
            .register_agent(&admin, missing_parent_input, TokenDigest::new([64; 32]))
            .await,
        Err(StoreError::Invalid(_))
    ));
    let inactive_parent = store
        .register_agent(
            &admin,
            new_agent("delegate-inactive-parent")?,
            TokenDigest::new([65; 32]),
        )
        .await?
        .value;
    store.disable_agent(&admin, inactive_parent.id).await?;
    let mut inactive_parent_input = new_agent("delegate-child-of-inactive")?;
    inactive_parent_input.parent = Some(AgentLookup::Id(inactive_parent.id));
    assert!(matches!(
        store
            .register_agent(&admin, inactive_parent_input, TokenDigest::new([66; 32]))
            .await,
        Err(StoreError::Invalid(_))
    ));
    let parent_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&parent),
            token_digest: parent_digest,
        },
        now: Timestamp(now + 1),
        idempotency: None,
        surface: None,
        client_session: None,
    };

    let mut first_input = new_agent("delegate-one")?;
    first_input.parent = Some(AgentLookup::Id(parent.id));
    first_input.ttl_secs = Some(60);
    let first_digest = TokenDigest::new([62; 32]);
    let first = store
        .register_agent(&admin, first_input, first_digest)
        .await?
        .value;
    let mut second_input = new_agent("delegate-two")?;
    second_input.parent = Some(AgentLookup::Name(parent.name.clone()));
    second_input.ttl_secs = Some(60);
    let second = store
        .register_agent(&admin, second_input, TokenDigest::new([63; 32]))
        .await?
        .value;
    let expires_at = Timestamp(now + 60_000);
    assert_eq!(first.parent, Some(AgentRef::from(&parent)));
    assert_eq!(first.expires_at, Some(expires_at));
    assert_eq!(
        store.next_agent_expiry().await?,
        Some(expires_at),
        "the next expiry read must include the indexed due time"
    );

    let first_page = store
        .list_agents_filtered(AgentListQuery {
            page: PageRequest {
                limit: 1,
                after: None,
            },
            parent: Some(AgentLookup::Id(parent.id)),
            presence: None,
            board: None,
            connected_agents: Vec::new(),
            recent_agents: Vec::new(),
            now: Timestamp(now),
        })
        .await?;
    assert_eq!(first_page.items[0].id, first.id);
    let next_token = first_page
        .next
        .clone()
        .ok_or_else(|| StoreError::Internal("delegate list omitted its next page".into()))?;
    let second_page = store
        .list_agents_filtered(AgentListQuery {
            page: PageRequest {
                limit: 1,
                after: Some(next_token),
            },
            parent: Some(AgentLookup::Id(parent.id)),
            presence: None,
            board: None,
            connected_agents: Vec::new(),
            recent_agents: Vec::new(),
            now: Timestamp(now),
        })
        .await?;
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(second_page.items[0].id, second.id);
    assert!(second_page.next.is_none());

    let child_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&first),
            token_digest: first_digest,
        },
        now: Timestamp(now + 2),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let attributed = store
        .update_agent(
            &child_ctx,
            first.id,
            AgentPatch {
                display_name: Some(Some("delegate profile".to_owned())),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert_eq!(attributed.events[0].actor, Some(first.id));
    assert_eq!(attributed.events[0].actor_parent, Some(parent.id));
    let persisted_events = store
        .events_after(
            &Cursor::start(store.store_id()),
            &EventFilter::default(),
            500,
        )
        .await?;
    assert!(persisted_events.iter().any(|event| {
        event.seq == attributed.cursor.seq && event.actor_parent == Some(parent.id)
    }));

    let board = store
        .create_board(&parent_ctx, board_input("delegate-expiry-contract", None)?)
        .await?
        .value;
    let member_ctx = WriteCtx {
        now: Timestamp(now + 3),
        ..child_ctx.clone()
    };
    store.join_board(&member_ctx, board.board.id).await?;
    let members = store
        .list_members(board.board.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        members
            .iter()
            .find(|member| member.agent.id == first.id)
            .and_then(|member| member.parent.as_ref()),
        Some(&AgentRef::from(&parent)),
        "member rows include the delegate's direct parent"
    );
    // Phase 10: the delegate is the only admin of a board it created; its
    // parent is a plain member there and inherits the role on expiry.
    let handoff = store
        .create_board(&member_ctx, board_input("delegate-admin-handoff", None)?)
        .await?
        .value;
    store.join_board(&parent_ctx, handoff.board.id).await?;
    let mut owned = item_input(
        board.board.id,
        None,
        "released on delegate expiry",
        Position::Bottom,
        None,
        None,
    )?;
    owned.owner = Some(first.id);
    owned.subscribers = vec![parent.id];
    let item = store
        .create_item(&parent_ctx, owned, None)
        .await?
        .value
        .item;

    let mut expired_ctx = child_ctx.clone();
    expired_ctx.now = expires_at;
    let before = store.head().await?;
    assert!(matches!(
        store
            .update_agent(
                &expired_ctx,
                first.id,
                AgentPatch {
                    display_name: Some(Some("too late".to_owned())),
                    ..AgentPatch::default()
                }
            )
            .await,
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(
        store.head().await?,
        before,
        "expiry rejection must be atomic"
    );

    let swept = store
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
    assert!(swept.value.contains(&first.id));
    assert!(swept.value.contains(&second.id));
    let release = swept.events.iter().find_map(|event| match &event.body {
        EventBody::ItemReleased {
            item: released,
            reason,
            detail,
            ..
        } if released.id == item.id => Some((reason, detail)),
        _ => None,
    });
    assert!(matches!(
        release,
        Some((
            Some(board_core::HandOffReason::AgentDisabled),
            Some(ReleaseDetail::Expired)
        ))
    ));
    let disabled = store.get_agent(&AgentLookup::Id(first.id)).await?;
    assert_eq!(disabled.state, AgentState::Disabled);
    assert_eq!(
        store.get_item(item.id).await?.value.card.owner,
        None,
        "expiry releases every owned item"
    );
    let members = store
        .list_members(board.board.id, PageRequest::first())
        .await?;
    assert!(
        !members
            .items
            .iter()
            .any(|member| member.agent.id == first.id)
    );
    let notices = store
        .list_inbox(
            parent.id,
            InboxFilter {
                unread_only: true,
                topic: Some(Topic::Owner),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert!(notices.items.iter().any(|notice| {
        notice
            .reference
            .as_ref()
            .is_some_and(|reference| reference.item == Some(item.id))
    }));
    assert!(swept.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberRoleChanged {
            agent,
            role: board_core::BoardRole::Admin,
            auto: true,
            ..
        } if agent.id == parent.id
    )));
    let handoff_members = store
        .list_members(handoff.board.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        handoff_members
            .iter()
            .map(|row| (row.agent.id, row.role))
            .collect::<Vec<_>>(),
        vec![(parent.id, board_core::BoardRole::Admin)],
        "the expired last admin hands the role to the longest-standing active member and leaves"
    );
    assert_eq!(store.next_agent_expiry().await?, None);
    Ok(())
}

/// Fixture for the write-time eligibility contract. A controlled clock
/// advances independently of the request timestamps.
#[doc(hidden)]
#[derive(Debug)]
pub struct WriteTimeExpiryCase {
    store: Arc<dyn Store>,
    clock: Option<Arc<std::sync::atomic::AtomicI64>>,
}

impl From<Arc<dyn Store>> for WriteTimeExpiryCase {
    fn from(store: Arc<dyn Store>) -> Self {
        Self { store, clock: None }
    }
}

impl From<(Arc<dyn Store>, Arc<std::sync::atomic::AtomicI64>)> for WriteTimeExpiryCase {
    fn from((store, clock): (Arc<dyn Store>, Arc<std::sync::atomic::AtomicI64>)) -> Self {
        Self {
            store,
            clock: Some(clock),
        }
    }
}

/// Checks credential expiry, admin eligibility, member adds and delegate
/// parents. A controlled clock checks the write time with stale requests.
/// The sweep hands an expired sole admin's role to an active member.
pub async fn write_time_expiry_contract(fixture: impl Into<WriteTimeExpiryCase>) -> CaseResult {
    use std::sync::atomic::Ordering;

    use board_core::{BoardRef, BoardRole, input::BoardPatch};

    use crate::write_scope::{Target, run as scoped};

    let WriteTimeExpiryCase { store, clock } = fixture.into();
    let mut start = Timestamp::now();
    if let Some(clock) = &clock {
        start.0 += 60_000;
        clock.store(start.0, Ordering::Relaxed);
    }
    let mut owner = context_as(store.as_ref(), "write-time-owner", start.0).await?;
    let member = context_as(store.as_ref(), "write-time-member", start.0).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let member_id = member.actor.id().ok_or(StoreError::Unauthorized)?;
    let mut local = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: start,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut input = new_agent("write-time-delegate")?;
    input.parent = Some(AgentLookup::Id(owner_id));
    input.ttl_secs = Some(600);
    let digest = TokenDigest::new([67; 32]);
    let delegate = store.register_agent(&local, input, digest).await?.value;
    let expires_at = delegate
        .expires_at
        .ok_or_else(|| StoreError::Internal("delegate expiry missing".into()))?;
    let mut delegate_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&delegate),
            token_digest: digest,
        },
        ..local.clone()
    };
    // The owner has the delegate as a backup admin. The delegate is the
    // only admin of the board it creates.
    let shared = store
        .create_board(&owner, board_input("write-time-shared", None)?)
        .await?
        .value
        .board
        .id;
    store
        .add_member(
            &owner,
            shared,
            AgentLookup::Id(delegate.id),
            Some(BoardRole::Admin),
        )
        .await?;
    let handoff = store
        .create_board(&delegate_ctx, board_input("write-time-handoff", None)?)
        .await?
        .value
        .board
        .id;
    store.join_board(&member, handoff).await?;
    let third = store
        .create_board(&owner, board_input("write-time-third", None)?)
        .await?
        .value
        .board
        .id;
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("write-time-replay")?,
            method: "update_board".into(),
            fingerprint: Fingerprint::from_bytes([69; 32]),
        }),
        ..delegate_ctx.clone()
    };
    store.set_admin_grants_only(true);
    let target = || Target::Board(BoardRef::Id(handoff));
    scoped(
        delegate.id,
        "update_board",
        target(),
        store.update_board(&keyed, handoff, BoardPatch::default()),
    )
    .await?;
    let lookup = |ctx| {
        scoped(
            delegate.id,
            "update_board",
            target(),
            store.lookup_scoped_idempotency(ctx),
        )
    };
    assert!(lookup(&keyed).await?.is_some());
    let future = WriteCtx {
        now: expires_at,
        ..keyed.clone()
    };
    assert!(matches!(
        lookup(&future).await,
        Err(StoreError::Unauthorized)
    ));
    if let Some(clock) = clock {
        clock.store(expires_at.0, Ordering::Relaxed);
        let expired = lookup(&keyed).await;
        assert!(
            matches!(expired, Err(StoreError::Unauthorized)),
            "scoped replay checks the store clock"
        );
    } else {
        local.now = expires_at;
        owner.now = expires_at;
        delegate_ctx.now = expires_at;
    }
    store.set_admin_grants_only(false);

    let before = store.head().await?;
    let shared_members = store.list_members(shared, PageRequest::first()).await?;
    let handoff_members = store.list_members(handoff, PageRequest::first()).await?;
    let late = store
        .update_agent(
            &delegate_ctx,
            delegate.id,
            AgentPatch {
                display_name: Some(Some("too late".to_owned())),
                ..AgentPatch::default()
            },
        )
        .await;
    assert!(
        matches!(late, Err(StoreError::Unauthorized)),
        "a delegate write after its expiry: {late:?}"
    );
    let demoted = store
        .set_member_role(&owner, shared, AgentLookup::Id(owner_id), BoardRole::Member)
        .await;
    assert!(
        matches!(&demoted, Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == shared),
        "an expired backup admin is not an active admin: {demoted:?}"
    );
    let removed = store
        .remove_member(&local, handoff, AgentLookup::Id(delegate.id), false)
        .await;
    assert!(
        matches!(&removed, Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == handoff),
        "an expired sole admin keeps its role until the sweep: {removed:?}"
    );
    let demoted = store
        .set_member_role(
            &local,
            handoff,
            AgentLookup::Id(delegate.id),
            BoardRole::Member,
        )
        .await;
    assert!(
        matches!(&demoted, Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == handoff),
        "an expired sole admin keeps its role until the sweep: {demoted:?}"
    );
    let added = store
        .add_member(&owner, third, AgentLookup::Id(delegate.id), None)
        .await;
    assert!(
        matches!(added, Err(StoreError::Invalid(_))),
        "an expired agent is not added: {added:?}"
    );
    let mut child = new_agent("write-time-child")?;
    child.parent = Some(AgentLookup::Id(delegate.id));
    child.ttl_secs = Some(60);
    let registered = store
        .register_agent(&local, child, TokenDigest::new([68; 32]))
        .await;
    assert!(
        matches!(registered, Err(StoreError::Invalid(_))),
        "an expired agent is not a parent: {registered:?}"
    );
    assert_eq!(
        store.head().await?,
        before,
        "refused writes append no event"
    );
    assert_eq!(
        store.list_members(shared, PageRequest::first()).await?,
        shared_members
    );
    assert_eq!(
        store.list_members(handoff, PageRequest::first()).await?,
        handoff_members
    );

    let swept = store
        .expire_agents(
            &WriteCtx {
                now: expires_at,
                ..local
            },
            10,
        )
        .await?;
    assert!(swept.value.contains(&delegate.id));
    let handoff_roles = store
        .list_members(handoff, PageRequest::first())
        .await?
        .items
        .iter()
        .map(|row| (row.agent.id, row.role))
        .collect::<Vec<_>>();
    assert_eq!(
        handoff_roles,
        vec![(member_id, BoardRole::Admin)],
        "the sweep hands the sole admin role to the active member"
    );
    Ok(())
}

/// A member resolves and reads a board by ID, slug, or alias. A member can
/// also list the board's agents. Each read checks membership in its snapshot.
pub async fn member_board_reads_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{BoardPatch, BoardRef};

    let owner = context_as(store.as_ref(), "reads-owner", 1).await?;
    let member = context_as(store.as_ref(), "reads-member", 2).await?;
    let outsider = context_as(store.as_ref(), "reads-outsider", 3).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let member_id = member.actor.id().ok_or(StoreError::Unauthorized)?;
    let outsider_id = outsider.actor.id().ok_or(StoreError::Unauthorized)?;
    let board = store
        .create_board(&owner, board_input("reads-first", None)?)
        .await?
        .value
        .board
        .id;
    store
        .update_board(
            &owner,
            board,
            BoardPatch {
                slug: Some("reads-board".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    store.join_board(&member, board).await?;
    let mut delegate = new_agent("reads-delegate")?;
    delegate.parent = Some(AgentLookup::Id(owner_id));
    let delegate = store
        .register_agent(&admin(), delegate, TokenDigest::new([69; 32]))
        .await?
        .value;
    store
        .add_member(&owner, board, AgentLookup::Id(delegate.id), None)
        .await?;

    let references: [BoardRef; 3] = [
        BoardRef::Id(board),
        "reads-board".parse()?,
        "reads-first".parse()?,
    ];
    let expected = store.get_board(board).await?;
    for reference in &references {
        assert_eq!(
            store.resolve_board_for_member(reference, member_id).await?,
            board
        );
        assert!(matches!(
            store.resolve_board_for_member(reference, outsider_id).await,
            Err(StoreError::NotFound { what: "board" })
        ));
        assert_eq!(
            store.get_board_scoped(reference, member_id).await?,
            expected
        );
        assert!(matches!(
            store.get_board_scoped(reference, outsider_id).await,
            Err(StoreError::NotFound { what: "board" })
        ));
    }
    let unknown = "reads-unknown".parse()?;
    assert!(matches!(
        store.resolve_board_for_member(&unknown, member_id).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert!(matches!(
        store.get_board_scoped(&unknown, member_id).await,
        Err(StoreError::NotFound { what: "board" })
    ));

    let query =
        |parent: Option<AgentLookup>, after: Option<board_core::PageToken>| AgentListQuery {
            page: PageRequest { limit: 2, after },
            parent,
            presence: None,
            board: Some(board),
            connected_agents: Vec::new(),
            recent_agents: Vec::new(),
            now: Timestamp(4),
        };
    let names = |page: &board_core::Page<board_core::Agent>| {
        page.items
            .iter()
            .map(|agent| agent.name.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let first = store
        .list_agents_filtered_scoped(query(None, None), Some(member_id))
        .await?;
    assert_eq!(names(&first), ["reads-delegate", "reads-member"]);
    let next = first
        .next
        .clone()
        .ok_or_else(|| StoreError::Internal("the agent page has no next page".into()))?;
    let second = store
        .list_agents_filtered_scoped(query(None, Some(next)), Some(member_id))
        .await?;
    assert_eq!(names(&second), ["reads-owner"]);
    assert!(second.next.is_none());
    let delegates = store
        .list_agents_filtered_scoped(
            query(Some(AgentLookup::Id(owner_id)), None),
            Some(member_id),
        )
        .await?;
    assert_eq!(names(&delegates), ["reads-delegate"]);
    assert!(matches!(
        store
            .list_agents_filtered_scoped(query(None, None), Some(outsider_id))
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert_eq!(
        names(
            &store
                .list_agents_filtered_scoped(query(None, None), None)
                .await?
        ),
        names(&first)
    );

    // A removed member reads the board as not found.
    store
        .remove_member(&owner, board, AgentLookup::Id(member_id), false)
        .await?;
    assert!(matches!(
        store
            .resolve_board_for_member(&BoardRef::Id(board), member_id)
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert!(matches!(
        store
            .list_agents_filtered_scoped(query(None, None), Some(member_id))
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    Ok(())
}

/// An idempotency key belongs to its agent, and board projections preserve identity.
pub async fn identity_attribution_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context(store.as_ref(), 10).await?;
    let b = super::context_as(store.as_ref(), "second", 11).await?;
    let key = IdempotencyKey::parse("same-key")?;
    let mut first = a.clone();
    first.idempotency = Some(Idempotency {
        key: key.clone(),
        method: "create_board".into(),
        fingerprint: Fingerprint::from_bytes([1; 32]),
    });
    let mut second = b.clone();
    second.idempotency = first.idempotency.clone();
    let p1 = store
        .create_board(&first, board_input("one", None)?)
        .await?;
    let p2 = store
        .create_board(&second, board_input("two", None)?)
        .await?;
    assert_ne!(p1.value.board.id, p2.value.board.id);
    assert!(!p2.replayed);
    let replay = store
        .create_board(&first, board_input("one", None)?)
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.value, p1.value);
    for (ctx, expected) in [(&first, p1.value.board.id), (&second, p2.value.board.id)] {
        let id = ctx
            .actor
            .id()
            .ok_or_else(|| StoreError::Internal("agent required".into()))?;
        let stored = store
            .lookup_idempotency(
                id,
                &key,
                "create_board",
                &Fingerprint::from_bytes([1; 32]),
                Timestamp(12),
            )
            .await?
            .ok_or_else(|| StoreError::Internal("result missing".into()))?;
        assert_eq!(stored.value["board"]["id"], expected.to_string());
    }
    let created = store
        .create_item(
            &a,
            item_input(
                p1.value.board.id,
                None,
                "Identity",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?;
    let identity = a
        .actor
        .as_agent()
        .ok_or_else(|| StoreError::Internal("agent required".into()))?;
    assert_eq!(&created.value.item.created_by, identity);
    let comment = store
        .add_comment(
            &a,
            created.value.item.id,
            board_core::CommentBody::parse("progress")?,
            board_core::CommentKind::Comment,
            None,
            board_core::Precondition::default(),
        )
        .await?;
    assert_eq!(&comment.value.comment.author, identity);
    let events = store
        .events_after(
            &Cursor::start(store.store_id()),
            &EventFilter {
                boards: vec![p1.value.board.id],
                item: None,
                member: None,
            },
            500,
        )
        .await?;
    assert!(
        events
            .iter()
            .all(|e| e.actor == Some(identity.id) && e.actor_name == identity.name.as_str())
    );
    Ok(())
}

/// Credentials are revalidated in the write transaction, before effects or replay.
pub async fn stale_credential_writes_contract(store: Arc<dyn Store>) -> CaseResult {
    for disable in [false, true] {
        let name = if disable {
            "stale-disabled"
        } else {
            "stale-rotated"
        };
        let old_digest = TokenDigest::new([if disable { 101 } else { 102 }; 32]);
        let new_digest = TokenDigest::new([if disable { 201 } else { 202 }; 32]);
        let registered = store
            .register_agent(&admin(), new_agent(name)?, old_digest)
            .await?
            .value;
        // This is the identity an HTTP request captured before revocation.
        let authenticated = store
            .agent_by_token(&old_digest)
            .await?
            .ok_or_else(|| StoreError::Internal("authentication fixture missing".into()))?;
        let actor = ActorRef::Agent {
            agent: AgentRef::from(&authenticated),
            token_digest: old_digest,
        };
        let mut ctx = WriteCtx {
            actor,
            now: Timestamp(2),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let key = IdempotencyKey::parse(name)?;
        let fingerprint = Fingerprint::from_bytes([77; 32]);
        ctx.idempotency = Some(Idempotency {
            key: key.clone(),
            method: "create_board".into(),
            fingerprint: fingerprint.clone(),
        });
        let original = store.create_board(&ctx, board_input(name, None)?).await?;
        if disable {
            store.disable_agent(&admin(), registered.id).await?;
        } else {
            store
                .rotate_agent_token(&admin(), registered.id, new_digest)
                .await?;
        }
        let before = store.head().await?;
        let boards = store.list_boards(PageRequest::first(), None).await?;
        let current_agent = store.get_agent(&AgentLookup::Id(registered.id)).await?;
        // A stored result must not bypass the transactional credential check.
        let replay = store.create_board(&ctx, board_input(name, None)?).await;
        assert!(
            matches!(replay, Err(StoreError::Unauthorized)),
            "revoked credentials replayed a mutation"
        );
        ctx.idempotency = None;
        let fresh = store
            .create_board(&ctx, board_input(&format!("{name}-new"), None)?)
            .await;
        assert!(
            matches!(fresh, Err(StoreError::Unauthorized)),
            "revoked credentials created a board"
        );
        let profile = store
            .update_agent(
                &ctx,
                registered.id,
                AgentPatch {
                    display_name: Some(Some("forbidden".into())),
                    ..AgentPatch::default()
                },
            )
            .await;
        assert!(
            matches!(profile, Err(StoreError::Unauthorized)),
            "revoked credentials changed their profile"
        );
        let attempted_digest = TokenDigest::new([if disable { 211 } else { 212 }; 32]);
        let rotation = store
            .rotate_agent_token(&ctx, registered.id, attempted_digest)
            .await;
        assert!(
            matches!(rotation, Err(StoreError::Unauthorized)),
            "revoked credentials rotated themselves"
        );
        assert_eq!(store.agent_by_token(&attempted_digest).await?, None);
        // Neither board state, agent state, the event log nor the ledger changed.
        assert_eq!(store.head().await?, before);
        assert_eq!(store.list_boards(PageRequest::first(), None).await?, boards);
        assert_eq!(
            store.get_agent(&AgentLookup::Id(registered.id)).await?,
            current_agent
        );
        let stored = store
            .lookup_idempotency(
                registered.id,
                &key,
                "create_board",
                &fingerprint,
                Timestamp(3),
            )
            .await?
            .ok_or_else(|| StoreError::Internal("original retry result lost".into()))?;
        assert_eq!(stored.cursor, original.cursor);
        let missing_key = IdempotencyKey::parse(&format!("{name}-new"))?;
        ctx.idempotency = Some(Idempotency {
            key: missing_key.clone(),
            method: "create_board".into(),
            fingerprint: fingerprint.clone(),
        });
        let new_key_write = store
            .create_board(&ctx, board_input(&format!("{name}-new"), None)?)
            .await;
        assert!(matches!(new_key_write, Err(StoreError::Unauthorized)));
        assert_eq!(
            store
                .lookup_idempotency(
                    registered.id,
                    &missing_key,
                    "create_board",
                    &fingerprint,
                    Timestamp(3)
                )
                .await?,
            None
        );
        if !disable {
            let fresh_ctx = WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&registered),
                    token_digest: new_digest,
                },
                now: Timestamp(4),
                idempotency: None,
                surface: None,
                client_session: None,
            };
            store
                .create_board(&fresh_ctx, board_input(&format!("{name}-valid"), None)?)
                .await?;
        }
    }
    Ok(())
}

/// Filters board listings to the caller's memberships before pagination.
#[doc(hidden)]
pub async fn list_boards_member_filter_contract(store: Arc<dyn Store>) -> CaseResult {
    let first_actor = context_as(store.as_ref(), "board-list-member-first", 1).await?;
    let second_actor = context_as(store.as_ref(), "board-list-member-second", 2).await?;
    let second = store
        .create_board(&second_actor, board_input("a-board-list-outsider", None)?)
        .await?
        .value
        .board;
    let first = store
        .create_board(&first_actor, board_input("z-board-list-member", None)?)
        .await?
        .value
        .board;

    let all = store.list_boards(PageRequest::first(), None).await?.items;
    assert!(all.iter().any(|board| board.id == first.id));
    assert!(all.iter().any(|board| board.id == second.id));

    let first_memberships = store
        .list_boards(
            PageRequest {
                limit: 1,
                after: None,
            },
            Some(first_actor.actor.id().ok_or(StoreError::Unauthorized)?),
        )
        .await?
        .items;
    assert_eq!(
        first_memberships
            .iter()
            .map(|board| board.id)
            .collect::<Vec<_>>(),
        [first.id]
    );
    Ok(())
}

/// `agents_sharing_a_board` returns the targets that are a
/// member of a board of which the caller is also a member. A member page
/// carries a member's `delivery` summary only for a reader that may read it
/// (the local administrator, or an agent that shares a board with the
/// member), and the plain member list carries none.
pub async fn agents_sharing_a_board_contract(store: Arc<dyn Store>) -> CaseResult {
    exercise_shared_board_members(store, true).await
}

/// Board sharing and summary visibility for members without delivery channels.
pub async fn shared_board_members_contract(store: Arc<dyn Store>) -> CaseResult {
    exercise_shared_board_members(store, false).await
}

async fn exercise_shared_board_members(store: Arc<dyn Store>, with_channel: bool) -> CaseResult {
    use crate::DeliveryReader;
    use board_core::{DeliveryReach, ReachState};
    use std::collections::HashSet;
    let caller = context_as(store.as_ref(), "share-caller", 1).await?;
    let first_peer = context_as(store.as_ref(), "share-peer-one", 1).await?;
    let second_peer = context_as(store.as_ref(), "share-peer-two", 1).await?;
    let outsider = context_as(store.as_ref(), "share-outsider", 1).await?;
    let loner = context_as(store.as_ref(), "share-loner", 1).await?;
    let id = |ctx: &WriteCtx| ctx.actor.id().ok_or(StoreError::Unauthorized);
    let (caller_id, first_id, second_id, outsider_id, loner_id) = (
        id(&caller)?,
        id(&first_peer)?,
        id(&second_peer)?,
        id(&outsider)?,
        id(&loner)?,
    );
    let everyone = [caller_id, first_id, second_id, outsider_id, loner_id];

    // No board yet: nobody shares one, not even the caller with itself.
    assert!(
        store
            .agents_sharing_a_board(caller_id, &everyone)
            .await?
            .is_empty()
    );

    // The caller shares the first board with one peer and the second board
    // with the other; the outsider is a member of a board without the caller.
    let first = store
        .create_board(&caller, board_input("share-first", None)?)
        .await?
        .value;
    store.join_board(&first_peer, first.board.id).await?;
    let second = store
        .create_board(&second_peer, board_input("share-second", None)?)
        .await?
        .value;
    store.join_board(&caller, second.board.id).await?;
    store
        .create_board(&outsider, board_input("share-outside", None)?)
        .await?;

    let shared = store.agents_sharing_a_board(caller_id, &everyone).await?;
    assert_eq!(shared, HashSet::from([caller_id, first_id, second_id]));
    // Only the requested targets are returned.
    assert_eq!(
        store
            .agents_sharing_a_board(caller_id, &[second_id, outsider_id])
            .await?,
        HashSet::from([second_id])
    );
    assert!(
        store
            .agents_sharing_a_board(caller_id, &[])
            .await?
            .is_empty()
    );
    // The relation is symmetric; an agent with no board shares none.
    assert_eq!(
        store
            .agents_sharing_a_board(first_id, &[caller_id, second_id])
            .await?,
        HashSet::from([caller_id])
    );
    assert!(
        store
            .agents_sharing_a_board(loner_id, &everyone)
            .await?
            .is_empty()
    );
    assert!(
        store
            .agents_sharing_a_board(outsider_id, &[caller_id, first_id, second_id])
            .await?
            .is_empty()
    );
    // A member that leaves no longer shares that board.
    store.leave_board(&first_peer, first.board.id).await?;
    assert_eq!(
        store
            .agents_sharing_a_board(caller_id, &[first_id, second_id])
            .await?,
        HashSet::from([second_id])
    );

    if with_channel {
        // Member lists carry the summary of each member's channels.
        store
            .update_agent(
                &admin(),
                second_id,
                AgentPatch {
                    delivery_channels: Some(vec![board_core::DeliveryChannelRegistration::Exec {
                        argv: vec!["/unused/share-relay".to_owned()],
                        cwd: None,
                        timeout_secs: 30,
                        env: vec![],
                        content: board_core::DeliveryContent::Notice,
                        escalate_to: None,
                    }]),
                    ..AgentPatch::default()
                },
            )
            .await?;
    }
    let no_channel = Some(DeliveryReach {
        reachable: false,
        state: ReachState::NoChannel,
        last: None,
    });
    let peer_reach = if with_channel {
        Some(DeliveryReach {
            reachable: true,
            state: ReachState::Ok,
            last: None,
        })
    } else {
        no_channel
    };
    // The plain member list has no reader, so no member has a summary.
    let members = store
        .list_members(second.board.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(members.len(), 2);
    assert!(members.iter().all(|member| member.delivery.is_none()));

    // Each member's summary as `reader` reads the page.
    let second_board = second.board.id;
    let summaries = |reader: DeliveryReader| {
        let store = Arc::clone(&store);
        async move {
            let page = store
                .list_members_with_presence(MemberListQuery {
                    board: second_board,
                    page: PageRequest::first(),
                    connected_agents: Vec::new(),
                    recent_agents: Vec::new(),
                    now: Timestamp(10),
                    delivery_reader: reader,
                })
                .await?;
            assert_eq!(page.items.len(), 2);
            let of = |id| {
                page.items
                    .iter()
                    .find(|member| member.agent.id == id)
                    .map(|member| member.delivery)
                    .ok_or_else(|| StoreError::Internal("member missing".into()))
            };
            Ok::<_, StoreError>((of(caller_id)?, of(second_id)?))
        }
    };
    // The local administrator reads every member's summary.
    assert_eq!(
        summaries(DeliveryReader::All).await?,
        (no_channel, peer_reach)
    );
    // No reader: none.
    assert_eq!(summaries(DeliveryReader::Nobody).await?, (None, None));
    // A member of the board reads every member's summary.
    assert_eq!(
        summaries(DeliveryReader::SharedWith(caller_id)).await?,
        (no_channel, peer_reach)
    );
    // A reader that is not a member of the board, and shares no board with
    // either member, reads none (the first peer left the only board it
    // shared with the caller).
    for stranger in [first_id, outsider_id, loner_id] {
        assert_eq!(
            summaries(DeliveryReader::SharedWith(stranger)).await?,
            (None, None)
        );
    }
    // A reader that shares another board with one member only reads only
    // that member's summary.
    store.join_board(&outsider, first.board.id).await?;
    assert_eq!(
        summaries(DeliveryReader::SharedWith(outsider_id)).await?,
        (no_channel, None)
    );
    // When it leaves that board, it reads none again.
    store.leave_board(&outsider, first.board.id).await?;
    assert_eq!(
        summaries(DeliveryReader::SharedWith(outsider_id)).await?,
        (None, None)
    );
    Ok(())
}
