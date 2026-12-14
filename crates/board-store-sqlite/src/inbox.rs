//! Private transactional inbox log, notification admission and retention.
use std::{collections::BTreeMap, sync::Arc};

use board_core::{
    AgentId, BoardId, Cursor, EventTag, InboxEvent, InboxEventBody, Message, MessageId,
    MessageKind, Seq, Settings, Timestamp, Topic,
};
use board_store::{InboxCounts, InboxFilter, InboxPage, MessageSent, SendMessage, StoreError};
use rusqlite::{Connection, OptionalExtension, params, types::Value};

use crate::{
    Result,
    db::{self, Mutation},
};

const UNREAD_LIMIT: u64 = 10_000;
const EVENT_RETENTION: i64 = 30 * 86_400_000;

pub(crate) fn settings(conn: &Connection) -> Result<Settings> {
    let data: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key='inbox'", [], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db::error)?;
    data.map_or_else(|| Ok(Settings::default()), |data| db::decode(&data))
}

pub(crate) fn head(
    conn: &Connection,
    store_id: board_core::StoreId,
    agent: AgentId,
) -> Result<Cursor> {
    conn.query_row(
        "SELECT inbox_seq,inbox_tag FROM agents WHERE id=?",
        [agent.to_string()],
        |r| {
            Ok(Cursor {
                store_id,
                seq: Seq(db::unsigned(r, 0)?),
                tag: EventTag(r.get(1)?),
            })
        },
    )
    .optional()
    .map_err(db::error)?
    .ok_or(StoreError::NotFound { what: "agent" })
}

pub(crate) fn check_cursor(
    conn: &Connection,
    store_id: board_core::StoreId,
    agent: AgentId,
    cursor: &Cursor,
) -> Result<()> {
    if cursor.store_id != store_id {
        return Err(StoreError::SnapshotRequired);
    }
    let latest = head(conn, store_id, agent)?;
    if *cursor == latest || (cursor.seq == Seq::ZERO && cursor.tag == EventTag(0)) {
        return Ok(());
    }
    let tag: Option<u32> = conn
        .query_row(
            "SELECT tag FROM inbox_events WHERE recipient=? AND seq=?",
            params![
                agent.to_string(),
                i64::try_from(cursor.seq.0).map_err(|_| StoreError::SnapshotRequired)?
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    if tag == Some(cursor.tag.0) {
        Ok(())
    } else {
        Err(StoreError::SnapshotRequired)
    }
}

/// The inbox events of `agent` after `cursor`. With `hosted`, each message
/// summary is projected against `agent`'s current grants
/// ([`project_summary`]); the event's `seq`, tag and time are as stored.
pub(crate) fn after(
    conn: &Connection,
    store_id: board_core::StoreId,
    agent: AgentId,
    cursor: &Cursor,
    limit: u32,
    hosted: bool,
) -> Result<Vec<Arc<InboxEvent>>> {
    board_core::PageRequest::new(Some(limit), None)?;
    check_cursor(conn, store_id, agent, cursor)?;
    let mut statement = conn
        .prepare("SELECT data FROM inbox_events WHERE recipient=? AND seq>? ORDER BY seq LIMIT ?")
        .map_err(db::error)?;
    let rows = statement
        .query_map(
            params![agent.to_string(), db::integer(cursor.seq.0)?, limit],
            |r| r.get::<_, String>(0),
        )
        .map_err(db::error)?;
    rows.map(|row| {
        let mut event: InboxEvent = db::decode(&row.map_err(db::error)?)?;
        if hosted && let InboxEventBody::MessageReceived { message } = &mut event.body {
            project_summary(conn, agent, message)?;
        }
        Ok(Arc::new(event))
    })
    .collect()
}

/// Projects a stored message summary of `member`'s inbox events as
/// [`project_hosted`] projects its message: subject, references and
/// structured answers.
pub(crate) fn project_summary(
    conn: &Connection,
    member: AgentId,
    summary: &mut board_core::MessageSummary,
) -> Result<()> {
    let mut message = Message {
        id: summary.id,
        recipient: summary.recipient,
        thread: summary.thread,
        sender: summary.sender,
        kind: summary.kind,
        topic: summary.topic,
        subject: summary.subject.take(),
        body: board_core::MessageBody::parse(UNAVAILABLE_NOTICE).map_err(StoreError::from)?,
        reference: summary.reference.take(),
        created_at: summary.created_at,
        read_at: summary.read_at,
        instructions: None,
        answers: summary.answers.take(),
        role: None,
        urgency: None,
        urgent: false,
    };
    project_hosted(conn, member, &mut message)?;
    summary.subject = message.subject;
    summary.reference = message.reference;
    summary.answers = message.answers;
    Ok(())
}

pub(crate) fn emit(m: &mut Mutation<'_>, agent: AgentId, body: InboxEventBody) -> Result<()> {
    let cursor = head(m.conn, db::store_id(m.conn)?, agent)?;
    let seq = cursor
        .seq
        .0
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("inbox sequence exhausted".into()))?;
    let event = InboxEvent {
        recipient: agent,
        seq: Seq(seq),
        tag: EventTag(rand::random()),
        at: m.ctx.now,
        redacted: false,
        body,
    };
    let mut projection = serde_json::to_value(&event).map_err(db::json_error)?;
    db::strip_presence(&mut projection);
    let event: InboxEvent = serde_json::from_value(projection).map_err(db::json_error)?;
    let value = serde_json::to_value(&event.body).map_err(db::json_error)?;
    m.conn
        .execute(
            "INSERT INTO inbox_events(recipient,seq,tag,at,kind,data) VALUES(?,?,?,?,?,?)",
            params![
                agent.to_string(),
                db::integer(seq)?,
                event.tag.0,
                m.ctx.now.0,
                value["kind"].as_str().unwrap_or("unknown"),
                db::encode(&event)?
            ],
        )
        .map_err(db::error)?;
    m.conn
        .execute(
            "UPDATE agents SET inbox_seq=?,inbox_tag=? WHERE id=?",
            params![db::integer(seq)?, event.tag.0, agent.to_string()],
        )
        .map_err(db::error)?;
    m.inbox_events.push(Arc::new(event));
    Ok(())
}

pub(crate) fn counts(conn: &Connection, agent: AgentId) -> Result<InboxCounts> {
    let unread = unread(conn, agent)?;
    let mut statement = conn.prepare("SELECT topic,count(*) FROM messages WHERE recipient=? AND read_at IS NULL AND topic IS NOT NULL GROUP BY topic").map_err(db::error)?;
    let by_topic = statement
        .query_map([agent.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, db::unsigned(r, 1)?))
        })
        .map_err(db::error)?
        .collect::<std::result::Result<BTreeMap<_, _>, _>>()
        .map_err(db::error)?;
    Ok(InboxCounts { unread, by_topic })
}
pub(crate) fn unread(conn: &Connection, agent: AgentId) -> Result<u64> {
    conn.query_row(
        "SELECT unread_count FROM agents WHERE id=?",
        [agent.to_string()],
        |r| db::unsigned(r, 0),
    )
    .optional()
    .map_err(db::error)?
    .ok_or(StoreError::NotFound { what: "agent" })
}

pub(crate) fn list(
    conn: &Connection,
    store_id: board_core::StoreId,
    agent: AgentId,
    filter: &InboxFilter,
    page: board_core::PageRequest,
) -> Result<InboxPage> {
    board_core::PageRequest::new(Some(page.limit), page.after.clone())?;
    let mut sql = "SELECT data,created_at,id FROM messages WHERE recipient=?".to_owned();
    let mut values: Vec<Value> = vec![agent.to_string().into()];
    if filter.unread_only {
        sql.push_str(" AND read_at IS NULL");
    }
    if let Some(topic) = filter.topic {
        sql.push_str(" AND topic=?");
        values.push(db::enum_text(&topic)?.into());
    }
    if let Some(board) = filter.board {
        sql.push_str(" AND board=?");
        values.push(board.to_string().into());
    }
    if let Some(sender) = filter.sender {
        sql.push_str(" AND sender=?");
        values.push(sender.to_string().into());
    }
    // Keyset on (created_at, id) within this recipient: the token names only
    // the caller's own last message, never the global insertion seq.
    if let Some(after) = page.after {
        let (recipient, created_at, id): (AgentId, i64, MessageId) =
            serde_json::from_str(&after.0).map_err(db::invalid)?;
        if recipient != agent {
            return Err(StoreError::Invalid(
                "page token belongs to a different inbox".into(),
            ));
        }
        sql.push_str(" AND (created_at<? OR (created_at=? AND id<?))");
        values.push(created_at.into());
        values.push(created_at.into());
        values.push(id.to_string().into());
    }
    sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
    values.push((i64::from(page.limit) + 1).into());
    let mut statement = conn.prepare(&sql).map_err(db::error)?;
    let mut rows = statement
        .query_map(rusqlite::params_from_iter(values), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(db::error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db::error)?;
    let more = rows.len() > usize::try_from(page.limit).map_err(db::invalid)?;
    if more {
        rows.pop();
    }
    let next = if more {
        rows.last()
            .map(|(_, created_at, id)| {
                db::encode(&(agent, *created_at, id)).map(board_core::PageToken)
            })
            .transpose()?
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(|(data, _, _)| db::decode(&data))
        .collect::<Result<Vec<Message>>>()?;
    Ok(board_core::Page {
        items,
        next,
        cursor: head(conn, store_id, agent)?,
    })
}

pub(crate) fn send(m: &mut Mutation<'_>, mut command: SendMessage) -> Result<MessageSent> {
    if let Some(reference) = &command.reference {
        reference.validate()?;
    }
    command.recipients.sort_unstable();
    command.recipients.dedup();
    if command.recipients.is_empty() || command.recipients.len() > 100 {
        return Err(StoreError::Invalid(
            "recipients must contain 1 to 100 agents".into(),
        ));
    }
    let sender = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if command.urgent {
        check_urgent_sender(m.conn, sender)?;
    }
    for &recipient in &command.recipients {
        db::active_agent(m.conn, recipient)?;
        if regular_unread(m.conn, recipient)? >= UNREAD_LIMIT {
            return Err(StoreError::Conflict(
                board_core::ConflictReason::InboxFull { recipient },
            ));
        }
    }
    let thread = MessageId::new();
    let mut ids = Vec::with_capacity(command.recipients.len());
    for recipient in command.recipients {
        let mut message = Message {
            id: MessageId::new(),
            recipient,
            thread: Some(thread),
            sender: Some(sender),
            kind: MessageKind::Direct,
            topic: None,
            subject: command.subject.clone(),
            body: command.body.clone(),
            reference: command.reference.clone(),
            created_at: m.ctx.now,
            read_at: None,
            instructions: None,
            answers: None,
            role: Some(board_core::RecipientRole::Direct),
            urgency: None,
            urgent: command.urgent,
        };
        ids.push(message.id);
        insert(m, &mut message)?;
    }
    Ok(MessageSent { thread, ids })
}

/// Only the agents named in `delivery.urgent_senders` may mark a direct
/// message urgent, also when the local administrator sends on behalf of one.
/// The setting is read in the sending transaction, so a concurrent change
/// applies to every send after it commits.
fn check_urgent_sender(conn: &Connection, sender: AgentId) -> Result<()> {
    let name: String = conn
        .query_row(
            "SELECT name FROM agents WHERE id=?",
            [sender.to_string()],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    if settings(conn)?.delivery.is_urgent_sender(&name) {
        Ok(())
    } else {
        Err(StoreError::Forbidden(
            board_store::ForbiddenReason::UrgentSenderRequired,
        ))
    }
}

/// Whether the agent whose request writes this message is a human (the
/// local administrator without an agent identity is not).
fn actor_is_human(m: &Mutation<'_>) -> Result<bool> {
    let Some(actor) = m.ctx.actor.id() else {
        return Ok(false);
    };
    let kind: Option<String> = m
        .conn
        .query_row(
            "SELECT kind FROM agents WHERE id=?",
            [actor.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    Ok(kind.as_deref() == Some("human"))
}

/// The destination status category of a `status` notice: the item's status
/// in the transaction that moved it. `None` for every other message.
fn moved_to(conn: &Connection, message: &Message) -> Result<Option<board_core::StatusCategory>> {
    let item = match (message.topic, message.reference.as_ref()) {
        (Some(Topic::Status), Some(reference)) => reference.item,
        _ => None,
    };
    let Some(item) = item else {
        return Ok(None);
    };
    let category: Option<String> = conn
        .query_row(
            "SELECT s.category FROM items i JOIN statuses s ON s.id=i.status_id WHERE i.id=?",
            [item.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    category
        .map(|category| {
            serde_json::from_value(serde_json::Value::String(category)).map_err(db::json_error)
        })
        .transpose()
}

fn regular_unread(conn: &Connection, agent: AgentId) -> Result<u64> {
    let has_digest:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE recipient=? AND topic='overflow' AND read_at IS NULL)",[agent.to_string()],|r|r.get(0)).map_err(db::error)?;
    Ok(unread(conn, agent)?.saturating_sub(u64::from(has_digest)))
}

fn insert(m: &mut Mutation<'_>, message: &mut Message) -> Result<()> {
    // Delivery lanes: record the classifier's answer with the message; the
    // outbox row's lane comes from it and the recipient's preferences. An
    // overflow aggregate folds many actors' notices, so the last fold's
    // actor does not count.
    let human = message.kind == MessageKind::Notification
        && message.topic != Some(Topic::Overflow)
        && actor_is_human(m)?;
    let moved_to = moved_to(m.conn, message)?;
    message.urgency = Some(board_core::classify(
        message.topic,
        message.kind,
        message.role.unwrap_or(board_core::RecipientRole::Unknown),
        moved_to,
        human,
        message.urgent,
    ));
    let message = &*message;
    let reference = message.reference.as_ref();
    m.conn.execute("INSERT INTO messages(id,recipient,sender,kind,topic,board,item,created_at,read_at,data,thread,subject,body,comment,event_seq,instruction_version) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",params![message.id.to_string(),message.recipient.to_string(),message.sender.map(|v|v.to_string()),db::enum_text(&message.kind)?,message.topic.as_ref().map(db::enum_text).transpose()?,reference.and_then(|r|r.board).map(|v|v.to_string()),reference.and_then(|r|r.item).map(|v|v.to_string()),message.created_at.0,message.read_at.map(|v|v.0),db::encode(message)?,message.thread.map(|id|id.to_string()),message.subject.as_ref().map(board_core::MessageSubject::as_str),message.body.as_str(),reference.and_then(|r|r.comment).map(|id|id.to_string()),reference.and_then(|r|r.seq).map(|seq|db::integer(seq.0)).transpose()?,reference.and_then(|r|r.instruction_version).map(db::integer).transpose()?]).map_err(db::error)?;
    m.conn
        .execute(
            "UPDATE agents SET unread_count=unread_count+1 WHERE id=?",
            [message.recipient.to_string()],
        )
        .map_err(db::error)?;
    emit(
        m,
        message.recipient,
        InboxEventBody::MessageReceived {
            message: board_core::MessageSummary::from(message),
        },
    )?;
    let head = head(m.conn, db::store_id(m.conn)?, message.recipient)?;
    m.conn
        .execute(
            "UPDATE messages SET inbox_seq=? WHERE id=?",
            params![db::integer(head.seq.0)?, message.id.to_string()],
        )
        .map_err(db::error)?;
    crate::delivery::enqueue(m, message, human)
}

pub(crate) fn read(m: &mut Mutation<'_>, ids: Vec<MessageId>) -> Result<Vec<Message>> {
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let mut messages = Vec::with_capacity(ids.len());
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        if !seen.insert(id) {
            continue;
        }
        let mut message: Message = message_for(m.conn, agent, id)?;
        if message.read_at.is_none() {
            message.read_at = Some(m.ctx.now);
        }
        if matches!(
            message.topic,
            Some(Topic::BoardJoined | Topic::InstructionsChanged)
        ) && let Some(reference) = &message.reference
            && let (Some(board), Some(version)) = (reference.board, reference.instruction_version)
        {
            message.instructions = m
                .conn
                .query_row(
                    "SELECT text FROM instruction_revisions WHERE board=? AND version=?",
                    params![board.to_string(), db::integer(version)?],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db::error)?;
        }
        messages.push(message);
    }
    let ids = messages.iter().map(|m| m.id).collect();
    mark(m, Some(ids))?;
    Ok(messages)
}
fn message_for(conn: &Connection, agent: AgentId, id: MessageId) -> Result<Message> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM messages WHERE recipient=? AND id=?",
            params![agent.to_string(), id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    db::decode(&data.ok_or(StoreError::NotFound { what: "message" })?)
}

/// The body of a board notice whose board or task has no current grant.
const UNAVAILABLE_NOTICE: &str = "Notification from an unavailable board.";

/// Projects a stored message of `member`'s own inbox for a hosted read,
/// against the grants in the reading transaction. A direct message is
/// returned as stored. The recipient keeps every notice (its id, kind,
/// topic, sender and times), and a notice keeps its board-derived text and
/// references only while `member` holds a grant on the board that it names
/// and on its task's current board. Without one, the notice has no subject,
/// no instructions, no structured answers, only the references that
/// `member` holds a grant for, and a neutral body. A move notice also needs a grant on the source board
/// of its event. A member-removed notice keeps only its removal headline,
/// with the board slug only under a grant on that board. An overflow digest
/// lists tasks of many boards and gets a neutral body. A duplicate notice
/// names its counterpart only with a grant on the board that its source
/// event names; otherwise, or when the event is gone, it gets the wording
/// that names only `member`'s own task. The text of a board's instruction
/// revision needs a grant on that board.
pub(crate) fn project_hosted(
    conn: &Connection,
    member: AgentId,
    message: &mut Message,
) -> Result<()> {
    if message.kind != MessageKind::Notification {
        return Ok(());
    }
    let reference = message.reference.clone().unwrap_or_default();
    let board_granted = match reference.board {
        Some(board) => db::is_board_member(conn, board, member)?,
        None => true,
    };
    let item_granted = match reference.item {
        Some(item) => item_board_granted(conn, item, member)?,
        None => true,
    };
    if message.topic == Some(Topic::MemberRemoved) {
        let first = message.body.as_str().lines().next().unwrap_or_default();
        let actor = first
            .split_once(" removed you from board ")
            .map(|(actor, _)| actor);
        let text = match (actor, board_granted && reference.board.is_some()) {
            (Some(_), true) => first.to_owned(),
            (Some(actor), false) => format!("{actor} removed you from a board."),
            (None, _) => "You were removed from a board.".to_owned(),
        };
        if !board_granted {
            message.subject = Some(
                board_core::MessageSubject::parse("Removed from a board")
                    .map_err(StoreError::from)?,
            );
            message.reference = None;
        }
        message.body = board_core::MessageBody::parse(&text).map_err(StoreError::from)?;
        return Ok(());
    }
    if message.topic == Some(Topic::Overflow) {
        message.body = board_core::MessageBody::parse(
            "Many notices arrived at once. List the inbox for the newest ones.",
        )
        .map_err(StoreError::from)?;
        return Ok(());
    }
    let source_granted =
        message.topic != Some(Topic::Board) || named_board_granted(conn, member, message)?;
    if !(board_granted && item_granted && source_granted) {
        message.subject = None;
        message.instructions = None;
        message.answers = None;
        message.body =
            board_core::MessageBody::parse(UNAVAILABLE_NOTICE).map_err(StoreError::from)?;
        message.reference = message.reference.take().and_then(|mut reference| {
            if !board_granted || !source_granted {
                reference.board = None;
                reference.instruction_version = None;
            }
            if !item_granted || !source_granted {
                reference.item = None;
                reference.comment = None;
            }
            reference.seq = None;
            (reference != board_core::MessageRef::default()).then_some(reference)
        });
        return Ok(());
    }
    if message.instructions.is_some() && reference.board.is_none() {
        message.instructions = None;
    }
    if message.topic == Some(Topic::Duplicate) && !named_board_granted(conn, member, message)? {
        let text = match own_duplicate_task(conn, &reference)? {
            Some((own, canonical)) => board_core::inbox::own_task_duplicate_body(&own, canonical),
            None => "A task was marked as a duplicate.".to_owned(),
        };
        message.body = board_core::MessageBody::parse(&text).map_err(StoreError::from)?;
    }
    Ok(())
}

/// The recipient's own task of a duplicate notice, as `board#number title`
/// read from the task's current board and title, and whether the task is
/// the canonical one: a relation event is about the canonical task, and a
/// move or release event about the duplicate, so a notice whose task is not
/// that event's task is the canonical owner's. `None` when the task or the
/// source event is gone.
fn own_duplicate_task(
    conn: &Connection,
    reference: &board_core::MessageRef,
) -> Result<Option<(String, bool)>> {
    let (Some(item), Some(seq)) = (reference.item, reference.seq) else {
        return Ok(None);
    };
    let event: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT item_id,kind FROM events WHERE seq=?",
            [db::integer(seq.0)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db::error)?;
    let Some((Some(event_item), kind)) = event else {
        return Ok(None);
    };
    let canonical = kind == "relations_changed" || event_item != item.to_string();
    let own: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT b.slug,i.number,i.title FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=?",
            [item.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db::error)?;
    Ok(own.map(|(slug, number, title)| (format!("{slug}#{number} {title}"), canonical)))
}

/// Whether `member` holds a grant on the current board of `item`; `false`
/// for an item that is gone.
fn item_board_granted(
    conn: &Connection,
    item: board_core::ItemId,
    member: AgentId,
) -> Result<bool> {
    let board: Option<String> = conn
        .query_row(
            "SELECT board_id FROM items WHERE id=?",
            [item.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?;
    match board {
        Some(board) => db::is_board_member(conn, board.parse().map_err(db::invalid)?, member),
        None => Ok(false),
    }
}

/// Whether `member` holds a grant on the board that a duplicate notice or a
/// move notice names besides its own task, as the notice's source event
/// gives it (the same board that the notice's admission checked): a
/// duplicate's counterpart board, or a move's source board. `false` when the
/// source event is gone.
fn named_board_granted(conn: &Connection, member: AgentId, message: &Message) -> Result<bool> {
    use board_core::{EventBody, HandOffReason, MoveReason};

    let Some((Some(own), Some(seq))) = message
        .reference
        .as_ref()
        .map(|reference| (reference.board, reference.seq))
    else {
        return Ok(false);
    };
    let row: Option<(Option<String>, String, String)> = conn
        .query_row(
            "SELECT board_id,kind,data FROM events WHERE seq=?",
            [db::integer(seq.0)?],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db::error)?;
    let Some((Some(event_board), kind, data)) = row else {
        return Ok(false);
    };
    let event_board: BoardId = event_board.parse().map_err(db::invalid)?;
    let Ok(Some(body)) = EventBody::decode(&kind, db::decode(&data)?) else {
        return Ok(false);
    };
    let named = if message.topic == Some(Topic::Board) {
        match &body {
            EventBody::ItemBoardChanged { from, .. } => Some(from.board_id),
            _ => None,
        }
    } else if own == event_board {
        relation_board_id(&body).or(match &body {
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
                .as_ref()
                .map(|canonical| canonical.board_id),
            _ => None,
        })
    } else {
        Some(event_board)
    };
    named.map_or(Ok(false), |board| db::is_board_member(conn, board, member))
}

/// Projects each message of a hosted inbox read ([`project_hosted`]).
pub(crate) fn project_all(
    conn: &Connection,
    member: AgentId,
    messages: &mut [Message],
) -> Result<()> {
    messages
        .iter_mut()
        .try_for_each(|message| project_hosted(conn, member, message))
}

pub(crate) fn mark(m: &mut Mutation<'_>, ids: Option<Vec<MessageId>>) -> Result<Vec<MessageId>> {
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let messages = if let Some(ids) = ids {
        let mut seen = std::collections::BTreeSet::new();
        ids.into_iter()
            .filter(|id| seen.insert(*id))
            .map(|id| message_for(m.conn, agent, id))
            .collect::<Result<Vec<_>>>()?
    } else {
        db::rows::<Message>(
            m.conn,
            "SELECT data FROM messages WHERE recipient=? AND read_at IS NULL ORDER BY seq",
            vec![agent.to_string().into()],
        )?
    };
    let mut changed = Vec::new();
    for mut message in messages {
        if message.read_at.is_some() {
            continue;
        }
        message.read_at = Some(m.ctx.now);
        m.conn
            .execute(
                "UPDATE messages SET read_at=?,data=? WHERE id=?",
                params![m.ctx.now.0, db::encode(&message)?, message.id.to_string()],
            )
            .map_err(db::error)?;
        if message.topic == Some(Topic::Overflow) {
            clear_overflow(m.conn, agent)?;
        }
        changed.push(message.id);
    }
    m.conn
        .execute(
            "UPDATE agents SET unread_count=unread_count-? WHERE id=?",
            params![
                i64::try_from(changed.len()).map_err(db::invalid)?,
                agent.to_string()
            ],
        )
        .map_err(db::error)?;
    for chunk in changed.chunks(1000) {
        emit(
            m,
            agent,
            InboxEventBody::MessagesRead {
                ids: chunk.to_vec(),
            },
        )?;
    }
    crate::delivery::cancel_agent(m.conn, agent, m.ctx.now)?;
    Ok(changed)
}
fn clear_overflow(conn: &Connection, agent: AgentId) -> Result<()> {
    conn.execute(
        "UPDATE agents SET overflow_item_count=0 WHERE id=?",
        [agent.to_string()],
    )
    .map_err(db::error)?;
    conn.execute(
        "DELETE FROM inbox_overflow_topics WHERE recipient=?",
        [agent.to_string()],
    )
    .map_err(db::error)?;
    conn.execute(
        "DELETE FROM inbox_overflow_items WHERE recipient=?",
        [agent.to_string()],
    )
    .map_err(db::error)?;
    Ok(())
}

/// Cancel the superseded digest in the enclosing notification transaction.
fn cancel_superseded_digest_deliveries(
    conn: &Connection,
    message: MessageId,
    now: Timestamp,
) -> Result<()> {
    crate::delivery::cancel_message(conn, message, now)
}

fn has_notice_board_access(m: &Mutation<'_>, board: BoardId, recipient: AgentId) -> Result<bool> {
    Ok(!m.admin_grants_only || db::is_board_member(m.conn, board, recipient)?)
}

pub(crate) fn admit_notification(
    m: &mut Mutation<'_>,
    mut message: Message,
    quoted_board: Option<BoardId>,
) -> Result<()> {
    let agent = message.recipient;
    let reference_board = message
        .reference
        .as_ref()
        .and_then(|reference| reference.board);
    if message.topic != Some(Topic::MemberRemoved)
        && let Some(board) = reference_board
        && !has_notice_board_access(m, board, agent)?
    {
        return Ok(());
    }
    if let Some(board) = quoted_board
        && Some(board) != reference_board
        && !has_notice_board_access(m, board, agent)?
    {
        return Ok(());
    }
    if regular_unread(m.conn, agent)? < UNREAD_LIMIT {
        return insert(m, &mut message);
    }
    let topic = message
        .topic
        .as_ref()
        .map(db::enum_text)
        .transpose()?
        .unwrap_or_else(|| "unknown".into());
    m.conn.execute("INSERT INTO inbox_overflow_topics(recipient,topic,count) VALUES(?,?,1) ON CONFLICT(recipient,topic) DO UPDATE SET count=count+1",params![agent.to_string(),topic]).map_err(db::error)?;
    if let Some(item) = message.reference.as_ref().and_then(|r| r.item) {
        // The digest needs the board slug and the item number only.
        let (board_slug, number): (String, i64) = m
            .conn
            .query_row(
                "SELECT b.slug,i.number FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=?",
                [item.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db::error)?
            .ok_or(StoreError::NotFound { what: "item" })?;
        let added=m.conn.execute("INSERT OR IGNORE INTO inbox_overflow_items(recipient,item,board_slug,number,count) VALUES(?,?,?,?,0)",params![agent.to_string(),item.to_string(),board_slug,number]).map_err(db::error)?;
        m.conn
            .execute(
                "UPDATE inbox_overflow_items SET count=count+1 WHERE recipient=? AND item=?",
                params![agent.to_string(), item.to_string()],
            )
            .map_err(db::error)?;
        if added > 0 {
            m.conn
                .execute(
                    "UPDATE agents SET overflow_item_count=overflow_item_count+1 WHERE id=?",
                    [agent.to_string()],
                )
                .map_err(db::error)?;
        }
    }
    let old: Option<String> = m
        .conn
        .query_row(
            "SELECT id FROM messages WHERE recipient=? AND topic='overflow' AND read_at IS NULL",
            [agent.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    if let Some(id) = old {
        let id: MessageId = id.parse()?;
        cancel_superseded_digest_deliveries(m.conn, id, m.ctx.now)?;
        m.conn
            .execute("DELETE FROM messages WHERE id=?", [id.to_string()])
            .map_err(db::error)?;
        m.conn
            .execute(
                "UPDATE agents SET unread_count=unread_count-1 WHERE id=?",
                [agent.to_string()],
            )
            .map_err(db::error)?;
        crate::delivery::cancel_agent(m.conn, agent, m.ctx.now)?;
        emit(
            m,
            agent,
            InboxEventBody::MessagesRemoved {
                ids: vec![id],
                reason: board_core::MessageRemovalReason::Superseded,
            },
        )?;
    }
    let mut topics = m
        .conn
        .prepare("SELECT topic,count FROM inbox_overflow_topics WHERE recipient=? ORDER BY topic")
        .map_err(db::error)?;
    let topics = topics
        .query_map([agent.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, db::unsigned(r, 1)?))
        })
        .map_err(db::error)?
        .map(|row| {
            let (topic, count) = row.map_err(db::error)?;
            Ok((db::decode::<Topic>(&db::encode(&topic)?)?, count))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut items=m.conn.prepare("SELECT item,board_slug,number,count FROM inbox_overflow_items WHERE recipient=? ORDER BY count DESC,item LIMIT 50").map_err(db::error)?;
    let items = items
        .query_map([agent.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                db::unsigned(r, 2)?,
                db::unsigned(r, 3)?,
            ))
        })
        .map_err(db::error)?
        .map(|row| {
            let (item, board, number, count) = row.map_err(db::error)?;
            Ok(board_core::OverflowItemCount {
                item: item.parse()?,
                board: board.parse()?,
                number,
                count,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let total_items: u64 = m
        .conn
        .query_row(
            "SELECT overflow_item_count FROM agents WHERE id=?",
            [agent.to_string()],
            |r| db::unsigned(r, 0),
        )
        .map_err(db::error)?;
    let body = board_core::inbox::overflow_digest_top(&topics, &items, total_items);
    message.id = MessageId::new();
    message.topic = Some(Topic::Overflow);
    message.subject = Some(board_core::MessageSubject::parse(
        "Inbox notification overflow",
    )?);
    message.body = body;
    message.reference = None;
    message.answers = None;
    // The aggregate covers notices of many items and roles, so not the role
    // of the last folded one; `member` keeps the overflow topic at digest.
    message.role = Some(board_core::RecipientRole::Member);
    insert(m, &mut message)
}

pub(crate) fn prune(
    conn: &Connection,
    now: Timestamp,
    admin_grants_only: bool,
) -> Result<Vec<Arc<InboxEvent>>> {
    let retention = settings(conn)?.inbox.read_retention;
    let retention_ms = i64::try_from(retention)
        .map_err(db::invalid)?
        .saturating_mul(1000);
    let ctx = board_store::WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now,
        idempotency: None,
        surface: None,
    };
    let mut m = Mutation {
        conn,
        ctx: &ctx,
        admin_grants_only,
        replay_admin_boards: Vec::new(),
        now_at_write: now,
        events: Vec::new(),
        inbox_events: Vec::new(),
        mention_notices: Vec::new(),
        replayed: false,
        checkpoint: false,
        revoked_agents: Vec::new(),
        deleted_board_grants: Vec::new(),
    };
    loop {
        let mut statement = conn
            .prepare(
                "SELECT recipient,id FROM messages WHERE read_at<? ORDER BY read_at LIMIT 1000",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map([now.0.saturating_sub(retention_ms)], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db::error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?;
        if rows.is_empty() {
            break;
        }
        let mut removed: BTreeMap<AgentId, Vec<MessageId>> = BTreeMap::new();
        for (agent, id) in rows {
            conn.execute("DELETE FROM messages WHERE id=?", [&id])
                .map_err(db::error)?;
            removed.entry(agent.parse()?).or_default().push(id.parse()?);
        }
        for (agent, ids) in removed {
            emit(
                &mut m,
                agent,
                InboxEventBody::MessagesRemoved {
                    ids,
                    reason: board_core::MessageRemovalReason::Expired,
                },
            )?;
        }
    }
    conn.execute(
        "DELETE FROM inbox_events WHERE at<?",
        [now.0.saturating_sub(EVENT_RETENTION)],
    )
    .map_err(db::error)?;
    conn.execute("DELETE FROM instruction_revisions WHERE NOT EXISTS(SELECT 1 FROM boards WHERE boards.id=instruction_revisions.board AND boards.instructions_version=instruction_revisions.version) AND NOT EXISTS(SELECT 1 FROM messages WHERE messages.board=instruction_revisions.board AND messages.instruction_version=instruction_revisions.version)",[]).map_err(db::error)?;
    Ok(m.inbox_events)
}

/// Derives messages from the same committed event and transaction state.
pub(crate) fn notify_event(
    m: &mut Mutation<'_>,
    event: &board_core::Event,
    explicit_before: Option<&board_core::ItemDetail>,
    suppression: db::NotificationSuppression<'_>,
) -> Result<()> {
    use board_core::{EventBody, HandOffReason, MoveReason, NotificationItemState};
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
    let relevant = matches!(
        &event.body,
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
    ) || matches!(&event.body, EventBody::ItemUpdated { fields, .. } if fields.iter().any(|field| field == "open_deps" || field == "waiting_on"))
        || matches!(&event.body, EventBody::ItemUpdated { changes: Some(changes), .. } | EventBody::CommentEdited { changes: Some(changes), .. } if changes.iter().any(|change| matches!(change, board_core::ItemChange::Mentions { added, .. } if !added.is_empty())));
    if !relevant {
        return Ok(());
    }
    let board: board_core::Board = db::one(m.conn, "boards", board_id, "board")?;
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
            .map(|duplicate| crate::queries::related_item(m.conn, duplicate.id))
            .transpose()?,
        _ => None,
    };
    let duplicate_canonical_owner = duplicate_canonical
        .as_ref()
        .map(|canonical| {
            db::one::<board_core::ItemDetail>(m.conn, "items", canonical.id, "canonical item")
                .map(|detail| detail.card.owner)
        })
        .transpose()?
        .flatten();
    let related_board_id = relation_board_id(&event.body).or_else(|| {
        duplicate_canonical
            .as_ref()
            .map(|canonical| canonical.board_id)
    });
    let related_board_slug = related_board_id
        .map(|related_board| {
            if related_board == board_id {
                Ok(board.slug.clone())
            } else {
                let slug: String = m
                    .conn
                    .query_row(
                        "SELECT slug FROM boards WHERE id=?",
                        [related_board.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(db::error)?;
                board_core::BoardSlug::parse(&slug).map_err(db::invalid)
            }
        })
        .transpose()?;
    if matches!(&event.body, EventBody::BoardCreated { .. })
        || matches!(&event.body,EventBody::BoardUpdated{fields,..} if fields.iter().any(|f|f=="instructions"))
    {
        m.conn.execute("INSERT INTO instruction_revisions(board,version,text,created_at,created_by) VALUES(?,?,?,?,?)",params![board_id.to_string(),db::integer(board.instructions_version)?,board.instructions.as_str(),m.ctx.now.0,m.ctx.actor.id().ok_or(StoreError::Unauthorized)?.to_string()]).map_err(db::error)?;
    }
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
            None => db::one::<board_core::ItemDetail>(m.conn, "items", *item_id, "item")?.card,
        }),
        EventBody::CommentAdded { comment, .. } | EventBody::CommentEdited { comment, .. } => {
            Some(db::one::<board_core::ItemDetail>(m.conn, "items", comment.item_id, "item")?.card)
        }
        EventBody::ReactionAdded { item_id, .. } => {
            Some(db::one::<board_core::ItemDetail>(m.conn, "items", *item_id, "item")?.card)
        }
        _ => None,
    };
    let mut before_card = if matches!(&event.body, EventBody::ItemCreated { .. }) {
        None
    } else {
        after_card.clone()
    };
    if let Some(explicit_before) = explicit_before {
        before_card = Some(explicit_before.card.clone());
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
    if explicit_before.is_none()
        && let (Some(before), Some(waiting)) =
            (before_card.as_mut(), clear_wait_from_event(&event.body))
    {
        before.waiting_on = Some(waiting.clone());
    }
    let state = |item: board_core::ItemCard,
                 known_subscribers: Option<&[board_core::SubscriptionRef]>|
     -> Result<NotificationItemState> {
        let status: board_core::Status = db::one(m.conn, "statuses", item.status_id, "status")?;
        let subscriber_levels = match known_subscribers {
            Some(subscribers) => subscribers
                .iter()
                .map(|subscription| (subscription.agent.id, subscription.level))
                .collect(),
            None => db::subscriber_levels(m.conn, item.id)?,
        };
        Ok(NotificationItemState {
            item,
            status_name: status.name,
            subscriber_levels,
        })
    };
    let before = before_card
        .map(|item| {
            state(
                item,
                explicit_before.map(|detail| detail.subscribers.as_slice()),
            )
        })
        .transpose()?;
    let after = after_card.map(|item| state(item, None)).transpose()?;
    let board_watch_notifications = board_watch_notifications(m, event, &board)?;
    let MentionContext {
        item: mention_item,
        comment: mention_comment,
        recipients: mut mention_recipients,
    } = mention_context(m.conn, &event.body)?;
    let thread_participants = thread_participants(m.conn, &event.body)?;
    let reaction_recipient = crate::comment_edits::reaction_recipient(m.conn, &event.body)?;
    if let Some(actor) = event.actor {
        mention_recipients.remove(&actor);
    }
    if !suppression.mentions.is_empty() {
        mention_recipients.retain(|recipient, _| !suppression.mentions.contains(recipient));
    }
    let members = if matches!(&event.body,EventBody::BoardUpdated{fields,..} if fields.iter().any(|f|f=="instructions"))
    {
        let mut statement = m
            .conn
            .prepare("SELECT agent_id FROM board_members WHERE board_id=? ORDER BY agent_id")
            .map_err(db::error)?;
        statement
            .query_map([board_id.to_string()], |r| r.get::<_, String>(0))
            .map_err(db::error)?
            .map(|r| r.map_err(db::error)?.parse().map_err(StoreError::from))
            .collect::<Result<Vec<AgentId>>>()?
    } else {
        Vec::new()
    };
    let mut candidates = std::collections::BTreeSet::new();
    for state in before.iter().chain(after.iter()) {
        if let Some(owner) = &state.item.owner {
            candidates.insert(owner.id);
        }
        if let Some(waiting_on) = &state.item.waiting_on {
            candidates.insert(waiting_on.id);
        }
        candidates.extend(state.subscriber_levels.iter().map(|(id, _)| *id));
    }
    if let EventBody::ItemUpdated {
        changes: Some(changes),
        ..
    } = &event.body
    {
        candidates.extend(changes.iter().filter_map(|change| {
            match change {
                board_core::ItemChange::WaitingOn { from, .. } => from
                    .as_ref()
                    .and_then(|waiting| waiting.asker.as_ref())
                    .map(|asker| asker.id),
                _ => None,
            }
        }));
    }
    candidates.extend(members.iter().copied());
    if let Some(owner) = &duplicate_canonical_owner {
        candidates.insert(owner.id);
    }
    if let EventBody::MemberJoined { agent, .. } = &event.body {
        candidates.insert(agent.id);
    }
    if let EventBody::MemberLeft {
        agent, admin: true, ..
    } = &event.body
    {
        candidates.insert(agent.id);
    }
    if let EventBody::MemberRoleChanged { agent, .. } = &event.body {
        candidates.insert(agent.id);
    }
    candidates.extend(mention_recipients.keys().copied());
    candidates.extend(thread_participants.iter().copied());
    candidates.extend(reaction_recipient);
    let mut active_agents = Vec::with_capacity(candidates.len());
    for agent in candidates {
        let active: bool = m
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND state='active' \
                 AND (expires_at IS NULL OR expires_at>?))",
                params![agent.to_string(), m.ctx.now.0],
                |r| r.get(0),
            )
            .map_err(db::error)?;
        if active {
            active_agents.push(agent);
        }
    }
    let notify_self = settings(m.conn)?.inbox.notify_self;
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
        && (notify_self || Some(agent.id) != event.actor)
    {
        notifications.push(member_removed_notification(
            m, event, &board, agent.id, *released,
        )?);
    }
    let move_source = match &event.body {
        EventBody::ItemBoardChanged { from, .. } => Some(from.board_id),
        _ => None,
    };
    // A board watch covers recipients without an admissible item notice.
    // An addressed mention below takes precedence over either notice.
    let mut notified = notifications
        .iter()
        .map(|notification| notification.recipient)
        .collect::<std::collections::BTreeSet<_>>();
    for notification in board_watch_notifications {
        let recipient = notification.recipient;
        if !notify_self && Some(recipient) == event.actor {
            continue;
        }
        if !notified.insert(recipient) {
            let Some(source) = move_source else {
                continue;
            };
            if has_notice_board_access(m, source, recipient)? {
                continue;
            }
        }
        notifications.push(notification);
    }
    notifications.retain(|notification| !suppression.recipients.contains(&notification.recipient));
    // Decide every mention notice first: a recipient whose `mentioned` notice
    // is sent gets only that one, while one whose notice is coalesced or
    // rate-limited keeps its ordinary subscriber or owner notice. Notices
    // sent earlier in this event count toward the per-mentioner cap.
    let mut mention_decisions = Vec::new();
    if let Some(item) = &mention_item {
        let mut sent_in_event = 0_u64;
        for (recipient, agent) in mention_recipients {
            if Some(recipient) == event.actor
                || !active_agents.contains(&recipient)
                || !has_notice_board_access(m, board_id, recipient)?
            {
                continue;
            }
            let notice = mention_notice_status(m, event, item.id, recipient, sent_in_event)?;
            if notice == board_core::MentionNoticeStatus::Sent {
                sent_in_event += 1;
            }
            mention_decisions.push((recipient, agent, notice));
        }
    }
    notifications.retain(|notification| {
        !mention_decisions.iter().any(|(recipient, _, notice)| {
            *recipient == notification.recipient && *notice == board_core::MentionNoticeStatus::Sent
        })
    });
    let mut without_counterpart = None;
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
            && !has_notice_board_access(m, board, notification.recipient)?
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
        admit_notification(m, notification_message(m, notification), quoted_board)?;
    }
    if let Some(item) = mention_item {
        let mut notice_agents = Vec::new();
        for (recipient, agent, notice) in mention_decisions {
            if notice == board_core::MentionNoticeStatus::Sent {
                let subject = if let Some(comment) = mention_comment {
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
                let subject = subject
                    .chars()
                    .take(board_core::limits::MAX_MESSAGE_SUBJECT_CHARS)
                    .collect::<String>();
                let body = if mention_comment.is_some() {
                    "You were mentioned in a comment."
                } else {
                    "You were mentioned in this item."
                };
                let reference = board_core::MessageRef {
                    board: Some(board_id),
                    item: Some(item.id),
                    comment: mention_comment.map(|comment| comment.id),
                    seq: Some(event.seq),
                    ..board_core::MessageRef::default()
                };
                admit_notification(
                    m,
                    Message {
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
                    },
                    None,
                )?;
                notice_agents.push(recipient.to_string());
            }
            m.mention_notices
                .push(board_core::MentionNotice { agent, notice });
        }
        if !notice_agents.is_empty() {
            m.conn
                .execute(
                    "UPDATE mention_events SET notice_agents=? WHERE seq=?",
                    params![db::encode(&notice_agents)?, db::integer(event.seq.0)?],
                )
                .map_err(db::error)?;
        }
    }
    Ok(())
}

/// The inbox message of one notification.
fn notification_message(m: &Mutation<'_>, notification: board_core::Notification) -> Message {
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
    }
}

/// Whether `body` is the marker of a wait whose target expired.
fn is_expiry_marker(body: &board_core::EventBody) -> bool {
    matches!(
        body,
        board_core::EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(
                change,
                board_core::ItemChange::WaitingOn { target_expired: true, .. }
            ))
    )
}

/// The notice of an expiry marker. It goes to the asker of the wait only, so
/// it reads the board id and slug, the asker and the settings: not the board
/// data (its instructions), not the states or the subscribers of the item.
fn notify_expiry_marker(
    m: &mut Mutation<'_>,
    event: &board_core::Event,
    board_id: board_core::BoardId,
) -> Result<()> {
    let board_core::EventBody::ItemUpdated {
        changes: Some(changes),
        ..
    } = &event.body
    else {
        return Ok(());
    };
    let Some(asker) = changes.iter().find_map(|change| match change {
        board_core::ItemChange::WaitingOn { from, to, .. } => to
            .as_ref()
            .or(from.as_ref())
            .and_then(|snapshot| snapshot.asker.as_deref()),
        _ => None,
    }) else {
        return Ok(());
    };
    let slug: String = m
        .conn
        .query_row(
            "SELECT slug FROM boards WHERE id=?",
            [board_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound { what: "board" })?;
    let active: bool = m
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND state='active' \
             AND (expires_at IS NULL OR expires_at>?))",
            params![asker.id.to_string(), m.ctx.now.0],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    let active_agents = if active { vec![asker.id] } else { Vec::new() };
    // The notice reads the id and the slug of the board only; the other
    // fields of the summary are not read for a marker.
    let summary = board_core::BoardSummary {
        id: board_id,
        slug: board_core::BoardSlug::parse(&slug).map_err(db::invalid)?,
        name: String::new(),
        description: String::new(),
        move_policy: board_core::MovePolicy::default(),
        estimate_scale: board_core::EstimateScale::default(),
        instructions_version: 0,
        version: 0,
        created_by: asker.clone(),
        created_at: event.at,
        updated_at: event.at,
    };
    let notify_self = settings(m.conn)?.inbox.notify_self;
    let notifications = board_core::notifications(board_core::NotificationChange {
        event: &event.body,
        board: &summary,
        related_board_slug: None,
        duplicate_canonical: None,
        duplicate_canonical_owner: None,
        before: None,
        after: None,
        members: &[],
        active_agents: &active_agents,
        thread_participants: &[],
        reaction_recipient: None,
        actor: m.ctx.actor.id(),
        actor_name: &event.actor_name,
        notify_self,
        seq: event.seq,
        counterpart_hidden: false,
    });
    for notification in notifications {
        admit_notification(m, notification_message(m, notification), None)?;
    }
    Ok(())
}

/// Returns the root author, reply authors and agents mentioned in one thread.
fn thread_participants(
    conn: &Connection,
    body: &board_core::EventBody,
) -> Result<Vec<board_core::AgentId>> {
    let board_core::EventBody::CommentAdded {
        reply_to: Some(root),
        ..
    } = body
    else {
        return Ok(Vec::new());
    };
    let mut statement = conn
        .prepare(
            "SELECT p.agent_id FROM comment_thread_participants AS p \
             JOIN comments AS root ON root.id=p.root_id \
             JOIN items AS item ON item.id=root.item_id \
             JOIN board_members AS member ON member.board_id=item.board_id AND member.agent_id=p.agent_id \
             WHERE p.root_id=?1 ORDER BY p.agent_id",
        )
        .map_err(db::error)?;
    statement
        .query_map([root.to_string()], |row| row.get::<_, String>(0))
        .map_err(db::error)?
        .map(|row| row.map_err(db::error)?.parse().map_err(StoreError::from))
        .collect()
}

/// Builds the board-wide notices selected by this event's watch levels.
fn board_watch_notifications(
    m: &Mutation<'_>,
    event: &board_core::Event,
    board: &board_core::Board,
) -> Result<Vec<board_core::Notification>> {
    use board_core::{EventBody, MessageBody, MessageRef, MessageSubject, Topic};

    let (item, topic, levels, status_message) = match &event.body {
        EventBody::ItemCreated { item, .. } if item.board_id == board.id => {
            (item, Topic::ItemCreated, "('new','all')", None)
        }
        EventBody::ItemBoardChanged {
            item,
            departure: false,
            ..
        } if item.board_id == board.id => (item, Topic::ItemCreated, "('new','all')", None),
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
            let category: String = m
                .conn
                .query_row(
                    "SELECT category FROM statuses WHERE id=?",
                    [item.status_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            if category != "done" {
                return Ok(Vec::new());
            }
            (item, Topic::Status, "('all')", message.as_ref())
        }
        _ => return Ok(Vec::new()),
    };

    let mut statement = m
        .conn
        .prepare(&format!(
            "SELECT w.agent_id FROM board_watches w \
             JOIN agents a ON a.id=w.agent_id \
             WHERE w.board_id=? AND w.level IN {levels} AND a.state='active' \
             ORDER BY w.agent_id"
        ))
        .map_err(db::error)?;
    let rows = statement
        .query_map([board.id.to_string()], |row| row.get::<_, String>(0))
        .map_err(db::error)?;
    let recipients = rows
        .map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
        .collect::<Result<Vec<AgentId>>>()?;
    let suffix = match topic {
        Topic::ItemCreated => "New item",
        Topic::Status => "Moved into a done status",
        _ => return Err(StoreError::Internal("invalid board-watch topic".into())),
    };
    let subject: String = format!("{}#{} {}: {suffix}", board.slug, item.number, item.title)
        .chars()
        .take(board_core::limits::MAX_MESSAGE_SUBJECT_CHARS)
        .collect();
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
    let subject = MessageSubject::parse(&subject).map_err(StoreError::from)?;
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
    m: &Mutation<'_>,
    event: &board_core::Event,
    board: &board_core::Board,
    recipient: AgentId,
    released: bool,
) -> Result<board_core::Notification> {
    use board_core::{MessageBody, MessageRef, MessageSubject, Notification, Topic};

    const CLAIM_LIMIT: usize = 10;
    let claim_query_limit = i64::try_from(CLAIM_LIMIT + 1).map_err(db::invalid)?;
    let mut statement = m
        .conn
        .prepare(
            "SELECT i.key,i.number,i.title FROM items i \
             JOIN statuses s ON s.id=i.status_id \
             WHERE i.board_id=? AND i.owner=? AND s.category<>'done' \
             ORDER BY i.number LIMIT ?",
        )
        .map_err(db::error)?;
    let claims = statement
        .query_map(
            params![
                board.id.to_string(),
                recipient.to_string(),
                claim_query_limit
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(db::error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db::error)?;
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
        for (key, number, title) in claims.iter().take(CLAIM_LIMIT) {
            let reference = if let Some(key) = key {
                format!("{}/{}", board.slug, key)
            } else {
                let number = u32::try_from(*number).map_err(db::invalid)?;
                format!("{}#{}", board.slug, number)
            };
            body.push_str("\n- ");
            body.push_str(&reference);
            body.push(' ');
            body.push_str(title);
        }
        if more_claims {
            body.push_str(if released {
                "\n- And more released claims."
            } else {
                "\n- And more open claims."
            });
        }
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

fn relation_board_id(event: &board_core::EventBody) -> Option<board_core::BoardId> {
    match event {
        board_core::EventBody::ItemMoved {
            changes: Some(changes),
            ..
        }
        | board_core::EventBody::ItemClaimed {
            changes: Some(changes),
            ..
        }
        | board_core::EventBody::ItemReleased {
            changes: Some(changes),
            ..
        } => changes.iter().find_map(|change| match change {
            board_core::ItemChange::Relations { added, .. } => added.iter().find_map(|relation| {
                (relation.kind == board_core::RelationKind::Duplicates)
                    .then_some(relation.item.board_id)
            }),
            _ => None,
        }),
        board_core::EventBody::RelationsChanged { added, .. } => {
            added.iter().find_map(|relation| {
                (relation.kind == board_core::RelationKind::DuplicatedBy)
                    .then_some(relation.item.board_id)
            })
        }
        _ => None,
    }
}

fn clear_wait_from_event(event: &board_core::EventBody) -> Option<&board_core::AgentRef> {
    let changes = match event {
        board_core::EventBody::ItemMoved { changes, .. }
        | board_core::EventBody::ItemClaimed { changes, .. }
        | board_core::EventBody::ItemReleased { changes, .. } => changes.as_deref()?,
        _ => return None,
    };
    changes.iter().find_map(|change| match change {
        board_core::ItemChange::WaitingOn {
            from: Some(previous),
            to: None,
            ..
        } => Some(&previous.agent),
        _ => None,
    })
}

struct MentionContext<'a> {
    item: Option<board_core::ItemCard>,
    comment: Option<&'a board_core::Comment>,
    recipients: BTreeMap<AgentId, board_core::AgentRef>,
}

fn mention_context<'a>(
    conn: &Connection,
    body: &'a board_core::EventBody,
) -> Result<MentionContext<'a>> {
    let (item, comment, changes) = match body {
        board_core::EventBody::ItemCreated { item, changes, .. }
        | board_core::EventBody::ItemUpdated { item, changes, .. } => {
            (Some(item.clone()), None, changes.as_deref())
        }
        board_core::EventBody::CommentAdded {
            comment, changes, ..
        }
        | board_core::EventBody::CommentEdited {
            comment, changes, ..
        } => (
            Some(db::one::<board_core::ItemDetail>(conn, "items", comment.item_id, "item")?.card),
            Some(comment),
            changes.as_deref(),
        ),
        _ => (None, None, None),
    };
    let mut recipients = BTreeMap::new();
    if let Some(changes) = changes {
        for change in changes {
            if let board_core::ItemChange::Mentions { added, .. } = change {
                recipients.extend(added.iter().map(|agent| (agent.id, agent.clone())));
            }
        }
    }
    Ok(MentionContext {
        item,
        comment,
        recipients,
    })
}

/// Whether a `mentioned` notice to `recipient` is sent, coalesced or
/// rate-limited; `sent_in_event` counts the notices this event already sends
/// (they are recorded in `mention_events` only after the event's loop).
fn mention_notice_status(
    m: &Mutation<'_>,
    event: &board_core::Event,
    item: board_core::ItemId,
    recipient: AgentId,
    sent_in_event: u64,
) -> Result<board_core::MentionNoticeStatus> {
    let actor = event
        .actor
        .ok_or_else(|| StoreError::Internal("mention notice requires an agent actor".into()))?;
    let recent_item_notice: bool = m
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM mention_events e,json_each(e.notice_agents) n \
             WHERE e.actor=? AND e.item=? AND e.at>? AND n.value=?)",
            params![
                actor.to_string(),
                item.to_string(),
                m.ctx.now.0.saturating_sub(60_000),
                recipient.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    if recent_item_notice {
        return Ok(board_core::MentionNoticeStatus::Coalesced);
    }
    let recent_pair_count: u64 = m
        .conn
        .query_row(
            "SELECT COUNT(*) FROM mention_events e,json_each(e.notice_agents) n \
             WHERE e.actor=? AND e.at>? AND n.value=?",
            params![
                actor.to_string(),
                m.ctx.now.0.saturating_sub(3_600_000),
                recipient.to_string()
            ],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    let recent_sender_count: u64 = m
        .conn
        .query_row(
            "SELECT COALESCE(SUM(json_array_length(notice_agents)),0) FROM mention_events \
             WHERE actor=? AND at>?",
            params![actor.to_string(), m.ctx.now.0.saturating_sub(3_600_000)],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if recent_pair_count >= 30 || recent_sender_count.saturating_add(sent_in_event) >= 300 {
        return Ok(board_core::MentionNoticeStatus::RateLimited);
    }
    Ok(board_core::MentionNoticeStatus::Sent)
}
