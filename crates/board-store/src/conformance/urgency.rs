//! Typed delivery urgency in shadow mode: the urgent-sender
//! guard, the recipient role and urgency stored with each message, the
//! `role_changed` notice and the read-only delivery report.
use super::{
    Arc, CaseResult, CommentBody, CommentKind, MoveTo, NewItem, PageRequest, Position,
    Precondition, StatusCategory, Store, StoreError, Timestamp, WriteCtx, context, context_as,
    item_input, make_board, make_item,
};
use crate::{ForbiddenReason, InboxFilter, SendMessage};
use board_core::{
    ActorRef, AgentId, AgentKind, AgentLookup, AgentName, AgentRef, BoardRole, DeliveryReportRow,
    DeliverySettingsPatch, Message, MessageBody, MessageKind, NewAgent, RecipientRole,
    SettingsPatch, TokenDigest, Topic, Urgency,
};

const SECRET: &str = "urgency-secret-marker";

fn id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    }
}

fn direct(recipient: AgentId, urgent: bool) -> CaseResult<SendMessage> {
    Ok(SendMessage {
        recipients: vec![recipient],
        subject: None,
        body: MessageBody::parse(SECRET)?,
        reference: None,
        urgent,
    })
}

fn urgent_senders(names: &[&str]) -> CaseResult<SettingsPatch> {
    Ok(SettingsPatch {
        delivery: DeliverySettingsPatch {
            urgent_senders: Some(
                names
                    .iter()
                    .map(|name| AgentName::parse(name))
                    .collect::<Result<_, _>>()?,
            ),
            ..DeliverySettingsPatch::default()
        },
        ..SettingsPatch::default()
    })
}

async fn inbox(store: &dyn Store, agent: AgentId) -> CaseResult<Vec<Message>> {
    Ok(store
        .list_inbox(agent, InboxFilter::default(), PageRequest::first())
        .await?
        .items)
}

fn row(rows: &[DeliveryReportRow], topic: Option<Topic>, urgency: Urgency) -> DeliveryReportRow {
    rows.iter()
        .find(|row| row.topic == topic && row.urgency == Some(urgency))
        .cloned()
        .unwrap_or(DeliveryReportRow {
            topic,
            urgency: Some(urgency),
            notices: 0,
            with_item: 0,
            acted: 0,
        })
}

/// Only the agents in `delivery.urgent_senders` may send an urgent message,
/// also through the local administrator on their behalf, and that refusal
/// comes before the recipient check; every message stores its recipient role
/// and urgency; `set_member_role` notifies the member (only on a real
/// change); a recipient with two roles keeps
/// one notice with the most urgent role; the delivery report is read-only,
/// counts what recipients acted on and holds no text.
pub async fn delivery_urgency_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let statuses = make_board(&store, "urgency", 10).await?;
    let board = statuses.board.id;
    let creator = context(store.as_ref(), 10).await?;
    let lead = context_as(store.as_ref(), "urgency-lead", 11).await?;
    let worker = context_as(store.as_ref(), "urgency-worker", 12).await?;
    store.join_board(&lead, board).await?;
    store.join_board(&worker, board).await?;
    let human_digest = TokenDigest::new([77; 32]);
    let human = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("urgency-human")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Human,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            human_digest,
        )
        .await?
        .value;
    let human = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: human.id,
                name: human.name,
                presence: None,
            },
            token_digest: human_digest,
        },
        ..admin.clone()
    };

    // The urgent-sender guard (security): refused before anything is written.
    let unread = store.unread_count(id(&worker)?).await?;
    assert!(matches!(
        store
            .send_message(&at(&lead, 13), direct(id(&worker)?, true)?)
            .await,
        Err(StoreError::Forbidden(ForbiddenReason::UrgentSenderRequired))
    ));
    assert_eq!(store.unread_count(id(&worker)?).await?, unread);
    // Only the local administrator changes the list: not a human, not an agent.
    for ctx in [&human, &lead] {
        assert!(matches!(
            store
                .set_settings(ctx, urgent_senders(&["urgency-lead"])?)
                .await,
            Err(StoreError::LocalAdminRequired)
        ));
    }
    assert_eq!(
        store.get_settings().await?.value.delivery.urgent_senders,
        Vec::<AgentName>::new()
    );
    let settings = store
        .set_settings(&admin, urgent_senders(&["urgency-lead"])?)
        .await?
        .value;
    assert_eq!(
        settings.delivery.urgent_senders,
        vec![AgentName::parse("urgency-lead")?]
    );
    let sent = store
        .send_message(&at(&lead, 14), direct(id(&worker)?, true)?)
        .await?;
    let plain = store
        .send_message(&at(&lead, 15), direct(id(&worker)?, false)?)
        .await?;
    // An agent outside the list stays refused.
    assert!(matches!(
        store
            .send_message(&at(&worker, 16), direct(id(&lead)?, true)?)
            .await,
        Err(StoreError::Forbidden(ForbiddenReason::UrgentSenderRequired))
    ));
    // The local administrator on behalf of an agent: urgent only for an
    // agent in the list.
    let on_behalf = |ctx: &WriteCtx| -> CaseResult<WriteCtx> {
        Ok(WriteCtx {
            actor: ActorRef::LocalAdminOnBehalfOf {
                agent: ctx
                    .actor
                    .as_agent()
                    .cloned()
                    .ok_or(StoreError::Unauthorized)?,
            },
            now: Timestamp(16),
            ..admin.clone()
        })
    };
    let for_lead = store
        .send_message(&on_behalf(&lead)?, direct(id(&worker)?, true)?)
        .await?;
    assert_eq!(for_lead.value.ids.len(), 1);
    let unread_lead = store.unread_count(id(&lead)?).await?;
    assert!(matches!(
        store
            .send_message(&on_behalf(&worker)?, direct(id(&lead)?, true)?)
            .await,
        Err(StoreError::Forbidden(ForbiddenReason::UrgentSenderRequired))
    ));
    // An unlisted sender to an unknown recipient: the urgency refusal, not
    // the recipient error.
    assert!(matches!(
        store
            .send_message(&at(&worker, 16), direct(AgentId::new(), true)?)
            .await,
        Err(StoreError::Forbidden(ForbiddenReason::UrgentSenderRequired))
    ));
    assert_eq!(store.unread_count(id(&lead)?).await?, unread_lead);
    let messages = inbox(store.as_ref(), id(&worker)?).await?;
    let urgent = messages
        .iter()
        .find(|message| message.id == sent.value.ids[0])
        .ok_or(StoreError::NotFound { what: "message" })?;
    assert!(urgent.urgent);
    assert_eq!(urgent.role, Some(RecipientRole::Direct));
    assert_eq!(urgent.urgency, Some(Urgency::Immediate));
    let plain = messages
        .iter()
        .find(|message| message.id == plain.value.ids[0])
        .ok_or(StoreError::NotFound { what: "message" })?;
    assert!(!plain.urgent);
    assert_eq!(plain.urgency, Some(Urgency::Immediate));

    // `role_changed` (delivery lanes) goes to the affected member
    // only, and only on a real change: the second call keeps the role.
    store
        .set_member_role(
            &at(&creator, 17),
            board,
            AgentLookup::Id(id(&worker)?),
            BoardRole::Admin,
        )
        .await?;
    store
        .set_member_role(
            &at(&creator, 18),
            board,
            AgentLookup::Id(id(&worker)?),
            BoardRole::Admin,
        )
        .await?;
    let role_changed = inbox(store.as_ref(), id(&worker)?)
        .await?
        .into_iter()
        .filter(|message| message.topic == Some(Topic::RoleChanged))
        .collect::<Vec<_>>();
    assert_eq!(role_changed.len(), 1);
    assert_eq!(role_changed[0].kind, MessageKind::Notification);
    assert_eq!(role_changed[0].role, Some(RecipientRole::Member));
    assert_eq!(role_changed[0].urgency, Some(Urgency::Immediate));
    assert_eq!(
        role_changed[0].reference.as_ref().and_then(|r| r.board),
        Some(board)
    );
    assert!(
        inbox(store.as_ref(), id(&lead)?)
            .await?
            .iter()
            .all(|message| message.topic != Some(Topic::RoleChanged))
    );

    // Board notices store the recipient's role and the urgency.
    let item = make_item(&store, board, None, "Urgency item", 19)
        .await?
        .item
        .id;
    store
        .set_owner(
            &at(&creator, 20_000),
            item,
            board_core::SetOwner {
                owner: Some(id(&worker)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let comment = |ctx: WriteCtx, text: String| {
        let store = Arc::clone(&store);
        async move {
            store
                .add_comment(
                    &ctx,
                    item,
                    CommentBody::parse(&text)?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await
        }
    };
    comment(at(&lead, 21_000), format!("progress {SECRET}")).await?;
    // A2: the owner is also mentioned: one notice, the most urgent role.
    let mention = comment(at(&lead, 22_000), format!("@urgency-worker {SECRET}"))
        .await?
        .value
        .comment
        .id;
    let notices = inbox(store.as_ref(), id(&worker)?).await?;
    let owner = notices
        .iter()
        .find(|message| message.topic == Some(Topic::Owner))
        .ok_or(StoreError::NotFound {
            what: "owner notice",
        })?;
    assert_eq!(owner.role, Some(RecipientRole::NewOwner));
    assert_eq!(owner.urgency, Some(Urgency::Immediate));
    let progress = notices
        .iter()
        .find(|message| message.topic == Some(Topic::Comment))
        .ok_or(StoreError::NotFound {
            what: "comment notice",
        })?;
    assert_eq!(progress.role, Some(RecipientRole::Owner));
    assert_eq!(progress.urgency, Some(Urgency::Digest));
    let for_mention = notices
        .iter()
        .filter(|message| message.reference.as_ref().and_then(|r| r.comment) == Some(mention))
        .collect::<Vec<_>>();
    assert_eq!(for_mention.len(), 1);
    assert_eq!(for_mention[0].topic, Some(Topic::Mentioned));
    assert_eq!(for_mention[0].role, Some(RecipientRole::Mentioned));
    assert_eq!(for_mention[0].urgency, Some(Urgency::Immediate));
    // D3: every stored message has a role and an urgency.
    assert!(
        notices
            .iter()
            .all(|message| message.role.is_some() && message.urgency.is_some())
    );

    // A move into a blocked status is immediate for the item's owner only;
    // a move into another category is routine.
    store
        .add_subscribers(
            &at(&creator, 22_500),
            item,
            vec![id(&creator)?],
            None,
            Precondition::default(),
        )
        .await?;
    for (now, category) in [
        (23_000, StatusCategory::Blocked),
        (24_000, StatusCategory::Active),
    ] {
        let status = statuses
            .task_statuses
            .iter()
            .find(|status| status.category == category)
            .ok_or(StoreError::NotFound { what: "status" })?
            .id;
        store
            .move_item(
                &at(&lead, now),
                item,
                MoveTo {
                    status,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    let moves = |notices: Vec<Message>| {
        notices
            .into_iter()
            .filter(|message| message.topic == Some(Topic::Status))
            .map(|message| (message.role, message.urgency))
            .collect::<Vec<_>>()
    };
    let owner_moves = moves(inbox(store.as_ref(), id(&worker)?).await?);
    assert_eq!(owner_moves.len(), 2);
    assert!(owner_moves.contains(&(Some(RecipientRole::Owner), Some(Urgency::Immediate))));
    assert!(owner_moves.contains(&(Some(RecipientRole::Owner), Some(Urgency::Digest))));
    assert_eq!(
        moves(inbox(store.as_ref(), id(&creator)?).await?),
        vec![(Some(RecipientRole::Subscriber), Some(Urgency::Digest)); 2]
    );

    // The worker acts on the item; a later notice is not acted on.
    comment(at(&worker, 30_000), "on it".to_owned()).await?;
    comment(
        at(&lead, 700_000),
        format!("@urgency-worker {SECRET} again"),
    )
    .await?;

    // E3: the report is read-only, counts acted-on notices and holds no text.
    let head = store.head().await?;
    let unread = store.unread_count(id(&worker)?).await?;
    let report = store.delivery_report(Some(board), None).await?;
    assert_eq!(store.head().await?, head);
    assert_eq!(store.unread_count(id(&worker)?).await?, unread);
    assert_eq!(store.delivery_report(Some(board), None).await?, report);
    assert_eq!(report.acted_window_secs, 600);
    let text = serde_json::to_string(&report).map_err(|e| StoreError::Internal(e.to_string()))?;
    assert!(!text.contains(SECRET));
    assert!(!text.contains("urgency-worker"));
    let rows = &report.rows;
    let owner = row(rows, Some(Topic::Owner), Urgency::Immediate);
    assert_eq!((owner.notices, owner.with_item, owner.acted), (1, 1, 1));
    let mentioned = row(rows, Some(Topic::Mentioned), Urgency::Immediate);
    assert_eq!(
        (mentioned.notices, mentioned.with_item, mentioned.acted),
        (2, 2, 1)
    );
    let roles = row(rows, Some(Topic::RoleChanged), Urgency::Immediate);
    assert_eq!((roles.notices, roles.with_item, roles.acted), (1, 0, 0));
    let progress = row(rows, Some(Topic::Comment), Urgency::Digest);
    assert!(progress.notices >= 1);
    assert_eq!(progress.acted, 1);
    // Direct messages name no board: only an unfiltered report counts them.
    assert_eq!(row(rows, None, Urgency::Immediate).notices, 0);
    let all = store.delivery_report(None, None).await?;
    assert_eq!(row(&all.rows, None, Urgency::Immediate).notices, 3);
    // `since` counts only the newer notices.
    let late = store
        .delivery_report(Some(board), Some(Timestamp(600_000)))
        .await?;
    let mentioned = row(&late.rows, Some(Topic::Mentioned), Urgency::Immediate);
    assert_eq!((mentioned.notices, mentioned.acted), (1, 0));
    assert_eq!(
        row(&late.rows, Some(Topic::Owner), Urgency::Immediate).notices,
        0
    );

    // Only an event after the notice's source event counts as acted on: an
    // event by the recipient at the same time but before the source does not.
    let ordered = make_board(&store, "urgency-order", 800_000).await?.board.id;
    store.join_board(&worker, ordered).await?;
    let ordered_item = make_item(&store, ordered, None, "Order item", 800_001)
        .await?
        .item
        .id;
    store
        .add_comment(
            &at(&worker, 900_000),
            ordered_item,
            CommentBody::parse("before the hand-off")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store
        .set_owner(
            &at(&creator, 900_000),
            ordered_item,
            board_core::SetOwner {
                owner: Some(id(&worker)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let report = store.delivery_report(Some(ordered), None).await?;
    let owner = row(&report.rows, Some(Topic::Owner), Urgency::Immediate);
    assert_eq!((owner.notices, owner.with_item, owner.acted), (1, 1, 0));
    // A write that started before the notice but was committed after it (a
    // later seq, an earlier `at`) does not count; a later event in the same
    // millisecond as the notice does.
    for (now, acted) in [(899_999, 0), (900_000, 1)] {
        store
            .add_comment(
                &at(&worker, now),
                ordered_item,
                CommentBody::parse("after the hand-off")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        let report = store.delivery_report(Some(ordered), None).await?;
        let owner = row(&report.rows, Some(Topic::Owner), Urgency::Immediate);
        assert_eq!((owner.notices, owner.acted), (1, acted), "event at {now}");
    }

    // A notice to the acting agent itself (`inbox.notify_self`) is not acted
    // on by its own source event. The creator follows the item (the default
    // creator subscription), so its own comment notifies it.
    let own = make_board(&store, "urgency-self", 1_000_000)
        .await?
        .board
        .id;
    let own_item = store
        .create_item(
            &at(&creator, 1_000_001),
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                creator_level: None,
                ..item_input(own, None, "Self item", Position::default(), None, None)?
            },
            None,
        )
        .await?
        .value
        .item
        .id;
    store
        .set_settings(
            &admin,
            SettingsPatch {
                inbox: board_core::InboxSettingsPatch {
                    read_retention: None,
                    notify_self: Some(true),
                },
                ..SettingsPatch::default()
            },
        )
        .await?;
    store
        .add_comment(
            &at(&creator, 1_000_002),
            own_item,
            CommentBody::parse("a note to self")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let report = store.delivery_report(Some(own), None).await?;
    let own = row(&report.rows, Some(Topic::Comment), Urgency::Digest);
    assert_eq!((own.notices, own.with_item, own.acted), (1, 1, 0));
    Ok(())
}
