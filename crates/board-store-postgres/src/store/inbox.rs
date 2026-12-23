use std::{collections::BTreeMap, sync::Arc};

use board_core::{
    AgentId, AgentState, BoardId, Cursor, EventBody, EventTag, InboxEvent, InboxEventBody, ItemId,
    Message, MessageId, MessageKind, MessageRemovalReason, PageRequest, PageToken, Seq, StoreId,
    Timestamp, Topic,
};
use board_store::{
    ForbiddenReason, HookMessages, InboxCounts, InboxFilter, InboxPage, MessageSent, SendMessage,
    StoreError,
};

use super::{
    Conn, Mutation, Result,
    db::{col, decode, encode, enum_text, integer, invalid, unsigned},
};

/// The unread notices that an inbox holds before notices fold into a digest
/// and direct messages are refused.
pub(super) const UNREAD_LIMIT: u64 = 10_000;
const EVENT_RETENTION: i64 = 30 * 86_400_000;

pub(super) fn emit(
    mutation: &mut Mutation<'_, '_>,
    agent: AgentId,
    body: InboxEventBody,
) -> Result<()> {
    let recipient = agent.to_string();
    let tag = EventTag(rand::random());
    let row = mutation.c.row(
        "UPDATE @.agents SET inbox_seq=inbox_seq+1,inbox_tag=$2 WHERE id=$1 RETURNING inbox_seq",
        &[&recipient, &i64::from(tag.0)],
    )?;
    let seq = col(&row, 0)?;
    let event = InboxEvent {
        recipient: agent,
        seq: Seq(unsigned(seq)?),
        tag,
        at: mutation.ctx.now,
        redacted: false,
        body,
    };
    mutation.c.exec(
        "INSERT INTO @.inbox_events(recipient,seq,tag,at,kind,data) VALUES($1,$2,$3,$4,$5,$6)",
        &[
            &recipient,
            &seq,
            &i64::from(tag.0),
            &event.at.0,
            &event.body.kind(),
            &encode(&event)?,
        ],
    )?;
    mutation.inbox_events.push(Arc::new(event));
    Ok(())
}

pub(super) fn head(conn: &mut Conn<'_, '_>, store_id: StoreId, agent: AgentId) -> Result<Cursor> {
    let row = conn
        .opt(
            "SELECT inbox_seq,inbox_tag FROM @.agents WHERE id=$1",
            &[&agent.to_string()],
        )?
        .ok_or(StoreError::NotFound { what: "agent" })?;
    Ok(Cursor {
        store_id,
        seq: Seq(unsigned(col(&row, 0)?)?),
        tag: EventTag(u32::try_from(col::<i64>(&row, 1)?).map_err(invalid)?),
    })
}

pub(super) fn after(
    conn: &mut Conn<'_, '_>,
    store: StoreId,
    agent: AgentId,
    cursor: Cursor,
    limit: u32,
) -> Result<Vec<Arc<InboxEvent>>> {
    PageRequest::new(Some(limit), None)?;
    if cursor.store_id != store {
        return Err(StoreError::SnapshotRequired);
    }
    let latest = head(conn, store, agent)?;
    let recipient = agent.to_string();
    let seq = i64::try_from(cursor.seq.0).map_err(|_| StoreError::SnapshotRequired)?;
    if cursor != latest
        && cursor != Cursor::start(store)
        && !conn.flag(
            "SELECT EXISTS(SELECT 1 FROM @.inbox_events WHERE recipient=$1 AND seq=$2 AND tag=$3)",
            &[&recipient, &seq, &i64::from(cursor.tag.0)],
        )?
    {
        return Err(StoreError::SnapshotRequired);
    }
    conn.rows(
        "SELECT data FROM @.inbox_events WHERE recipient=$1 AND seq>$2 ORDER BY seq LIMIT $3",
        &[&recipient, &seq, &i64::from(limit)],
    )?
    .iter()
    .map(|row| Ok(Arc::new(decode(col(row, 0)?)?)))
    .collect()
}

pub(super) fn unread(c: &mut Conn<'_, '_>, agent: AgentId) -> Result<u64> {
    let row = c
        .opt(
            "SELECT unread_count FROM @.agents WHERE id=$1",
            &[&agent.to_string()],
        )?
        .ok_or(StoreError::NotFound { what: "agent" })?;
    unsigned(col(&row, 0)?)
}

pub(super) fn counts(c: &mut Conn<'_, '_>, agent: AgentId) -> Result<InboxCounts> {
    let total = unread(c, agent)?;
    let rows = c.rows(
        "SELECT topic,COUNT(*) FROM @.messages \
         WHERE recipient=$1 AND read_at IS NULL AND topic IS NOT NULL \
         GROUP BY topic",
        &[&agent.to_string()],
    )?;
    let mut by_topic = BTreeMap::new();
    for row in &rows {
        let topic: String = col(row, 0)?;
        let count: i64 = col(row, 1)?;
        by_topic.insert(topic, unsigned(count)?);
    }
    Ok(InboxCounts {
        unread: total,
        by_topic,
    })
}

pub(super) fn list(
    c: &mut Conn<'_, '_>,
    store_id: StoreId,
    agent: AgentId,
    filter: &InboxFilter,
    page: &PageRequest,
) -> Result<InboxPage> {
    PageRequest::new(Some(page.limit), page.after.clone())?;
    let recipient = agent.to_string();
    let topic_text = filter.topic.as_ref().map(enum_text).transpose()?;
    let board_text = filter.board.map(|b| b.to_string());
    let sender_text = filter.sender.map(|s| s.to_string());
    let (keyset_at, keyset_id): (Option<i64>, Option<String>) = if let Some(ref after) = page.after
    {
        let (r, at, id): (AgentId, i64, MessageId) =
            serde_json::from_str(&after.0).map_err(invalid)?;
        if r != agent {
            return Err(StoreError::Invalid(
                "page token belongs to a different inbox".into(),
            ));
        }
        (Some(at), Some(id.to_string()))
    } else {
        (None, None)
    };
    let limit_plus_one = i64::from(page.limit) + 1;
    let rows = c.rows(
        "SELECT data,created_at,id FROM @.messages \
         WHERE recipient=$1 \
           AND (NOT $2 OR read_at IS NULL) \
           AND ($3::text IS NULL OR topic=$3) \
           AND ($4::text IS NULL OR board=$4) \
           AND ($5::text IS NULL OR sender=$5) \
           AND ($6::int8 IS NULL OR \
                created_at<$6 OR \
                (created_at=$6 AND $7::text IS NOT NULL AND id<$7)) \
         ORDER BY created_at DESC, id DESC \
         LIMIT $8",
        &[
            &recipient,
            &filter.unread_only,
            &topic_text,
            &board_text,
            &sender_text,
            &keyset_at,
            &keyset_id,
            &limit_plus_one,
        ],
    )?;
    let limit_usize = usize::try_from(page.limit).map_err(invalid)?;
    let total = rows.len();
    let more = total > limit_usize;
    let page_len = total.min(limit_usize);
    let next = if more && page_len > 0 {
        let last_at: i64 = col(&rows[page_len - 1], 1)?;
        let last_id: String = col(&rows[page_len - 1], 2)?;
        Some(encode(&(agent, last_at, last_id.as_str())).map(PageToken)?)
    } else {
        None
    };
    let items = rows[..page_len]
        .iter()
        .map(|row| decode::<Message>(col(row, 0)?))
        .collect::<Result<Vec<_>>>()?;
    Ok(board_core::Page {
        items,
        next,
        cursor: head(c, store_id, agent)?,
    })
}

pub(super) fn send(m: &mut Mutation<'_, '_>, mut command: SendMessage) -> Result<MessageSent> {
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
        check_urgent_sender(&mut m.c, sender)?;
    }
    for &recipient in &command.recipients {
        require_active_agent(&mut m.c, recipient, m.now_at_write)?;
        if regular_unread(&mut m.c, recipient)? >= UNREAD_LIMIT {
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

pub(super) fn read_messages(m: &mut Mutation<'_, '_>, ids: Vec<MessageId>) -> Result<Vec<Message>> {
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let mut messages = Vec::with_capacity(ids.len());
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        if !seen.insert(id) {
            continue;
        }
        let mut message = message_for(&mut m.c, agent, id)?;
        if message.read_at.is_none() {
            message.read_at = Some(m.ctx.now);
        }
        if matches!(
            message.topic,
            Some(Topic::BoardJoined | Topic::InstructionsChanged)
        ) && let Some(reference) = &message.reference
            && let (Some(board), Some(version)) = (reference.board, reference.instruction_version)
        {
            let row = m.c.opt(
                "SELECT text FROM @.instruction_revisions WHERE board=$1 AND version=$2",
                &[&board.to_string(), &integer(version)?],
            )?;
            message.instructions = row.map(|row| col::<String>(&row, 0)).transpose()?;
        }
        messages.push(message);
    }
    let ids_to_mark = messages.iter().map(|m| m.id).collect();
    mark(m, Some(ids_to_mark))?;
    Ok(messages)
}

pub(super) fn mark(
    m: &mut Mutation<'_, '_>,
    ids: Option<Vec<MessageId>>,
) -> Result<Vec<MessageId>> {
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let messages: Vec<Message> = if let Some(ids) = ids {
        let mut seen = std::collections::BTreeSet::new();
        ids.into_iter()
            .filter(|id| seen.insert(*id))
            .map(|id| message_for(&mut m.c, agent, id))
            .collect::<Result<Vec<_>>>()?
    } else {
        m.c.rows(
            "SELECT data FROM @.messages WHERE recipient=$1 AND read_at IS NULL ORDER BY seq",
            &[&agent.to_string()],
        )?
        .iter()
        .map(|row| decode::<Message>(col(row, 0)?))
        .collect::<Result<Vec<_>>>()?
    };
    let mut changed = Vec::new();
    for mut message in messages {
        if message.read_at.is_some() {
            continue;
        }
        message.read_at = Some(m.ctx.now);
        m.c.exec(
            "UPDATE @.messages SET read_at=$1,data=$2 WHERE id=$3",
            &[&m.ctx.now.0, &encode(&message)?, &message.id.to_string()],
        )?;
        if message.topic == Some(Topic::Overflow) {
            clear_overflow(&mut m.c, agent)?;
        }
        changed.push(message.id);
    }
    if !changed.is_empty() {
        let delta = i64::try_from(changed.len()).map_err(invalid)?;
        m.c.exec(
            "UPDATE @.agents SET unread_count=unread_count-$1 WHERE id=$2",
            &[&delta, &agent.to_string()],
        )?;
        super::delivery::cancel_agent(&mut m.c, agent, m.ctx.now)?;
        for chunk in changed.chunks(1000) {
            emit(
                m,
                agent,
                InboxEventBody::MessagesRead {
                    ids: chunk.to_vec(),
                },
            )?;
        }
    }
    Ok(changed)
}

pub(super) fn hook(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    session: &str,
    limit: u32,
) -> Result<HookMessages> {
    valid_hook_session(session)?;
    if !(1..=20).contains(&limit) {
        return Err(StoreError::Invalid("hook limit must be 1-20".into()));
    }
    let cursor: u64 = c
        .opt(
            "SELECT seq FROM @.hook_cursors WHERE agent=$1 AND session=$2",
            &[&agent.to_string(), &session],
        )?
        .map(|row| unsigned(col(&row, 0)?))
        .transpose()?
        .unwrap_or(0);
    let rows = c.rows(
        "SELECT data,inbox_seq FROM @.messages \
         WHERE recipient=$1 AND read_at IS NULL AND inbox_seq>$2 \
         ORDER BY inbox_seq LIMIT $3",
        &[&agent.to_string(), &integer(cursor)?, &i64::from(limit)],
    )?;
    let mut messages = Vec::new();
    let mut through = Seq(cursor);
    for row in &rows {
        messages.push(decode::<Message>(col(row, 0)?)?);
        through = Seq(unsigned(col(row, 1)?)?);
    }
    Ok(HookMessages { messages, through })
}

pub(super) fn ack_hook(m: &mut Mutation<'_, '_>, session: String, through: Seq) -> Result<Seq> {
    valid_hook_session(&session)?;
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let old: u64 =
        m.c.opt(
            "SELECT seq FROM @.hook_cursors WHERE agent=$1 AND session=$2",
            &[&agent.to_string(), &session],
        )?
        .map(|row| unsigned(col(&row, 0)?))
        .transpose()?
        .unwrap_or(0);
    if through.0 <= old {
        return Ok(Seq(old));
    }
    let inbox_seq: u64 = {
        let row =
            m.c.opt(
                "SELECT inbox_seq FROM @.agents WHERE id=$1",
                &[&agent.to_string()],
            )?
            .ok_or(StoreError::NotFound { what: "agent" })?;
        unsigned(col(&row, 0)?)?
    };
    if through > Seq(inbox_seq) {
        return Err(StoreError::Invalid(
            "hook cursor is ahead of the inbox".into(),
        ));
    }
    m.c.exec(
        "INSERT INTO @.hook_cursors AS h(agent,session,seq) VALUES($1,$2,$3) \
         ON CONFLICT(agent,session) DO UPDATE SET seq=GREATEST(h.seq,EXCLUDED.seq)",
        &[&agent.to_string(), &session, &integer(through.0)?],
    )?;
    emit(
        m,
        agent,
        InboxEventBody::HookAcknowledged { session, through },
    )?;
    Ok(through)
}

/// The unread messages of an agent, except its overflow digest.
pub(super) fn regular_unread(c: &mut Conn<'_, '_>, agent: AgentId) -> Result<u64> {
    let has_digest = c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.messages \
         WHERE recipient=$1 AND topic='overflow' AND read_at IS NULL)",
        &[&agent.to_string()],
    )?;
    Ok(unread(c, agent)?.saturating_sub(u64::from(has_digest)))
}

fn clear_overflow(c: &mut Conn<'_, '_>, agent: AgentId) -> Result<()> {
    c.exec(
        "UPDATE @.agents SET overflow_item_count=0 WHERE id=$1",
        &[&agent.to_string()],
    )?;
    c.exec(
        "DELETE FROM @.inbox_overflow_topics WHERE recipient=$1",
        &[&agent.to_string()],
    )?;
    c.exec(
        "DELETE FROM @.inbox_overflow_items WHERE recipient=$1",
        &[&agent.to_string()],
    )?;
    Ok(())
}

/// Stores a message and its `message_received` event, and enqueues it
/// for push delivery on the recipient's active channels.
pub(super) fn insert(m: &mut Mutation<'_, '_>, message: &mut Message) -> Result<()> {
    let human = message.kind == MessageKind::Notification
        && message.topic != Some(Topic::Overflow)
        && actor_is_human(m)?;
    let moved_to = moved_to_category(&mut m.c, message)?;
    message.urgency = Some(board_core::classify(
        message.topic,
        message.kind,
        message.role.unwrap_or(board_core::RecipientRole::Unknown),
        moved_to,
        human,
        message.urgent,
    ));
    let reference = message.reference.as_ref();
    let board = reference.and_then(|r| r.board).map(|b| b.to_string());
    let item = reference.and_then(|r| r.item).map(|i| i.to_string());
    let comment = reference.and_then(|r| r.comment).map(|c| c.to_string());
    let event_seq = reference
        .and_then(|r| r.seq)
        .map(|s| integer(s.0))
        .transpose()?;
    let instruction_version = reference
        .and_then(|r| r.instruction_version)
        .map(integer)
        .transpose()?;
    #[rustfmt::skip]
    m.c.exec(
        "INSERT INTO @.messages(\
           id,recipient,sender,kind,topic,board,item,created_at,read_at,data,\
           thread,subject,body,comment,event_seq,instruction_version\
         ) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
        &[
            &message.id.to_string(),
            &message.recipient.to_string(),
            &message.sender.map(|v| v.to_string()),
            &enum_text(&message.kind)?,
            &message.topic.as_ref().map(enum_text).transpose()?,
            &board,
            &item,
            &message.created_at.0,
            &message.read_at.map(|v| v.0),
            &encode(message)?,
            &message.thread.map(|id| id.to_string()),
            &message.subject.as_ref().map(board_core::MessageSubject::as_str),
            &message.body.as_str(),
            &comment,
            &event_seq,
            &instruction_version,
        ],
    )?;
    m.c.exec(
        "UPDATE @.agents SET unread_count=unread_count+1 WHERE id=$1",
        &[&message.recipient.to_string()],
    )?;
    emit(
        m,
        message.recipient,
        InboxEventBody::MessageReceived {
            message: board_core::MessageSummary::from(&*message),
        },
    )?;
    // Record the inbox sequence position after emit bumps it.
    let inbox_seq_row = m.c.row(
        "SELECT inbox_seq FROM @.agents WHERE id=$1",
        &[&message.recipient.to_string()],
    )?;
    let cur_seq: i64 = col(&inbox_seq_row, 0)?;
    m.c.exec(
        "UPDATE @.messages SET inbox_seq=$1 WHERE id=$2",
        &[&cur_seq, &message.id.to_string()],
    )?;
    super::delivery::enqueue(m, message, human)?;
    Ok(())
}

fn message_for(c: &mut Conn<'_, '_>, agent: AgentId, id: MessageId) -> Result<Message> {
    c.opt(
        "SELECT data FROM @.messages WHERE recipient=$1 AND id=$2",
        &[&agent.to_string(), &id.to_string()],
    )?
    .ok_or(StoreError::NotFound { what: "message" })
    .and_then(|row| decode(col(&row, 0)?))
}

fn actor_is_human(m: &mut Mutation<'_, '_>) -> Result<bool> {
    let Some(actor) = m.ctx.actor.id() else {
        return Ok(false);
    };
    let row = m.c.opt(
        "SELECT kind FROM @.agents WHERE id=$1",
        &[&actor.to_string()],
    )?;
    Ok(row
        .map(|row| col::<String>(&row, 0))
        .transpose()?
        .as_deref()
        == Some("human"))
}

fn moved_to_category(
    c: &mut Conn<'_, '_>,
    message: &Message,
) -> Result<Option<board_core::StatusCategory>> {
    let item = match (message.topic, message.reference.as_ref()) {
        (Some(Topic::Status), Some(reference)) => reference.item,
        _ => None,
    };
    let Some(item) = item else {
        return Ok(None);
    };
    let row = c.opt(
        "SELECT s.category FROM @.items i \
         JOIN @.statuses s ON s.id=i.status_id WHERE i.id=$1",
        &[&item.to_string()],
    )?;
    row.map(|row| {
        let cat: &str = col(&row, 0)?;
        serde_json::from_value(serde_json::Value::String(cat.to_owned()))
            .map_err(super::db::json_error)
    })
    .transpose()
}

fn check_urgent_sender(c: &mut Conn<'_, '_>, sender: AgentId) -> Result<()> {
    let row = c.row(
        "SELECT name FROM @.agents WHERE id=$1",
        &[&sender.to_string()],
    )?;
    let name: String = col(&row, 0)?;
    if super::db::settings(c)?.delivery.is_urgent_sender(&name) {
        Ok(())
    } else {
        Err(StoreError::Forbidden(ForbiddenReason::UrgentSenderRequired))
    }
}

fn require_active_agent(c: &mut Conn<'_, '_>, id: AgentId, now: Timestamp) -> Result<()> {
    let agent: board_core::Agent = c.data("agents", id, "agent")?;
    if agent.state != AgentState::Active || agent.expires_at.is_some_and(|at| at <= now) {
        return Err(StoreError::Invalid(
            "owners, subscribers and waited-on agents must be active".into(),
        ));
    }
    Ok(())
}

fn valid_hook_session(session: &str) -> Result<()> {
    if session.is_empty() || session.len() > 256 || session.chars().any(char::is_control) {
        return Err(StoreError::Invalid("invalid hook session".into()));
    }
    Ok(())
}

pub(super) fn prune(m: &mut Mutation<'_, '_>) -> Result<()> {
    let retention = super::db::settings(&mut m.c)?.inbox.read_retention;
    let retention_ms = i64::try_from(retention)
        .map_err(super::db::invalid)?
        .saturating_mul(1000);
    let ts = m.ctx.now.0;
    let horizon = ts.saturating_sub(retention_ms);
    loop {
        let select_rows = m.c.rows(
            "SELECT id FROM @.messages \
             WHERE read_at IS NOT NULL AND read_at < $1 \
             ORDER BY read_at, id LIMIT 1000",
            &[&horizon],
        )?;
        if select_rows.is_empty() {
            break;
        }
        let ids: Vec<String> = select_rows
            .iter()
            .map(|row| col::<String>(row, 0))
            .collect::<Result<_>>()?;
        let deleted = m.c.rows(
            "DELETE FROM @.messages \
             WHERE id = ANY($1::pg_catalog.text[]) \
             RETURNING recipient, id",
            &[&ids],
        )?;
        if deleted.is_empty() {
            break;
        }
        let mut removed: BTreeMap<AgentId, Vec<MessageId>> = BTreeMap::new();
        for row in &deleted {
            let agent: String = col(row, 0)?;
            let id: String = col(row, 1)?;
            let agent = agent
                .parse::<AgentId>()
                .map_err(|e| StoreError::Internal(e.to_string()))?;
            let id = id
                .parse::<MessageId>()
                .map_err(|e| StoreError::Internal(e.to_string()))?;
            removed.entry(agent).or_default().push(id);
        }
        for (agent, ids) in removed {
            emit(
                m,
                agent,
                InboxEventBody::MessagesRemoved {
                    ids,
                    reason: MessageRemovalReason::Expired,
                },
            )?;
        }
    }
    let event_horizon = ts.saturating_sub(EVENT_RETENTION);
    m.c.exec(
        "DELETE FROM @.inbox_events AS ie \
         WHERE ie.at < $1 \
           AND NOT EXISTS ( \
               SELECT 1 FROM @.inbox_events AS kept \
               WHERE kept.recipient = ie.recipient \
                 AND kept.at >= $1 \
                 AND kept.seq <= ie.seq \
           )",
        &[&event_horizon],
    )?;
    m.c.exec(
        "DELETE FROM @.instruction_revisions AS ir \
         WHERE NOT EXISTS( \
             SELECT 1 FROM @.boards b \
             WHERE b.id = ir.board \
             AND b.instructions_version = ir.version \
         ) AND NOT EXISTS( \
             SELECT 1 FROM @.messages msg \
             WHERE msg.board = ir.board \
             AND msg.instruction_version = ir.version \
         )",
        &[],
    )?;
    Ok(())
}

/// Applies hosted read scoping to `messages`: clears item and board
/// references when `member` has no grant on the item's current board,
/// and sets `text_hidden` when only the generated text names an
/// ungranted board. A message that names a board and no item follows the
/// grant on that board; the removal notice stays as it is.
pub(super) fn scope_names(
    c: &mut Conn<'_, '_>,
    messages: &mut [board_core::MessageSummary],
    member: AgentId,
) -> Result<()> {
    let mut item_cache: std::collections::HashMap<ItemId, Option<BoardId>> =
        std::collections::HashMap::new();
    let mut event_cache: std::collections::HashMap<(Seq, Topic), Option<bool>> =
        std::collections::HashMap::new();
    let granted = scope_granted_boards(c, messages, member)?;
    for message in messages {
        let Some(reference) = message.reference.as_mut() else {
            continue;
        };
        let Some(item) = reference.item else {
            // A notice that names a board and no item follows the grant on
            // that board. The removal notice keeps its board and subject,
            // which the web shell shows; the board converts its text.
            if message.topic != Some(Topic::MemberRemoved)
                && let Some(board) = reference.board
                && !granted.contains(&board)
            {
                reference.board = None;
                if message.kind != MessageKind::Direct {
                    message.subject = None;
                    message.answers = None;
                    message.text_hidden = true;
                }
            }
            continue;
        };
        let current = scope_item_board(c, &mut item_cache, item, member)?;
        let mut visible = current.is_some();
        let recorded_topic = message
            .topic
            .filter(|t| matches!(t, Topic::Duplicate | Topic::Board));
        // A notice whose text names the stored board keeps its item
        // ref when the member can read the item; text alone hides.
        if visible
            && message.kind != MessageKind::Direct
            && let Some(stored) = reference.board
            && !granted.contains(&stored)
        {
            if recorded_topic.is_some() {
                visible = false;
            } else {
                message.text_hidden = true;
            }
        }
        if let Some(topic) = recorded_topic.filter(|_| visible) {
            let names = match reference.seq {
                None => None,
                Some(seq) if event_cache.contains_key(&(seq, topic)) => event_cache[&(seq, topic)],
                Some(seq) => {
                    let known = scope_event_names(c, &mut item_cache, topic, seq, member)?;
                    event_cache.insert((seq, topic), known);
                    known
                }
            };
            match names {
                None => visible = false,
                Some(false) => message.text_hidden = true,
                Some(true) => {}
            }
        }
        if let Some(board) = current.filter(|_| visible) {
            reference.board = Some(board);
            if message.text_hidden {
                message.subject = None;
                message.answers = None;
            }
        } else {
            reference.item = None;
            reference.board = None;
            if message.kind != MessageKind::Direct {
                message.subject = None;
                message.answers = None;
            }
        }
    }
    Ok(())
}

/// The boards that `messages` name on which `member` holds a grant, read in
/// one query however many messages name them.
fn scope_granted_boards(
    c: &mut Conn<'_, '_>,
    messages: &[board_core::MessageSummary],
    member: AgentId,
) -> Result<std::collections::HashSet<BoardId>> {
    let mut named: Vec<String> = messages
        .iter()
        .filter_map(|message| message.reference.as_ref()?.board)
        .map(|board| board.to_string())
        .collect();
    named.sort_unstable();
    named.dedup();
    if named.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let rows = c.rows(
        "SELECT board_id FROM @.board_members \
         WHERE agent_id=$1 AND board_id = ANY($2)",
        &[&member.to_string(), &named],
    )?;
    rows.iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect()
}

fn scope_item_board(
    c: &mut Conn<'_, '_>,
    cache: &mut std::collections::HashMap<ItemId, Option<BoardId>>,
    item: ItemId,
    member: AgentId,
) -> Result<Option<BoardId>> {
    if let Some(&known) = cache.get(&item) {
        return Ok(known);
    }
    let row = c.opt(
        "SELECT i.board_id FROM @.items i \
         JOIN @.board_members m ON m.board_id=i.board_id \
         WHERE i.id=$1 AND m.agent_id=$2",
        &[&item.to_string(), &member.to_string()],
    )?;
    let board = row
        .map(|row| col::<&str>(&row, 0)?.parse().map_err(invalid))
        .transpose()?;
    cache.insert(item, board);
    Ok(board)
}

fn scope_board_member(c: &mut Conn<'_, '_>, board: BoardId, member: AgentId) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(\
           SELECT 1 FROM @.board_members \
           WHERE board_id=$1 AND agent_id=$2\
         )",
        &[&board.to_string(), &member.to_string()],
    )
}

/// Returns whether `member` can read all tasks and boards named by the
/// event at `seq` for `topic`. A missing event or a type mismatch gives
/// `None`; `Some(false)` means at least one ref is unreadable.
fn scope_event_names(
    c: &mut Conn<'_, '_>,
    cache: &mut std::collections::HashMap<ItemId, Option<BoardId>>,
    topic: Topic,
    seq: Seq,
    member: AgentId,
) -> Result<Option<bool>> {
    let Ok(seq_i64) = i64::try_from(seq.0) else {
        return Ok(None);
    };
    let row = c.opt("SELECT kind,data FROM @.events WHERE seq=$1", &[&seq_i64])?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (kind, data): (String, String) = (col(&row, 0)?, col(&row, 1)?);
    let Some(body) = EventBody::decode(&kind, decode(&data)?).map_err(super::db::json_error)?
    else {
        return Ok(None);
    };
    let Some((items, boards)) = board_core::quoted_items(topic, &body) else {
        return Ok(None);
    };
    for item in items {
        if scope_item_board(c, cache, item, member)?.is_none() {
            return Ok(Some(false));
        }
    }
    for board in boards {
        if !scope_board_member(c, board, member)? {
            return Ok(Some(false));
        }
    }
    Ok(Some(true))
}
