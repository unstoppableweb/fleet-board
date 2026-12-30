//! Inbox notices of committed events, as in the SQLite store. Each event of
//! a write becomes the messages of its recipients in the same transaction:
//! the recipients follow from the event and from the state that the write
//! left, and a recipient whose inbox is full gets one overflow digest in
//! place of the notice.

use std::collections::{BTreeMap, BTreeSet};

use board_core::{
    AgentId, AgentRef, Board, BoardId, Event, EventBody, HandOffReason, ItemCard, ItemChange,
    ItemDetail, ItemId, Message, MessageId, MessageKind, MoveReason, NotificationItemState,
    SubscriptionLevel, Topic,
    inbox::{clip_notification_subject, comment_notification},
};
use board_store::StoreError;

use super::{
    Conn, Mutation, Result,
    db::{
        blocker_boards, col, decode, encode, enum_text, integer, invalid, json_error, settings,
        unsigned,
    },
    inbox,
};

/// What the notices of one event read besides the event itself. A write
/// records it before it emits the event (see `expect_notice`).
#[derive(Default)]
pub(crate) struct Notice {
    /// The item as it was before the write, when the event alone does not
    /// say (a recount, a wait change, a board move).
    before: Option<Box<ItemDetail>>,
    /// Agents that get no notice of the event.
    recipients: Vec<AgentId>,
    /// Mentioned agents that get no `mentioned` notice of the event.
    mentions: Vec<AgentId>,
}

impl Notice {
    /// The event follows a change of `item`, which this is the state before.
    pub(crate) fn before(item: &ItemDetail) -> Self {
        Self {
            before: Some(Box::new(item.clone())),
            ..Self::default()
        }
    }

    /// The agents get no notice of the event: they have the subscription
    /// that the event reports and get its own notice.
    pub(crate) fn without(recipients: Vec<AgentId>) -> Self {
        Self {
            recipients,
            ..Self::default()
        }
    }

    /// The mentioned agents get no `mentioned` notice of the event.
    pub(crate) fn without_mentions(mentions: Vec<AgentId>) -> Self {
        Self {
            mentions,
            ..Self::default()
        }
    }
}

/// The notice record that the write made for this event, if any.
fn take_notice(m: &mut Mutation<'_, '_>, event: &Event) -> Notice {
    let Some(item) = event.item else {
        return Notice::default();
    };
    let kind = event.body.kind();
    let found = m
        .notices
        .iter()
        .position(|(noted, noted_kind, _)| *noted == item && *noted_kind == kind);
    found.map_or_else(Notice::default, |at| m.notices.remove(at).2)
}

/// The grants for one event, including any board quoted in its notices.
fn grants(
    m: &mut Mutation<'_, '_>,
    boards: &BTreeSet<BoardId>,
    recipients: &BTreeSet<AgentId>,
) -> Result<impl Fn(BoardId, AgentId) -> bool + use<>> {
    let hosted = m.admin_grants_only;
    let mut granted = BTreeSet::<(BoardId, AgentId)>::new();
    if hosted {
        let agents: Vec<_> = recipients.iter().map(ToString::to_string).collect();
        let boards: Vec<_> = boards.iter().map(ToString::to_string).collect();
        for row in m.c.rows(
            "SELECT board_id,agent_id FROM @.board_members WHERE board_id=ANY($1::text[]) AND agent_id=ANY($2::text[])",
            &[&boards, &agents],
        )? {
            granted.insert((col::<&str>(&row,0)?.parse().map_err(invalid)?, col::<&str>(&row,1)?.parse().map_err(invalid)?));
        }
    }
    Ok(move |board, agent| !hosted || granted.contains(&(board, agent)))
}

/// The subscriber ids of an item and the level of each, in id order.
fn subscriber_levels(
    c: &mut Conn<'_, '_>,
    item: ItemId,
) -> Result<Vec<(AgentId, SubscriptionLevel)>> {
    c.rows(
        "SELECT agent,level FROM @.item_subscribers WHERE item=$1 ORDER BY agent",
        &[&item.to_string()],
    )?
    .iter()
    .map(|row| {
        let level = serde_json::Value::String(col(row, 1)?);
        let level = serde_json::from_value(level).map_err(json_error)?;
        Ok((col::<&str>(row, 0)?.parse().map_err(invalid)?, level))
    })
    .collect()
}

/// An item card with the status name and the subscribers at one point of a
/// change. `known` holds the subscribers when the write recorded them.
fn item_state(
    c: &mut Conn<'_, '_>,
    item: ItemCard,
    known: Option<&[(AgentId, SubscriptionLevel)]>,
) -> Result<NotificationItemState> {
    let status: board_core::Status = c.data("statuses", item.status_id, "status")?;
    let subscriber_levels = match known {
        Some(known) => known.to_vec(),
        None => subscriber_levels(c, item.id)?,
    };
    Ok(NotificationItemState {
        item,
        status_name: status.name,
        subscriber_levels,
    })
}

/// Whether `body` is the marker of a wait whose target expired.
fn is_expiry_marker(body: &EventBody) -> bool {
    matches!(
        body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(
                change,
                ItemChange::WaitingOn { target_expired: true, .. }
            ))
    )
}

/// Whether the event can notify anyone.
fn is_relevant(body: &EventBody) -> bool {
    matches!(
        body,
        EventBody::BoardCreated { .. }
            | EventBody::BoardUpdated { .. }
            | EventBody::MemberJoined { auto: true, .. }
            | EventBody::MemberJoined { admin: true, .. }
            | EventBody::MemberLeft { admin: true, .. }
            | EventBody::MemberRoleChanged { .. }
            | EventBody::CommentAdded { .. }
            | EventBody::ItemCreated { .. }
            | EventBody::ItemBoardChanged { .. }
            | EventBody::ItemMoved { .. }
            | EventBody::ItemClaimed { .. }
            | EventBody::ItemReleased { .. }
            | EventBody::OwnerChanged { .. }
            | EventBody::SubscribersChanged { .. }
            | EventBody::RelationsChanged { .. }
            | EventBody::ReactionAdded {
                comment_id: Some(_),
                ..
            }
    ) || matches!(body, EventBody::ItemUpdated { fields, .. } if fields.iter().any(|field| field == "open_deps" || field == "waiting_on"))
        || matches!(body, EventBody::ItemUpdated { changes: Some(changes), .. } | EventBody::CommentEdited { changes: Some(changes), .. } if changes.iter().any(|change| matches!(change, ItemChange::Mentions { added, .. } if !added.is_empty())))
}

/// Derives and admits the inbox messages of one event, in the transaction
/// that wrote it. It reads the state that the write left, as the SQLite
/// store does after each event.
#[expect(
    clippy::too_many_lines,
    reason = "one transaction, as in the SQLite store"
)]
pub(super) fn notify(m: &mut Mutation<'_, '_>, event: &Event) -> Result<()> {
    let notice = take_notice(m, event);
    if matches!(
        &event.body,
        EventBody::ItemBoardChanged {
            departure: true,
            ..
        }
    ) {
        return Ok(());
    }
    let Some(board_id) = event.board else {
        return Ok(());
    };
    if is_expiry_marker(&event.body) {
        return notify_expiry_marker(m, event, board_id);
    }
    if !is_relevant(&event.body) {
        return Ok(());
    }
    let board: Board = m.c.data("boards", board_id, "board")?;
    let duplicate_canonical = match &event.body {
        EventBody::ItemMoved {
            item,
            reason: MoveReason::MarkedDuplicate,
            ..
        }
        | EventBody::ItemReleased {
            item,
            reason: Some(HandOffReason::MarkedDuplicate),
            ..
        } => item
            .duplicate_of
            .map(|duplicate| super::ops::items::related_item(&mut m.c, duplicate.id))
            .transpose()?,
        _ => None,
    };
    let duplicate_canonical_owner = duplicate_canonical
        .as_ref()
        .map(|canonical| {
            m.c.data::<ItemDetail>("items", canonical.id, "canonical item")
                .map(|detail| detail.card.owner)
        })
        .transpose()?
        .flatten();
    let related_board_id = relation_board_id(&event.body).or_else(|| {
        duplicate_canonical
            .as_ref()
            .map(|canonical| canonical.board_id)
    });
    let related_board_slug = match related_board_id {
        Some(related) if related == board_id => Some(board.slug.clone()),
        Some(related) => {
            let row = m.c.row(
                "SELECT slug FROM @.boards WHERE id=$1",
                &[&related.to_string()],
            )?;
            let slug: &str = col(&row, 0)?;
            Some(board_core::BoardSlug::parse(slug).map_err(invalid)?)
        }
        None => None,
    };
    let after_card = match &event.body {
        EventBody::ItemCreated { item, .. }
        | EventBody::ItemBoardChanged { item, .. }
        | EventBody::ItemMoved { item, .. }
        | EventBody::ItemClaimed { item, .. }
        | EventBody::ItemReleased { item, .. }
        | EventBody::OwnerChanged { item, .. }
        | EventBody::SubscribersChanged { item, .. }
        | EventBody::ItemUpdated { item, .. } => Some(item.clone()),
        EventBody::RelationsChanged { item_id, item, .. } => Some(match item {
            Some(item) => item.clone(),
            None => m.c.data::<ItemDetail>("items", *item_id, "item")?.card,
        }),
        EventBody::CommentAdded { comment, .. } | EventBody::CommentEdited { comment, .. } => Some(
            m.c.data::<ItemDetail>("items", comment.item_id, "item")?
                .card,
        ),
        EventBody::ReactionAdded { item_id, .. } => {
            Some(m.c.data::<ItemDetail>("items", *item_id, "item")?.card)
        }
        _ => None,
    };
    let explicit = notice.before.map(|detail| *detail);
    let mut before_card = if matches!(&event.body, EventBody::ItemCreated { .. }) {
        None
    } else {
        after_card.clone()
    };
    if let Some(explicit) = &explicit {
        before_card = Some(explicit.card.clone());
    } else if let Some(before) = &mut before_card {
        match &event.body {
            EventBody::ItemMoved { from_status, .. } => before.status_id = *from_status,
            EventBody::ItemClaimed {
                from_status,
                previous_owner,
                ..
            } => {
                before.status_id = *from_status;
                before.owner.clone_from(previous_owner);
            }
            EventBody::ItemReleased {
                from_status,
                previous_owner,
                ..
            } => {
                before.status_id = *from_status;
                before.owner = Some(previous_owner.clone());
            }
            EventBody::OwnerChanged { previous_owner, .. } => {
                before.owner.clone_from(previous_owner);
            }
            EventBody::SubscribersChanged { added, removed, .. } => {
                before
                    .subscriber_ids
                    .retain(|id| !added.iter().any(|a| a.id == *id));
                before.subscriber_ids.extend(removed.iter().map(|a| a.id));
            }
            _ => {}
        }
    }
    if explicit.is_none()
        && let (Some(before), Some(waiting)) =
            (before_card.as_mut(), clear_wait_from_event(&event.body))
    {
        before.waiting_on = Some(waiting.clone());
    }
    // The subscribers that a write recorded with the state before it, or
    // the stored ones when it recorded the ids only.
    let known = match &explicit {
        Some(detail) if !detail.subscribers.is_empty() => Some(
            detail
                .subscribers
                .iter()
                .map(|subscription| (subscription.agent.id, subscription.level))
                .collect::<Vec<_>>(),
        ),
        Some(detail) if detail.card.subscriber_ids.is_empty() => Some(Vec::new()),
        Some(detail) => Some(subscriber_levels(&mut m.c, detail.card.id)?),
        None => None,
    };
    let before = before_card
        .map(|item| item_state(&mut m.c, item, known.as_deref()))
        .transpose()?;
    let after = after_card
        .map(|item| item_state(&mut m.c, item, None))
        .transpose()?;
    let board_watch_notifications = board_watch_notifications(m, event, &board)?;
    let MentionContext {
        item: mention_item,
        comment: mention_comment,
        recipients: mut mention_recipients,
    } = mention_context(&mut m.c, &event.body)?;
    let thread_participants = thread_participants(&mut m.c, &event.body)?;
    let reaction_recipient = super::ops::items::reaction_recipient(m, &event.body)?;
    if let Some(actor) = event.actor {
        mention_recipients.remove(&actor);
    }
    if !notice.mentions.is_empty() {
        mention_recipients.retain(|recipient, _| !notice.mentions.contains(recipient));
    }
    let members = if matches!(&event.body, EventBody::BoardUpdated { fields, .. } if fields.iter().any(|f| f == "instructions"))
    {
        m.c.rows(
            "SELECT agent_id FROM @.board_members WHERE board_id=$1 ORDER BY agent_id",
            &[&board_id.to_string()],
        )?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<Vec<AgentId>>>()?
    } else {
        Vec::new()
    };
    let mut candidates = BTreeSet::new();
    for state in before.iter().chain(after.iter()) {
        if let Some(owner) = &state.item.owner {
            candidates.insert(owner.id);
        }
        if let Some(waiting_on) = &state.item.waiting_on {
            candidates.insert(waiting_on.id);
        }
        for wait in &state.item.waits {
            candidates.insert(wait.agent.id);
            if let Some(asker) = &wait.asker {
                candidates.insert(asker.id);
            }
        }
        candidates.extend(state.subscriber_levels.iter().map(|(id, _)| *id));
    }
    let event_changes = match &event.body {
        EventBody::ItemUpdated { changes, .. }
        | EventBody::ItemMoved { changes, .. }
        | EventBody::ItemClaimed { changes, .. }
        | EventBody::ItemReleased { changes, .. } => changes.as_deref().unwrap_or_default(),
        _ => &[],
    };
    for change in event_changes {
        if let ItemChange::WaitingOn { from, to, .. } = change {
            for snap in from.iter().chain(to.iter()) {
                candidates.insert(snap.agent.id);
                if let Some(asker) = &snap.asker {
                    candidates.insert(asker.id);
                }
            }
        }
    }
    candidates.extend(members.iter().copied());
    if let Some(owner) = &duplicate_canonical_owner {
        candidates.insert(owner.id);
    }
    match &event.body {
        EventBody::MemberJoined { agent, .. }
        | EventBody::MemberLeft {
            agent, admin: true, ..
        }
        | EventBody::MemberRoleChanged { agent, .. } => {
            candidates.insert(agent.id);
        }
        _ => {}
    }
    candidates.extend(mention_recipients.keys().copied());
    candidates.extend(thread_participants.iter().copied());
    candidates.extend(reaction_recipient);
    let active_agents = active_agents(m, &candidates)?;
    let notify_self = settings(&mut m.c)?.inbox.notify_self;
    let summary = board.summary();
    let change = board_core::NotificationChange {
        event: &event.body,
        board: &summary,
        related_board_slug: related_board_slug.as_ref(),
        duplicate_canonical: duplicate_canonical.as_ref(),
        duplicate_canonical_owner: duplicate_canonical_owner.as_ref(),
        before: before.as_ref(),
        after: after.as_ref(),
        members: &members,
        active_agents: &active_agents,
        thread_participants: &thread_participants,
        reaction_recipient,
        actor: m.ctx.actor.id(),
        actor_name: &event.actor_name,
        notify_self,
        seq: event.seq,
        counterpart_hidden: false,
    };
    let mut notifications = board_core::notifications(change);
    if let EventBody::MemberLeft {
        agent,
        admin: true,
        released,
        ..
    } = &event.body
        && active_agents.contains(&agent.id)
    {
        if notify_self || Some(agent.id) != event.actor {
            notifications.push(member_removed_notification(
                m, event, &board, agent.id, *released,
            )?);
        } else if m.admin_grants_only {
            inbox::emit(m, agent.id, board_core::InboxEventBody::BoardAccessEnded {})?;
        }
    }
    let move_source = match &event.body {
        EventBody::ItemBoardChanged { from, .. } => Some(from.board_id),
        _ => None,
    };
    let mut blockers = BTreeSet::new();
    let mut boards = BTreeSet::from([board_id]);
    boards.extend(move_source);
    boards.extend(related_board_id);
    for notification in notifications.iter().chain(&board_watch_notifications) {
        candidates.insert(notification.recipient);
        boards.extend(notification.reference.board);
    }
    if m.admin_grants_only
        && let Some(ItemId::Task(task)) = notifications
            .iter()
            .find(|notice| notice.topic == Topic::DepsCleared)
            .and_then(|notice| notice.reference.item)
    {
        blockers = blocker_boards(&mut m.c, task)?;
        if let Some(earlier) = m.blocker_boards.get(&task) {
            blockers.extend(earlier);
        }
        boards.extend(&blockers);
    }
    let allowed = grants(m, &boards, &candidates)?;
    // A board watch covers recipients without an admissible item notice.
    // An addressed mention below takes precedence over either notice.
    let mut notified = notifications
        .iter()
        .map(|notification| notification.recipient)
        .collect::<BTreeSet<_>>();
    for notification in board_watch_notifications {
        let recipient = notification.recipient;
        if !notify_self && Some(recipient) == event.actor {
            continue;
        }
        if !notified.insert(recipient) {
            let Some(source) = move_source else {
                continue;
            };
            if allowed(source, recipient) {
                continue;
            }
        }
        notifications.push(notification);
    }
    notifications.retain(|notification| !notice.recipients.contains(&notification.recipient));
    // Decide every mention notice first: a recipient whose `mentioned` notice
    // is sent gets only that one, while one whose notice is coalesced or
    // rate-limited keeps its ordinary subscriber or owner notice. Notices
    // sent earlier in this event count toward the per-mentioner cap.
    mention_recipients.retain(|recipient, _| {
        Some(*recipient) != event.actor
            && active_agents.contains(recipient)
            && allowed(board_id, *recipient)
    });
    let mention_decisions = match &mention_item {
        Some(item) => mention_decisions(m, event, item.id, mention_recipients)?,
        None => Vec::new(),
    };
    notifications.retain(|notification| {
        !mention_decisions.iter().any(|(recipient, _, status)| {
            *recipient == notification.recipient && *status == board_core::MentionNoticeStatus::Sent
        })
    });
    let mut without_counterpart = None;
    let mut messages = Vec::new();
    for mut notification in notifications {
        let mut quoted_board = match notification.topic {
            Topic::Duplicate if notification.reference.board != Some(board_id) => Some(board_id),
            Topic::Duplicate => related_board_id,
            Topic::Board => move_source,
            _ => None,
        };
        // A duplicate notice names the task on the other board only to a
        // recipient with a grant on that board.
        if notification.topic == Topic::Duplicate
            && let Some(board) = quoted_board
            && !allowed(board, notification.recipient)
        {
            let hidden = without_counterpart.get_or_insert_with(|| {
                board_core::notifications(board_core::NotificationChange {
                    counterpart_hidden: true,
                    ..change
                })
            });
            let Some(own) = hidden.iter().find(|own| {
                own.recipient == notification.recipient
                    && own.topic == Topic::Duplicate
                    && own.reference == notification.reference
            }) else {
                continue;
            };
            notification = own.clone();
            quoted_board = None;
        }
        let recipient = notification.recipient;
        let reference = notification.reference.board;
        if (notification.topic != Topic::MemberRemoved
            && reference.is_some_and(|board| !allowed(board, recipient)))
            || (quoted_board != reference
                && quoted_board.is_some_and(|board| !allowed(board, recipient)))
            || (notification.topic == Topic::DepsCleared
                && !blockers.iter().all(|board| allowed(*board, recipient)))
        {
            continue;
        }
        messages.push(notification_message(m, notification));
    }
    let notice_agents = if let Some(item) = mention_item {
        append_mentions(
            m,
            event,
            (&board, &item, mention_comment),
            mention_decisions,
            &mut messages,
        )?
    } else {
        Vec::new()
    };
    inbox::insert(m, &mut messages)?;
    if !notice_agents.is_empty() {
        m.c.exec(
            "UPDATE @.mention_events SET notice_agents=$1 WHERE seq=$2",
            &[&encode(&notice_agents)?, &integer(event.seq.0)?],
        )?;
    }
    Ok(())
}

/// The `mentioned` notices of one event, and the record of the agents that
/// got one (the rate limits read it).
fn append_mentions(
    m: &mut Mutation<'_, '_>,
    event: &Event,
    (board, item, comment): (&Board, &ItemCard, Option<&board_core::Comment>),
    decisions: Vec<(AgentId, AgentRef, board_core::MentionNoticeStatus)>,
    messages: &mut Vec<Message>,
) -> Result<Vec<String>> {
    let board_id = board.id;
    let mut notice_agents = Vec::new();
    for (recipient, agent, status) in decisions {
        if status == board_core::MentionNoticeStatus::Sent {
            let subject = if let Some(comment) = comment {
                let author = if board_core::holds_token(comment.author.name.as_str()) {
                    "comment author".to_owned()
                } else {
                    format!("@{}", comment.author.name)
                };
                format!(
                    "{author} mentioned you in a comment on {}#{} {}",
                    board.slug, item.number, item.title
                )
            } else if item.kind == board_core::ItemKind::Project {
                format!(
                    "@{} mentioned you in project {}#{} {}",
                    event.actor_name, board.slug, item.number, item.title
                )
            } else {
                format!(
                    "@{} mentioned you in task {}#{} {}",
                    event.actor_name, board.slug, item.number, item.title
                )
            };
            let subject = clip_notification_subject(&subject);
            let body = if comment.is_some() {
                "You were mentioned in a comment."
            } else {
                "You were mentioned in this item."
            };
            let reference = board_core::MessageRef {
                board: Some(board_id),
                item: Some(item.id),
                comment: comment.map(|comment| comment.id),
                seq: Some(event.seq),
                ..board_core::MessageRef::default()
            };
            let message = Message {
                id: MessageId::new(),
                recipient,
                thread: None,
                sender: None,
                kind: MessageKind::Notification,
                topic: Some(Topic::Mentioned),
                subject: Some(board_core::MessageSubject::parse(&subject)?),
                body: board_core::MessageBody::parse(body)?,
                reference: Some(reference),
                created_at: m.ctx.now,
                read_at: None,
                instructions: None,
                answers: None,
                role: Some(board_core::RecipientRole::Mentioned),
                urgency: None,
                urgent: false,
                cleared_by_answer: false,
            };
            messages.push(message);
            notice_agents.push(recipient.to_string());
        } else if status == board_core::MentionNoticeStatus::RateLimited
            && let Some(comment) = comment
            && !messages.iter().any(|n| n.recipient == recipient)
        {
            let msg = comment_notification(recipient, (board, item, comment), event.seq);
            messages.push(notification_message(m, msg));
        }
        m.mention_notices.push(board_core::MentionNotice {
            agent,
            notice: status,
        });
    }
    Ok(notice_agents)
}

/// The agents of `candidates` that are active at the write, in id order.
fn active_agents(m: &mut Mutation<'_, '_>, candidates: &BTreeSet<AgentId>) -> Result<Vec<AgentId>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = candidates.iter().map(ToString::to_string).collect();
    let rows = m.c.rows(
        "SELECT id FROM @.agents WHERE id=ANY($1::text[]) AND state='active' \
         AND (expires_at IS NULL OR expires_at>$2)",
        &[&ids, &m.now_at_write.0],
    )?;
    let found = rows
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<BTreeSet<AgentId>>>()?;
    Ok(candidates
        .iter()
        .copied()
        .filter(|agent| found.contains(agent))
        .collect())
}

/// The inbox message of one notification.
fn notification_message(m: &Mutation<'_, '_>, notification: board_core::Notification) -> Message {
    Message {
        id: MessageId::new(),
        recipient: notification.recipient,
        thread: None,
        sender: None,
        kind: MessageKind::Notification,
        topic: Some(notification.topic),
        subject: Some(notification.subject),
        body: notification.body,
        reference: Some(notification.reference),
        created_at: m.ctx.now,
        read_at: None,
        instructions: None,
        answers: notification.answers,
        role: Some(notification.role),
        urgency: None,
        urgent: false,
        cleared_by_answer: false,
    }
}

/// The notice of an expiry marker. It goes to the asker of the wait only, so
/// it reads the board id and slug, the asker and the settings: not the board
/// data (its instructions), not the states or the subscribers of the item.
fn notify_expiry_marker(m: &mut Mutation<'_, '_>, event: &Event, board_id: BoardId) -> Result<()> {
    let EventBody::ItemUpdated {
        changes: Some(changes),
        ..
    } = &event.body
    else {
        return Ok(());
    };
    let Some(asker) = changes.iter().find_map(|change| match change {
        ItemChange::WaitingOn { from, to, .. } => to
            .as_ref()
            .or(from.as_ref())
            .and_then(|snapshot| snapshot.asker.as_deref()),
        _ => None,
    }) else {
        return Ok(());
    };
    let row =
        m.c.opt(
            "SELECT slug FROM @.boards WHERE id=$1",
            &[&board_id.to_string()],
        )?
        .ok_or(StoreError::NotFound { what: "board" })?;
    let slug: &str = col(&row, 0)?;
    let slug = board_core::BoardSlug::parse(slug).map_err(invalid)?;
    // The notice reads the id and the slug of the board only; the other
    // fields of the summary are not read for a marker.
    let summary = board_core::BoardSummary {
        id: board_id,
        slug,
        name: String::new(),
        description: String::new(),
        move_policy: board_core::MovePolicy::default(),
        estimate_scale: board_core::EstimateScale::default(),
        icon: None,
        color: None,
        instructions_version: 0,
        version: 0,
        created_by: asker.clone(),
        created_at: event.at,
        updated_at: event.at,
    };
    notify_on_board(
        m,
        &summary,
        std::slice::from_ref(event),
        &BTreeSet::from([asker.id]),
    )
}

pub(super) fn notify_on_board(
    m: &mut Mutation<'_, '_>,
    summary: &board_core::BoardSummary,
    events: &[Event],
    candidates: &BTreeSet<AgentId>,
) -> Result<()> {
    let active = active_agents(m, candidates)?;
    let allowed = grants(m, &BTreeSet::from([summary.id]), candidates)?;
    let notify_self = settings(&mut m.c)?.inbox.notify_self;
    let mut messages = Vec::new();
    for event in events {
        let notifications = board_core::notifications(board_core::NotificationChange {
            event: &event.body,
            board: summary,
            related_board_slug: None,
            duplicate_canonical: None,
            duplicate_canonical_owner: None,
            before: None,
            after: None,
            members: &[],
            active_agents: &active,
            thread_participants: &[],
            reaction_recipient: None,
            actor: m.ctx.actor.id(),
            actor_name: &event.actor_name,
            notify_self,
            seq: event.seq,
            counterpart_hidden: false,
        });
        messages.extend(
            notifications
                .into_iter()
                .filter(|notice| allowed(summary.id, notice.recipient))
                .map(|notice| notification_message(m, notice)),
        );
    }
    inbox::insert(m, &mut messages)
}

/// Returns the root author, reply authors and agents mentioned in one thread.
fn thread_participants(c: &mut Conn<'_, '_>, body: &EventBody) -> Result<Vec<AgentId>> {
    let EventBody::CommentAdded {
        reply_to: Some(root),
        ..
    } = body
    else {
        return Ok(Vec::new());
    };
    c.rows(
        "SELECT p.agent_id FROM @.comment_thread_participants p \
         JOIN @.comments root ON root.id=p.root_id \
         JOIN @.items item ON item.id=root.item_id \
         JOIN @.board_members member ON member.board_id=item.board_id AND member.agent_id=p.agent_id \
         WHERE p.root_id=$1 ORDER BY p.agent_id",
        &[&root.to_string()],
    )?
    .iter()
    .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
    .collect()
}

/// Builds the board-wide notices selected by this event's watch levels.
fn board_watch_notifications(
    m: &mut Mutation<'_, '_>,
    event: &Event,
    board: &Board,
) -> Result<Vec<board_core::Notification>> {
    use board_core::{MessageBody, MessageRef, MessageSubject};

    const NEW_ITEM_LEVELS: &[&str] = &["new", "all"];
    const DONE_LEVELS: &[&str] = &["all"];

    let (item, topic, levels, status_message) = match &event.body {
        EventBody::ItemCreated { item, .. } if item.board_id == board.id => {
            (item, Topic::ItemCreated, NEW_ITEM_LEVELS, None)
        }
        EventBody::ItemBoardChanged {
            item,
            departure: false,
            ..
        } if item.board_id == board.id => (item, Topic::ItemCreated, NEW_ITEM_LEVELS, None),
        EventBody::ItemMoved {
            item,
            from_status,
            message,
            ..
        }
        | EventBody::ItemClaimed {
            item,
            from_status,
            message,
            ..
        }
        | EventBody::ItemReleased {
            item,
            from_status,
            message,
            ..
        } if item.board_id == board.id && *from_status != item.status_id => {
            let row = m.c.row(
                "SELECT category FROM @.statuses WHERE id=$1",
                &[&item.status_id.to_string()],
            )?;
            if col::<&str>(&row, 0)? != "done" {
                return Ok(Vec::new());
            }
            (item, Topic::Status, DONE_LEVELS, message.as_ref())
        }
        _ => return Ok(Vec::new()),
    };
    let levels: Vec<String> = levels.iter().map(|level| (*level).to_owned()).collect();
    let recipients =
        m.c.rows(
            "SELECT w.agent_id FROM @.board_watches w JOIN @.agents a ON a.id=w.agent_id \
             WHERE w.board_id=$1 AND w.level=ANY($2::text[]) AND a.state='active' \
             AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY w.agent_id",
            &[&board.id.to_string(), &levels, &m.now_at_write.0],
        )?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<Vec<AgentId>>>()?;
    let suffix = match topic {
        Topic::ItemCreated => "New item",
        Topic::Status => "Moved into a done status",
        _ => return Err(StoreError::Internal("invalid board-watch topic".into())),
    };
    let subject = format!("{}#{} {}: {suffix}", board.slug, item.number, item.title);
    let body = if topic == Topic::ItemCreated
        && matches!(
            event.body,
            EventBody::ItemBoardChanged {
                departure: false,
                ..
            }
        ) {
        format!("Task moved to {}: {}", board.slug, item.title)
    } else if topic == Topic::ItemCreated {
        format!(
            "New {} created on {}: {}",
            item.kind.as_str(),
            board.slug,
            item.title
        )
    } else {
        // Like other status notices, carry the mover's explanation when given.
        let moved = format!(
            "{}#{} {} moved into a done-category status.",
            board.slug, item.number, item.title
        );
        match status_message {
            Some(message) => format!("{moved}\n\n{}", message.as_str()),
            None => moved,
        }
    };
    let reference = MessageRef {
        board: Some(board.id),
        item: Some(item.id),
        seq: Some(event.seq),
        ..MessageRef::default()
    };
    let subject = MessageSubject::parse(&clip_notification_subject(&subject))?;
    let body = MessageBody::parse(&body).map_err(StoreError::from)?;
    Ok(recipients
        .into_iter()
        .map(|recipient| board_core::Notification {
            recipient,
            topic,
            subject: subject.clone(),
            body: body.clone(),
            reference: reference.clone(),
            answers: None,
            role: board_core::RecipientRole::Subscriber,
        })
        .collect())
}

/// Builds the bounded removal notice. It runs on the `member_left` event,
/// before an optional release runs in the same transaction, so `released`
/// tells it whether the claims it lists are about to be released.
fn member_removed_notification(
    m: &mut Mutation<'_, '_>,
    event: &Event,
    board: &Board,
    recipient: AgentId,
    released: bool,
) -> Result<board_core::Notification> {
    use board_core::{MessageBody, MessageRef, MessageSubject, Notification};

    const CLAIM_LIMIT: usize = 10;
    let claim_query_limit = i64::try_from(CLAIM_LIMIT + 1).map_err(invalid)?;
    let claims = m.c.rows(
        "SELECT i.key,i.number,i.title FROM @.items i \
         JOIN @.statuses s ON s.id=i.status_id \
         WHERE i.board_id=$1 AND i.owner=$2 AND s.category<>'done' \
         ORDER BY i.number LIMIT $3",
        &[
            &board.id.to_string(),
            &recipient.to_string(),
            &claim_query_limit,
        ],
    )?;
    let more_claims = claims.len() > CLAIM_LIMIT;
    let actor = if event.actor.is_some() {
        format!("@{}", event.actor_name)
    } else {
        "the local administrator".to_owned()
    };
    let subject = MessageSubject::parse(&format!("Removed from board {}", board.slug))
        .map_err(StoreError::from)?;
    let mut body = format!("{actor} removed you from board {}.", board.slug);
    if claims.is_empty() {
        body.push_str("\nYou have no open claims on this board.");
    } else {
        body.push_str(if released {
            "\nThese claims on this board were released from you:"
        } else {
            "\nYour open claims on this board:"
        });
        for row in claims.iter().take(CLAIM_LIMIT) {
            let reference = if let Some(key) = col::<Option<&str>>(row, 0)? {
                format!("{}/{}", board.slug, key)
            } else {
                let number = u32::try_from(col::<i64>(row, 1)?).map_err(invalid)?;
                format!("{}#{}", board.slug, number)
            };
            body.push_str("\n- ");
            body.push_str(&reference);
            body.push(' ');
            body.push_str(col::<&str>(row, 2)?);
        }
        if more_claims {
            body.push_str(if released {
                "\n- And more released claims."
            } else {
                "\n- And more open claims."
            });
        }
    }
    // The removed member holds no grant on the board: a hosted notice gives
    // the number of all the claims, not the tasks. A cut list is counted.
    if m.admin_grants_only {
        body = if more_claims {
            let row = m.c.row(
                "SELECT COUNT(*) FROM @.items i JOIN @.statuses s ON s.id=i.status_id \
                 WHERE i.board_id=$1 AND i.owner=$2 AND s.category<>'done'",
                &[&board.id.to_string(), &recipient.to_string()],
            )?;
            let total = unsigned(col(&row, 0)?)?;
            board_core::removal_notice_with_claim_count(&body, total)
        } else {
            board_core::removal_notice_without_claims(&body)
        };
    }
    Ok(Notification {
        recipient,
        topic: Topic::MemberRemoved,
        subject,
        body: MessageBody::parse(&body).map_err(StoreError::from)?,
        reference: MessageRef {
            board: Some(board.id),
            seq: Some(event.seq),
            ..MessageRef::default()
        },
        answers: None,
        role: board_core::RecipientRole::Member,
    })
}

fn relation_board_id(event: &EventBody) -> Option<BoardId> {
    match event {
        EventBody::ItemMoved {
            changes: Some(changes),
            ..
        }
        | EventBody::ItemClaimed {
            changes: Some(changes),
            ..
        }
        | EventBody::ItemReleased {
            changes: Some(changes),
            ..
        } => changes.iter().find_map(|change| match change {
            ItemChange::Relations { added, .. } => added.iter().find_map(|relation| {
                (relation.kind == board_core::RelationKind::Duplicates)
                    .then_some(relation.item.board_id)
            }),
            _ => None,
        }),
        EventBody::RelationsChanged { added, .. } => added.iter().find_map(|relation| {
            (relation.kind == board_core::RelationKind::DuplicatedBy)
                .then_some(relation.item.board_id)
        }),
        _ => None,
    }
}

fn clear_wait_from_event(event: &EventBody) -> Option<&AgentRef> {
    let changes = match event {
        EventBody::ItemMoved { changes, .. }
        | EventBody::ItemClaimed { changes, .. }
        | EventBody::ItemReleased { changes, .. } => changes.as_deref()?,
        _ => return None,
    };
    changes.iter().find_map(|change| match change {
        ItemChange::WaitingOn {
            from: Some(previous),
            to: None,
            ..
        } => Some(&previous.agent),
        _ => None,
    })
}

struct MentionContext<'a> {
    item: Option<ItemCard>,
    comment: Option<&'a board_core::Comment>,
    recipients: BTreeMap<AgentId, AgentRef>,
}

fn mention_context<'a>(c: &mut Conn<'_, '_>, body: &'a EventBody) -> Result<MentionContext<'a>> {
    let (item, comment, changes) = match body {
        EventBody::ItemCreated { item, changes, .. }
        | EventBody::ItemUpdated { item, changes, .. } => {
            (Some(item.clone()), None, changes.as_deref())
        }
        EventBody::CommentAdded {
            comment, changes, ..
        }
        | EventBody::CommentEdited {
            comment, changes, ..
        } => (
            Some(c.data::<ItemDetail>("items", comment.item_id, "item")?.card),
            Some(comment),
            changes.as_deref(),
        ),
        _ => (None, None, None),
    };
    let mut recipients = BTreeMap::new();
    for change in changes.unwrap_or_default() {
        if let ItemChange::Mentions { added, .. } = change {
            recipients.extend(added.iter().map(|agent| (agent.id, agent.clone())));
        }
    }
    Ok(MentionContext {
        item,
        comment,
        recipients,
    })
}

/// The caller clock sets both mention windows. Earlier notices in this event count toward the sender limit.
fn mention_decisions(
    m: &mut Mutation<'_, '_>,
    event: &Event,
    item: ItemId,
    recipients: BTreeMap<AgentId, AgentRef>,
) -> Result<Vec<(AgentId, AgentRef, board_core::MentionNoticeStatus)>> {
    use board_core::MentionNoticeStatus::{Coalesced, RateLimited, Sent};
    if recipients.is_empty() {
        return Ok(Vec::new());
    }
    let actor = event
        .actor
        .ok_or_else(|| StoreError::Internal("mention notice requires an agent actor".into()))?;
    let minute = m.ctx.now.0.saturating_sub(60_000);
    let hour = m.ctx.now.0.saturating_sub(3_600_000);
    let ids: Vec<_> = recipients.keys().map(ToString::to_string).collect();
    let rows = m.c.rows(
        "WITH recent AS (SELECT n.value, count(*) AS pair_count, bool_or(e.item=$2 AND e.at>$3) AS coalesced \
         FROM @.mention_events e, jsonb_array_elements_text(e.notice_agents::jsonb) AS n(value) \
         WHERE e.actor=$1 AND e.at>$4 GROUP BY n.value) \
         SELECT coalesce(r.pair_count,0),coalesce(r.coalesced,false), \
         (SELECT coalesce(sum(pair_count),0)::int8 FROM recent) \
         FROM unnest($5::text[]) WITH ORDINALITY u(id,ord) LEFT JOIN recent r ON r.value=u.id ORDER BY ord",
        &[&actor.to_string(), &item.to_string(), &minute, &hour, &ids],
    )?;
    let mut decisions = Vec::with_capacity(recipients.len());
    let mut sent = 0;
    for ((recipient, agent), row) in recipients.into_iter().zip(&rows) {
        let status = if col::<bool>(row, 1)? {
            Coalesced
        } else if col::<i64>(row, 0)? >= 30 || col::<i64>(row, 2)?.saturating_add(sent) >= 300 {
            RateLimited
        } else {
            sent += 1;
            Sent
        };
        decisions.push((recipient, agent, status));
    }
    Ok(decisions)
}

/// Each full inbox gets one new digest. The next notice for that inbox sees this digest.
pub(super) fn fold(
    m: &mut Mutation<'_, '_>,
    messages: &mut [Message],
    overflow: &BTreeMap<AgentId, (usize, Option<MessageId>)>,
) -> Result<()> {
    let mut recipients = Vec::new();
    let mut topics = Vec::new();
    let mut items = Vec::new();
    let mut superseded = Vec::new();
    let mut replaced = Vec::new();
    for (agent, &(index, old)) in overflow {
        let message = &messages[index];
        recipients.push(agent.to_string());
        topics.push(
            message
                .topic
                .as_ref()
                .map(enum_text)
                .transpose()?
                .unwrap_or_else(|| "unknown".into()),
        );
        items.push(
            message
                .reference
                .as_ref()
                .and_then(|reference| reference.item)
                .map(|id| id.to_string()),
        );
        if let Some(old) = old {
            superseded.push(old.to_string());
            replaced.push(agent.to_string());
        }
    }
    m.c.exec(
        "INSERT INTO @.inbox_overflow_topics AS t(recipient,topic,count) \
         SELECT *,1 FROM unnest($1::text[],$2::text[]) \
         ON CONFLICT(recipient,topic) DO UPDATE SET count=t.count+1",
        &[&recipients, &topics],
    )?;
    let item_count = items.iter().flatten().count();
    if item_count > 0 {
        let added = m.c.rows(
            "INSERT INTO @.inbox_overflow_items(recipient,item,board_slug,number,count) \
             SELECT u.agent,i.id,b.slug,i.number,0 FROM unnest($1::text[],$2::text[]) u(agent,item) \
             JOIN @.items i ON i.id=u.item JOIN @.boards b ON b.id=i.board_id \
             ON CONFLICT DO NOTHING RETURNING recipient",
            &[&recipients, &items],
        )?;
        let changed = m.c.exec(
            "UPDATE @.inbox_overflow_items t SET count=count+1 FROM unnest($1::text[],$2::text[]) u(agent,item) \
             WHERE t.recipient=u.agent AND t.item=u.item AND EXISTS(SELECT 1 FROM @.items WHERE id=u.item)",
            &[&recipients, &items],
        )?;
        if usize::try_from(changed).map_err(invalid)? != item_count {
            return Err(StoreError::NotFound { what: "item" });
        }
        let new = added
            .iter()
            .map(|row| col::<&str>(row, 0))
            .collect::<Result<Vec<_>>>()?;
        m.c.exec("UPDATE @.agents SET overflow_item_count=overflow_item_count+1 WHERE id=ANY($1::text[])", &[&new])?;
    }
    if !superseded.is_empty() {
        super::delivery::cancel_messages(&mut m.c, &superseded, m.ctx.now)?;
        m.c.exec(
            "DELETE FROM @.messages WHERE id=ANY($1::text[])",
            &[&superseded],
        )?;
        super::delivery::cancel_agents(&mut m.c, &replaced, m.ctx.now)?;
    }
    let mut counts = BTreeMap::<AgentId, BTreeMap<Topic, u64>>::new();
    for row in m.c.rows(
        "SELECT recipient,topic,count FROM @.inbox_overflow_topics WHERE recipient=ANY($1::text[])",
        &[&recipients],
    )? {
        let agent = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        let topic: String = col(&row, 1)?;
        counts
            .entry(agent)
            .or_default()
            .insert(decode(&encode(&topic)?)?, unsigned(col(&row, 2)?)?);
    }
    let mut top = BTreeMap::<AgentId, (u64, Vec<board_core::OverflowItemCount>)>::new();
    for row in m.c.rows(
        "SELECT a.id,a.overflow_item_count,i.item,i.board_slug,i.number,i.count FROM @.agents a \
         LEFT JOIN LATERAL (SELECT item,board_slug,number,count FROM @.inbox_overflow_items \
         WHERE recipient=a.id ORDER BY count DESC,item LIMIT 50) i ON true \
         WHERE a.id=ANY($1::text[]) ORDER BY a.id,i.count DESC,i.item",
        &[&recipients],
    )? {
        let agent = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        let (_, items) = top
            .entry(agent)
            .or_insert((unsigned(col(&row, 1)?)?, Vec::new()));
        if let Some(item) = col::<Option<&str>>(&row, 2)? {
            items.push(board_core::OverflowItemCount {
                item: item.parse().map_err(invalid)?,
                board: col::<&str>(&row, 3)?.parse().map_err(invalid)?,
                number: unsigned(col(&row, 4)?)?,
                count: unsigned(col(&row, 5)?)?,
            });
        }
    }
    for (agent, &(index, _)) in overflow {
        let message = &mut messages[index];
        let (total, items) = top
            .get(agent)
            .ok_or(StoreError::NotFound { what: "agent" })?;
        let topics = counts
            .get(agent)
            .ok_or_else(|| StoreError::Internal("missing overflow topic".into()))?;
        message.id = MessageId::new();
        message.topic = Some(Topic::Overflow);
        message.subject = Some(board_core::MessageSubject::parse(
            "Inbox notification overflow",
        )?);
        message.body = board_core::inbox::overflow_digest_top(topics, items, *total);
        message.reference = None;
        message.answers = None;
        message.role = Some(board_core::RecipientRole::Member);
    }
    Ok(())
}
