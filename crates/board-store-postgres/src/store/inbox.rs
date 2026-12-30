use std::{collections::BTreeMap, sync::Arc};

use board_core::{
    AgentId, AgentState, BoardId, Cursor, EventBody, EventTag, InboxEvent, InboxEventBody, ItemId,
    Message, MessageId, MessageKind, MessageRemovalReason, PageRequest, PageToken, Seq, StoreId,
    Topic,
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
    let thread = MessageId::new();
    let mut messages = Vec::with_capacity(command.recipients.len());
    for recipient in command.recipients {
        messages.push(Message {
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
            cleared_by_answer: false,
        });
    }
    insert(m, &mut messages)?;
    let ids = messages.iter().map(|message| message.id).collect();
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
    mark_messages(m, agent, messages, false)
}

fn mark_messages(
    m: &mut Mutation<'_, '_>,
    agent: AgentId,
    messages: Vec<Message>,
    by_answer: bool,
) -> Result<Vec<MessageId>> {
    let mut changed = Vec::new();
    for mut message in messages {
        if message.read_at.is_some() {
            continue;
        }
        message.read_at = Some(m.ctx.now);
        if by_answer {
            message.cleared_by_answer = true;
        }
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

pub(super) fn clear_answered(m: &mut Mutation<'_, '_>, item: ItemId, agent: AgentId) -> Result<()> {
    let sql = "SELECT m.data FROM @.messages m JOIN @.agents r ON r.id=m.recipient AND r.kind='agent' AND r.unread_count>0 JOIN @.events e ON e.seq=m.event_seq AND e.via IS NULL JOIN @.agents a ON a.id=e.actor AND a.kind='agent' WHERE m.recipient=$1 AND m.item=$2 AND m.read_at IS NULL AND m.kind='notification' AND m.topic IN ('mentioned','comment') AND (EXISTS(SELECT 1 FROM @.deliveries d WHERE d.message_id=m.id AND d.state='delivered') OR EXISTS(SELECT 1 FROM @.hook_cursors h WHERE h.agent=m.recipient AND m.inbox_seq>0 AND h.seq>=m.inbox_seq)) ORDER BY m.seq";
    let rows =
        m.c.datas::<Message>(sql, &[&agent.to_string(), &item.to_string()])?;
    mark_messages(m, agent, rows, true).map(|_| ())
}

pub(super) fn clear_fleet_delivered(
    m: &mut Mutation<'_, '_>,
    batch: &board_store::DeliveryBatch,
) -> Result<()> {
    if batch.channel.registration.kind() != board_core::DeliveryChannelKind::Fleet {
        return Ok(());
    }
    let sql = "SELECT m.data FROM @.deliveries d JOIN @.messages m ON m.id=d.message_id JOIN @.agents r ON r.id=m.recipient AND r.kind='agent' JOIN @.events e ON e.seq=m.event_seq AND e.via IS NULL JOIN @.agents a ON a.id=e.actor AND a.kind='agent' WHERE d.batch_key=$1 AND d.channel_id=$2 AND d.state='delivered' AND m.recipient=$3 AND m.read_at IS NULL AND m.kind='notification' AND m.topic IN ('status','deps_cleared') ORDER BY m.seq";
    let mut rows = m.c.datas::<Message>(
        sql,
        &[&batch.key, &batch.channel.id, &batch.agent.id.to_string()],
    )?;
    rows.retain(|m| {
        board_core::delivery::fleet_delivered_clearable(
            &batch.channel.registration,
            &batch.payload,
            m,
        )
    });
    mark_messages(m, batch.agent.id, rows, false).map(|_| ())
}

pub(super) fn cleared_by_answer_since(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    since: board_core::Timestamp,
) -> Result<u64> {
    let row = c.row(
        "SELECT COUNT(*) FROM @.messages WHERE recipient=$1 AND read_at>=$2 AND (data::jsonb->>'cleared_by_answer')='true'",
        &[&agent.to_string(), &since.0],
    )?;
    unsigned(col(&row, 0)?)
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

struct Inbox {
    regular: u64,
    digest: Option<MessageId>,
    seq: i64,
    is_agent: bool,
    has_warning: bool,
}

fn inboxes(m: &mut Mutation<'_, '_>, messages: &[Message]) -> Result<BTreeMap<AgentId, Inbox>> {
    let recipients: Vec<_> = messages
        .iter()
        .map(|message| message.recipient.to_string())
        .collect();
    let direct = messages
        .first()
        .is_some_and(|message| message.kind == MessageKind::Direct);
    let rows = m.c.rows(
        "SELECT requested.id, a.unread_count, a.inbox_seq, digest.id, CASE WHEN $2 THEN a.data END, \
         a.kind='agent', EXISTS(SELECT 1 FROM @.messages w WHERE w.recipient=a.id AND w.topic='inbox_warning' AND w.read_at IS NULL) \
         FROM unnest($1::text[]) WITH ORDINALITY requested(id,ord) \
         LEFT JOIN @.agents a ON a.id=requested.id \
         LEFT JOIN @.messages digest ON digest.recipient=a.id AND digest.topic='overflow' AND digest.read_at IS NULL \
         ORDER BY requested.ord",
        &[&recipients, &direct],
    )?;
    let mut inboxes = BTreeMap::new();
    for row in &rows {
        let recipient = col::<&str>(row, 0)?.parse().map_err(invalid)?;
        let missing = StoreError::NotFound { what: "agent" };
        let unread = unsigned(col::<Option<i64>>(row, 1)?.ok_or(missing)?)?;
        let digest = super::db::parsed(row, 3)?;
        let is_agent: bool = col(row, 5)?;
        let has_warning: bool = col(row, 6)?;
        let regular = unread.saturating_sub(u64::from(digest.is_some()) + u64::from(has_warning));
        if direct {
            let agent: board_core::Agent = decode(col(row, 4)?)?;
            if agent.state != AgentState::Active
                || agent.expires_at.is_some_and(|at| at <= m.now_at_write)
            {
                return Err(StoreError::Invalid(
                    "owners, subscribers and waited-on agents must be active".into(),
                ));
            }
            if regular >= UNREAD_LIMIT {
                return Err(StoreError::Conflict(
                    board_core::ConflictReason::InboxFull { recipient },
                ));
            }
        }
        inboxes.insert(
            recipient,
            Inbox {
                regular,
                digest,
                seq: col(row, 2)?,
                is_agent,
                has_warning,
            },
        );
    }
    Ok(inboxes)
}

/// Keep message order. Only a second fold for the same inbox needs the previous batch's digest.
pub(super) fn insert(m: &mut Mutation<'_, '_>, mut messages: &mut [Message]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let mut inboxes = inboxes(m, messages)?;
    let mut admitted = std::collections::BTreeSet::new();
    while !messages.is_empty() {
        let mut overflow = BTreeMap::new();
        let mut end = messages.len();
        for (index, message) in messages.iter().enumerate() {
            let inbox = inboxes
                .get_mut(&message.recipient)
                .ok_or(StoreError::NotFound { what: "agent" })?;
            // A removal notice always keeps its own row. Mentioned and waiting_on
            // notices keep up to 500 rows above the limit for agents.
            if message.topic == Some(Topic::MemberRemoved)
                || inbox.regular < UNREAD_LIMIT
                || (inbox.is_agent
                    && matches!(message.topic, Some(Topic::Mentioned | Topic::WaitingOn))
                    && inbox.regular
                        < UNREAD_LIMIT + board_core::limits::MAX_OVERFLOW_PRIORITY_NOTICES)
            {
                inbox.regular += 1;
                if !matches!(message.topic, Some(Topic::Overflow | Topic::InboxWarning)) {
                    admitted.insert(message.recipient);
                }
            } else if let std::collections::btree_map::Entry::Vacant(entry) =
                overflow.entry(message.recipient)
            {
                entry.insert((index, inbox.digest));
            } else {
                end = index;
                break;
            }
        }
        let (batch, rest) = messages.split_at_mut(end);
        if !overflow.is_empty() {
            super::notify::fold(m, batch, &overflow)?;
        }
        let human = batch.iter().any(|message| {
            message.kind == MessageKind::Notification && message.topic != Some(Topic::Overflow)
        }) && actor_is_human(m)?;
        let moved_to = moved_to_category(&mut m.c, batch)?;
        for message in &mut *batch {
            message.urgency = Some(board_core::classify(
                message.topic,
                message.kind,
                message.role.unwrap_or(board_core::RecipientRole::Unknown),
                moved_to.filter(|_| message.topic == Some(Topic::Status)),
                human && message.topic != Some(Topic::Overflow),
                message.urgent,
            ));
        }
        insert_rows(&mut m.c, batch)?;
        receive(m, batch, &mut inboxes)?;
        super::delivery::enqueue(m, batch, human)?;
        messages = rest;
    }
    let limit = board_core::limits::INBOX_WARNING_THRESHOLD;
    let warn_for: Vec<_> = inboxes
        .iter_mut()
        .filter(|(id, i)| {
            admitted.contains(id) && i.is_agent && !i.has_warning && i.regular >= limit
        })
        .map(|(&id, i)| {
            i.has_warning = true;
            id
        })
        .collect();
    if !warn_for.is_empty() {
        let owner = super::db::settings(&mut m.c)?.delivery.escalate_to;
        let warnings: Vec<_> = warn_for
            .into_iter()
            .map(|id| board_core::inbox::inbox_warning_message(id, owner.as_ref(), m.ctx.now))
            .collect();
        insert_rows(&mut m.c, &warnings)?;
        receive(m, &warnings, &mut inboxes)?;
        super::delivery::enqueue(m, &warnings, false)?;
    }
    Ok(())
}

fn insert_rows(conn: &mut Conn<'_, '_>, messages: &[Message]) -> Result<()> {
    let mut data = Vec::with_capacity(messages.len());
    for message in messages {
        if let Some(reference) = &message.reference {
            reference.seq.map(|seq| integer(seq.0)).transpose()?;
            reference.instruction_version.map(integer).transpose()?;
        }
        data.push(encode(message)?);
    }
    conn.exec(
        "INSERT INTO @.messages(id,recipient,sender,kind,topic,board,item,created_at,read_at,data,\
         thread,subject,body,comment,event_seq,instruction_version) \
         SELECT msg.id,msg.recipient,NULLIF(msg.sender,'system'),msg.kind,msg.topic,\
         msg.ref->>'board',msg.ref->>'item',msg.created_at,msg.read_at,src.data,msg.thread,\
         msg.subject,msg.body,msg.ref->>'comment',(msg.ref->>'seq')::bigint,(msg.ref->>'instruction_version')::bigint \
         FROM unnest($1::text[]) WITH ORDINALITY src(data,ord), \
         json_to_record(src.data::json) AS msg(id text,recipient text,sender text,kind text,topic text,\
         ref json,created_at bigint,read_at bigint,thread text,subject text,body text) ORDER BY src.ord",
        &[&data],
    )?;
    Ok(())
}

fn receive(
    m: &mut Mutation<'_, '_>,
    messages: &[Message],
    inboxes: &mut BTreeMap<AgentId, Inbox>,
) -> Result<()> {
    let mut recipients = Vec::new();
    let mut seqs = Vec::new();
    let mut tags = Vec::new();
    let mut kinds = Vec::new();
    let mut data = Vec::new();
    let mut ids = Vec::new();
    let mut positions = Vec::new();
    for message in messages {
        let recipient = message.recipient;
        let inbox = inboxes
            .get_mut(&recipient)
            .ok_or(StoreError::NotFound { what: "agent" })?;
        let mut append = |body| -> Result<()> {
            inbox.seq = inbox
                .seq
                .checked_add(1)
                .ok_or_else(|| StoreError::Internal("PostgreSQL error (SQLSTATE 22003)".into()))?;
            let event = InboxEvent {
                recipient,
                seq: Seq(unsigned(inbox.seq)?),
                tag: EventTag(rand::random()),
                at: m.ctx.now,
                redacted: false,
                body,
            };
            recipients.push(recipient.to_string());
            seqs.push(inbox.seq);
            tags.push(i64::from(event.tag.0));
            kinds.push(event.body.kind());
            data.push(encode(&event)?);
            m.inbox_events.push(Arc::new(event));
            Ok(())
        };
        if message.topic == Some(Topic::Overflow)
            && let Some(old) = inbox.digest.replace(message.id)
        {
            append(InboxEventBody::MessagesRemoved {
                ids: vec![old],
                reason: MessageRemovalReason::Superseded,
            })?;
        }
        append(InboxEventBody::MessageReceived {
            message: board_core::MessageSummary::from(message),
        })?;
        ids.push(message.id.to_string());
        positions.push(inbox.seq);
    }
    m.c.exec(
        "UPDATE @.agents a SET inbox_seq=u.seq,inbox_tag=u.tag,unread_count=a.unread_count+u.delta \
         FROM (SELECT recipient,max(seq) seq,(array_agg(tag ORDER BY seq DESC))[1] tag,\
         sum(CASE WHEN kind='message_received' THEN 1 ELSE -1 END) delta \
         FROM unnest($1::text[],$2::int8[],$3::int8[],$4::text[]) events(recipient,seq,tag,kind) \
         GROUP BY recipient) u WHERE a.id=u.recipient",
        &[&recipients, &seqs, &tags, &kinds],
    )?;
    m.c.exec(
        "INSERT INTO @.inbox_events(recipient,seq,tag,kind,data,at) SELECT *, $6 \
         FROM unnest($1::text[],$2::int8[],$3::int8[],$4::text[],$5::text[])",
        &[&recipients, &seqs, &tags, &kinds, &data, &m.ctx.now.0],
    )?;
    m.c.exec(
        "UPDATE @.messages msg SET inbox_seq=u.seq FROM unnest($1::text[],$2::int8[]) u(id,seq) WHERE msg.id=u.id",
        &[&ids, &positions],
    )?;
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
    messages: &[Message],
) -> Result<Option<board_core::StatusCategory>> {
    let item = messages
        .iter()
        .find(|message| message.topic == Some(Topic::Status))
        .and_then(|message| message.reference.as_ref()?.item);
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
    let day_start = ts - ts.rem_euclid(86_400_000);
    loop {
        let select_rows = m.c.rows(
            "SELECT id FROM @.messages \
             WHERE read_at IS NOT NULL AND read_at < $1 \
             AND (read_at < $2 OR (data::jsonb->>'cleared_by_answer') IS DISTINCT FROM 'true') \
             ORDER BY read_at, id LIMIT 1000",
            &[&horizon, &day_start],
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
