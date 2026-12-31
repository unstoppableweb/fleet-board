//! Transactional delivery outbox. No outbound I/O runs on this writer.
use crate::{
    Result,
    db::{self, Mutation},
};
use board_core::inbox::{DELETED_BOARD_TEXT, DELETED_ITEM_TEXT};
use board_core::{
    Agent, AgentId, AgentName, AgentRef, BoardId, DeliveryChannel, DeliveryChannelRegistration,
    DeliveryChannelState, DeliveryFailure, DeliveryFailureReason, DeliveryLane, DeliveryPayload,
    DeliveryPrefs, DeliveryResult, EventBody, InboxEventBody, ItemChange, LastDelivery, Message,
    MessageBody, MessageId, MessageKind, MessageRef, MessageSubject, Seq, Timestamp, Topic,
};
use board_store::{
    BATCH_FAILING_LIMIT_MS, CHANNEL_PROBE_INTERVAL_MS, DeliveryBatch, DeliveryOutcome,
    HookMessages, StoreError, WAIT_BACKOFF_CAP_MS,
};
use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};

const ACTIVE: &str = "('pending','retrying','in_flight')";
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProbeClaim {
    pub(crate) agent: AgentRef,
    pub(crate) channel: DeliveryChannel,
    pub(crate) session: String,
}
// Visit one indexed live head per channel and lane, rather than scanning
// every queued message. A future retry or an in-flight head blocks later
// arrivals of its own lane only: an immediate row is never behind a digest
// row. `?1` is the exclusion snapshot as a JSON array of channel ids: it
// drops every lane head of an excluded channel.
const DUE_HEADS: &str = "FROM delivery_channels c JOIN agents a ON a.id=c.agent JOIN (SELECT 'immediate' AS lane UNION ALL SELECT 'digest') l JOIN deliveries d ON d.seq=(SELECT seq FROM deliveries head WHERE head.channel_id=c.id AND head.lane=l.lane AND head.state IN ('pending','retrying','in_flight') ORDER BY head.seq LIMIT 1) WHERE c.active=1 AND c.state!='degraded' AND a.state='active' AND d.state IN ('pending','retrying') AND c.id NOT IN (SELECT value FROM json_each(?1))";

/// A batch in flight at a stop is reclaimed by the next maintenance.
pub(crate) fn recover(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE deliveries SET started_at=NULL WHERE state='in_flight'",
        [],
    )
    .map_err(db::error)?;
    Ok(())
}
pub(crate) fn replace(
    m: &Mutation<'_>,
    agent: AgentId,
    registrations: Vec<DeliveryChannelRegistration>,
) -> Result<Vec<DeliveryChannel>> {
    if !m.ctx.actor.is_local_admin() {
        return Err(StoreError::Invalid(
            "delivery channels require the local administrator".into(),
        ));
    }
    for registration in &registrations {
        registration.validate()?;
        if let Some(target) = registration.escalate_to() {
            validate_escalate_to(m.conn, target, "delivery_channels.escalate_to")?;
        }
    }
    m.conn
        .execute(
            "UPDATE delivery_channels SET active=0 WHERE agent=?",
            [agent.to_string()],
        )
        .map_err(db::error)?;
    m.conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=? WHERE state IN {ACTIVE} AND channel_id IN (SELECT id FROM delivery_channels WHERE agent=?)"),params![m.ctx.now.0,agent.to_string()]).map_err(db::error)?;
    registrations
        .into_iter()
        .map(|registration| {
            let channel = DeliveryChannel {
                id: format!("chn_{}", MessageId::new()),
                registration,
                state: DeliveryChannelState::Ok,
                next_probe_at: None,
                pending_session: None,
                repoint_refused: None,
                last_error: None,
                last_delivery: None,
            };
            m.conn
                .execute(
                    "INSERT INTO delivery_channels(id,agent,data) VALUES(?,?,?)",
                    params![channel.id, agent.to_string(), db::encode(&channel)?],
                )
                .map_err(db::error)?;
            Ok(channel)
        })
        .collect()
}
/// Enqueues `message` on each active channel of its recipient, in the lane
/// the recipient's preferences give it. The lane is fixed
/// here: a later preference change applies to new rows only. `human` is true
/// when a human's request wrote the message.
pub(crate) fn enqueue(m: &Mutation<'_>, message: &Message, human: bool) -> Result<()> {
    let prefs: Option<String> = m
        .conn
        .query_row(
            "SELECT json_extract(data,'$.delivery_prefs') FROM agents WHERE id=?",
            [message.recipient.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?
        .flatten();
    let prefs: DeliveryPrefs = prefs
        .as_deref()
        .map(db::decode)
        .transpose()?
        .unwrap_or_default();
    let lane = prefs.lane(message, human);
    // Only enum names are logged: no text, no ids.
    tracing::debug!(
        topic = message.topic.map_or("direct", Topic::as_str),
        role = message
            .role
            .map_or("unknown", board_core::RecipientRole::as_str),
        urgency = message
            .urgency
            .map_or("unknown", board_core::Urgency::as_str),
        lane = lane.as_str(),
        "delivery.classified"
    );
    // A digest row waits for the recipient's next digest time.
    let digest = lane == DeliveryLane::Digest;
    let due = if digest {
        prefs.next_digest_at(message.recipient, m.ctx.now)
    } else {
        m.ctx.now
    };
    m.conn.execute("INSERT INTO deliveries(channel_id,message_id,created_at,next_at,lane) SELECT c.id,?,?,?,? FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.agent=? AND c.active=1 AND a.state='active'",params![message.id.to_string(),m.ctx.now.0,due.0,lane.as_str(),message.recipient.to_string()]).map_err(db::error)?;
    // A quiet channel holds each new immediate row until `quiet_secs` after
    // it was created. Only a lane's head decides when its next batch is frozen
    // (and that freezes every row behind it), so the batch is due a fixed
    // window after its first message: later arrivals join it without
    // extending it, a steady stream is still delivered once per window, and
    // when the head is read and cancelled the next row keeps its own window
    // instead of becoming due at once. The window bounds a digest row too:
    // it waits for the first digest time at or after the window's end, so
    // the administrator's quiet window holds for every push. The
    // registration count is bounded and the new row is found by
    // its channel and message.
    let channels = {
        let mut statement = m
            .conn
            .prepare("SELECT c.id,COALESCE(json_extract(c.data,'$.quiet_secs'),0) FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.agent=? AND c.active=1 AND a.state='active'")
            .map_err(db::error)?;
        let rows = statement
            .query_map([message.recipient.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })
            .map_err(db::error)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for (channel, quiet_secs) in channels {
        if quiet_secs == 0 {
            continue;
        }
        let quiet_until = Timestamp(
            m.ctx
                .now
                .0
                .saturating_add(i64::from(quiet_secs).saturating_mul(1_000)),
        );
        let due = if digest {
            prefs.digest_due_at(message.recipient, m.ctx.now, quiet_until)
        } else {
            quiet_until
        };
        m.conn
            .execute(
                "UPDATE deliveries SET next_at=? WHERE channel_id=? AND message_id=? AND state='pending'",
                params![due.0, channel, message.id.to_string()],
            )
            .map_err(db::error)?;
    }
    Ok(())
}

/// The `delivery_report` read: counts by topic and
/// urgency over the retained messages, and how many of them the recipient
/// acted on (a board event by the recipient on the message's item after the
/// notice's source event and not earlier than the notice, within the
/// window). It selects enum columns and counts only, never text.
pub(crate) fn report(
    conn: &Connection,
    board: Option<board_core::BoardId>,
    since: Option<Timestamp>,
) -> Result<board_core::DeliveryReport> {
    let window = board_core::DELIVERY_REPORT_ACTED_WINDOW_MS;
    let mut statement = conn
        .prepare(
            // Each lookup searches `events_item` (item_id, seq): a notice with a
            // source event by the range after that seq, a notice without one
            // (a direct message about an item) by its item only.
            "SELECT m.topic, json_extract(m.data,'$.urgency'), COUNT(*), COUNT(m.item), \
             COALESCE(SUM(CASE \
               WHEN m.item IS NULL THEN 0 \
               WHEN m.event_seq IS NOT NULL THEN EXISTS(SELECT 1 FROM events e \
                 WHERE e.item_id=m.item AND e.seq>m.event_seq \
                 AND e.actor=m.recipient AND e.at>=m.created_at AND e.at<=m.created_at+?3) \
               ELSE EXISTS(SELECT 1 FROM events e \
                 WHERE e.item_id=m.item AND e.actor=m.recipient \
                 AND e.at>m.created_at AND e.at<=m.created_at+?3) \
               END),0) \
             FROM messages m WHERE m.created_at>=?1 AND (?2 IS NULL OR m.board=?2) \
             GROUP BY 1,2 ORDER BY 1,2",
        )
        .map_err(db::error)?;
    let rows = statement
        .query_map(
            params![
                since.map_or(i64::MIN, |since| since.0),
                board.map(|board| board.to_string()),
                window
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    db::unsigned(row, 2)?,
                    db::unsigned(row, 3)?,
                    db::unsigned(row, 4)?,
                ))
            },
        )
        .map_err(db::error)?
        .map(|row| {
            let (topic, urgency, notices, with_item, acted) = row.map_err(db::error)?;
            Ok(board_core::DeliveryReportRow {
                topic: topic
                    .map(|topic| db::decode::<Topic>(&db::encode(&topic)?))
                    .transpose()?,
                urgency: urgency
                    .map(|urgency| db::decode::<board_core::Urgency>(&db::encode(&urgency)?))
                    .transpose()?,
                notices,
                with_item,
                acted,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(board_core::DeliveryReport {
        acted_window_secs: u64::try_from(window / 1_000).map_err(db::invalid)?,
        rows,
    })
}

fn event_row(conn: &Connection, seq: i64) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row("SELECT kind,data FROM events WHERE seq=?", [seq], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()
}

fn event_transition(
    conn: &Connection,
    seq: Seq,
) -> std::result::Result<Option<(String, String)>, HeadFailure> {
    let Some((kind, data)) = event_row(conn, db::integer(seq.0)?).map_err(record_read)? else {
        return Ok(None);
    };
    let data = db::decode(&data).map_err(|_| HeadFailure::Record)?;
    let Some(body) = EventBody::decode(&kind, data).map_err(|_| HeadFailure::Record)? else {
        return Ok(None);
    };
    let (changes, status_ids) = match &body {
        EventBody::ItemMoved {
            item,
            from_status,
            changes,
            ..
        }
        | EventBody::ItemClaimed {
            item,
            from_status,
            changes,
            ..
        }
        | EventBody::ItemReleased {
            item,
            from_status,
            changes,
            ..
        } => (changes.as_deref(), Some((*from_status, item.status_id))),
        _ => (None, None),
    };
    if let Some(change) = changes.and_then(|changes| {
        changes.iter().find_map(|change| match change {
            ItemChange::Status { from, to } => {
                Some((from.name.as_str().to_owned(), to.name.as_str().to_owned()))
            }
            _ => None,
        })
    }) {
        return Ok(Some(change));
    }
    let Some((from, to)) = status_ids else {
        return Ok(None);
    };
    let from_name = conn
        .query_row(
            "SELECT name FROM statuses WHERE id=?",
            [from.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db::error)?;
    let to_name = conn
        .query_row(
            "SELECT name FROM statuses WHERE id=?",
            [to.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db::error)?;
    Ok(from_name.zip(to_name))
}

fn resolve_wait_target(conn: &Connection, notice: &Message) -> Result<Option<AgentName>> {
    let Some(reference) = &notice.reference else {
        return Ok(None);
    };
    let (Some(seq), Some(item_id), Some(board)) = (reference.seq, reference.item, reference.board)
    else {
        return Ok(None);
    };
    if notice
        .subject
        .as_ref()
        .is_none_or(|subject| matches!(subject.as_str(), DELETED_BOARD_TEXT | DELETED_ITEM_TEXT))
    {
        return Ok(None);
    }
    let board_exists = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM boards WHERE id=?)",
            [board.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(db::error)?;
    if !board_exists {
        return Ok(None);
    }
    let Some((kind, data)) = event_row(conn, db::integer(seq.0)?).map_err(db::error)? else {
        return Ok(None);
    };
    let Ok(data) = db::decode(&data) else {
        return Ok(None);
    };
    let Ok(Some(EventBody::ItemUpdated {
        item,
        changes: Some(changes),
        ..
    })) = EventBody::decode(&kind, data)
    else {
        return Ok(None);
    };
    if item.id != item_id || item.board_id != board {
        return Ok(None);
    }
    // A legacy replacement can have no wait IDs. Its previous answerer gets a clear notice.
    let mut targets = changes.into_iter().filter_map(|change| match change {
        ItemChange::WaitingOn {
            from,
            to: Some(target),
            target_expired: false,
            ..
        } if target.wait_id == reference.wait
            && from.as_ref().is_none_or(|previous| {
                previous.agent.id != notice.recipient || previous.agent.id == target.agent.id
            }) =>
        {
            Some(target.agent.name)
        }
        _ => None,
    });
    Ok(targets
        .next()
        .filter(|name| targets.next().is_none() && !board_core::holds_token(name.as_str())))
}

fn seq_of(message: &board_core::DeliveryMessage) -> Option<board_core::Seq> {
    message
        .reference
        .as_ref()
        .and_then(|reference| reference.seq)
}

/// Whether a frozen notice shows its item without the item title: the notice
/// of an expired wait target (its source event is an expiry marker).
pub(crate) fn hides_item_title(
    conn: &Connection,
    topic: Option<Topic>,
    seq: Option<board_core::Seq>,
) -> Result<bool> {
    hides_item_title_checked(conn, topic, seq).map_err(head_failure_to_store)
}

fn hides_item_title_checked(
    conn: &Connection,
    topic: Option<Topic>,
    seq: Option<board_core::Seq>,
) -> std::result::Result<bool, HeadFailure> {
    let (Some(Topic::WaitingOn), Some(seq)) = (topic, seq) else {
        return Ok(false);
    };
    let seq = i64::try_from(seq.0).map_err(|_| HeadFailure::Record)?;
    let found: Option<Option<bool>> = conn
        .query_row(
            "SELECT CASE WHEN json_valid(e.data) THEN EXISTS (SELECT 1 FROM json_each(e.data,'$.changes') c \
             WHERE CASE WHEN c.type='object' THEN json_extract(c.value,'$.target_expired')=1 END) ELSE NULL END \
             FROM events e WHERE e.seq=?1 AND e.kind='item_updated'",
            [seq],
            |row| row.get(0),
        )
        .optional()
        .map_err(record_read)?;
    match found {
        None => Ok(false),
        Some(Some(hidden)) => Ok(hidden),
        Some(None) => Err(HeadFailure::Record),
    }
}

/// The current board of `item` with the item's number and title, and the
/// board's id, when `member` holds a grant on that board.
fn granted_item(
    conn: &Connection,
    item: board_core::ItemId,
    member: AgentId,
) -> std::result::Result<Option<(String, i64, String, BoardId)>, HeadFailure> {
    let current: Option<(String, i64, String, String)> = conn
        .query_row(
            "SELECT b.slug,i.number,i.title,b.id FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=?",
            [item.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(record_read)?;
    let Some((slug, number, title, board)) = current else {
        return Ok(None);
    };
    let board = board.parse().map_err(|_| HeadFailure::Record)?;
    let granted = db::is_board_member(conn, board, member)?;
    Ok(granted.then_some((slug, number, title, board)))
}

fn read_message_record(
    conn: &Connection,
    id: MessageId,
) -> std::result::Result<Option<Message>, HeadFailure> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM messages WHERE id=?",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(record_read)?;
    data.as_deref()
        .map(|raw| db::decode(raw).map_err(|_| HeadFailure::Record))
        .transpose()
}

/// Sets the names of a hosted payload from the current state for `member`,
/// on each pass and with no use of the names that the payload holds. Each
/// message with an item gets the item's current reference and title when
/// `member` holds a grant on the item's current board (an expired wait
/// target's notice gets no title), and no names otherwise. The wait answerer,
/// the status names and a comment author's name also require a grant on the
/// source board. In summary mode,
/// the summary of the newest message is read again from its inbox row when
/// `member` holds a grant on its item's current board and on the board that
/// the message names, and is left out otherwise; a removal notice needs no
/// grant, and its summary gives the number of the claims. A notice whose
/// text names a second board (`NAMES_TWO_BOARDS`) has no summary.
/// The notice topics whose text can name a task or board other than the
/// one in the message reference: a duplicate notice names its counterpart,
/// a move notice its source and target boards, and an overflow digest the
/// tasks of many boards.
const NAMES_TWO_BOARDS: [Topic; 3] = [Topic::Duplicate, Topic::Board, Topic::Overflow];

pub(crate) fn scope_item_names(
    conn: &Connection,
    payload: &mut DeliveryPayload,
    member: AgentId,
    summary_mode: bool,
) -> Result<()> {
    scope_item_names_checked(conn, payload, member, summary_mode).map_err(head_failure_to_store)
}

fn scope_item_names_checked(
    conn: &Connection,
    payload: &mut DeliveryPayload,
    member: AgentId,
    summary_mode: bool,
) -> std::result::Result<(), HeadFailure> {
    for message in &mut payload.messages {
        let wait_target = message.wait_target.take();
        // The status names and a notice's author name are text of its task.
        message.status_from = None;
        message.status_to = None;
        if message.sender.is_none() {
            message.sender_name = Some("fleet-board".to_owned());
        }
        let Some(reference) = &message.reference else {
            continue;
        };
        let Some(item) = reference.item else {
            continue;
        };
        message.item_ref = None;
        message.item_title = None;
        if let Some((slug, number, title, board)) = granted_item(conn, item, member)? {
            message.item_ref = Some(format!("{slug}#{number}"));
            if !hides_item_title_checked(conn, message.topic, seq_of(message))? {
                message.item_title = Some(title);
            }
            // Text that the notice took from its task also needs a grant on
            // the board that it stored. That grant can exist only while the
            // board exists.
            let Some(source) = reference.board else {
                continue;
            };
            if source != board && !db::is_board_member(conn, source, member)? {
                continue;
            }
            match message.topic {
                Some(Topic::WaitingOn) if message.item_title.is_some() => {
                    message.wait_target = wait_target;
                    if message.wait_target.is_none()
                        && let Some(notice) = read_message_record(conn, message.id)?
                    {
                        message.wait_target = resolve_wait_target(conn, &notice)?;
                    }
                }
                Some(Topic::Status) => {
                    if let Some(seq) = seq_of(message)
                        && let Some((from, to)) = event_transition(conn, seq)?
                    {
                        message.status_from = Some(from);
                        message.status_to = Some(to);
                    }
                }
                Some(Topic::Comment | Topic::Mentioned) => {
                    if let Some(notice) = read_message_record(conn, message.id)?
                        && let Some(author) = board_core::comment_notice_author(&notice)
                    {
                        message.sender_name = Some(author);
                    }
                }
                _ => {}
            }
        }
    }
    payload.summary = None;
    let Some(newest) = payload.messages.last().filter(|_| summary_mode) else {
        return Ok(());
    };
    if newest
        .topic
        .is_some_and(|topic| NAMES_TWO_BOARDS.contains(&topic))
    {
        return Ok(());
    }
    let reference = newest.reference.clone().unwrap_or_default();
    let item_granted = match reference.item {
        Some(item) => granted_item(conn, item, member)?.is_some(),
        None => true,
    };
    let board_granted = match reference.board {
        Some(board) => db::is_board_member(conn, board, member)?,
        None => true,
    };
    // A removed member holds no grant on the board, and the hosted summary of
    // a removal notice gives the board and the number of the claims only.
    if newest.topic == Some(Topic::MemberRemoved) || (item_granted && board_granted) {
        payload.summary = read_message_record(conn, newest.id)?
            .map(|source| board_core::DeliverySummary::of_hosted(&source));
    }
    Ok(())
}

/// Sets the item and board names of hosted inbox messages from the current
/// state for `member`. A message that names a board and no item keeps the
/// board when `member` holds a grant on it. Otherwise it has no board
/// reference, and a notice has no subject and no answers and has
/// `text_hidden`. The removal notice stays as it is.
///
/// A message that references an item keeps its item reference when `member`
/// holds a grant on the item's current board; `ref.board` is then that
/// board. A duplicate or move notice must also come from an event of a
/// kind that fits its topic, read at its `ref.seq`; a missing or ill-fitting
/// event hides the notice. When the event names a task or board that
/// `member` cannot read, the notice keeps its readable task and sets
/// `text_hidden`. When the board that a notice (not a direct message) stored
/// is unreadable, a duplicate or move notice is hidden; any other notice
/// about a readable task keeps its references and sets `text_hidden`. A
/// notice with `text_hidden` has no subject and no answers. A hidden message
/// has no references and no copied answers, and a hidden message that is not
/// a direct message has no subject; the board builds that subject from the
/// item.
pub(crate) fn scope_inbox_names(
    conn: &Connection,
    messages: &mut [board_core::MessageSummary],
    member: AgentId,
) -> Result<()> {
    let mut readable = std::collections::HashMap::new();
    let mut events = std::collections::HashMap::new();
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
                && !db::is_board_member(conn, board, member)?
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
        let current = item_readable(conn, &mut readable, item, member)?;
        let mut visible = current.is_some();
        let recorded = message
            .topic
            .filter(|topic| matches!(topic, Topic::Duplicate | Topic::Board));
        // The text of a notice can name the board that it stored. A readable
        // task keeps its reference; only the generated text is hidden.
        if visible
            && message.kind != MessageKind::Direct
            && let Some(stored) = reference.board
            && !db::is_board_member(conn, stored, member)?
        {
            if recorded.is_some() {
                visible = false;
            } else {
                message.text_hidden = true;
            }
        }
        if let Some(topic) = recorded.filter(|_| visible) {
            let names = match reference.seq {
                None => None,
                Some(seq) if events.contains_key(&(seq, topic)) => events[&(seq, topic)],
                Some(seq) => {
                    let known = event_names_readable(conn, &mut readable, topic, seq, member)?;
                    events.insert((seq, topic), known);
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

fn item_readable(
    conn: &Connection,
    cache: &mut std::collections::HashMap<board_core::ItemId, Option<BoardId>>,
    item: board_core::ItemId,
    member: AgentId,
) -> Result<Option<BoardId>> {
    if let Some(&known) = cache.get(&item) {
        return Ok(known);
    }
    let granted = granted_item(conn, item, member).map_err(head_failure_to_store)?;
    let board = granted.map(|(_, _, _, board)| board);
    cache.insert(item, board);
    Ok(board)
}

/// Whether `member` can read every task and board that the event at `seq`
/// names for a notice of `topic`. A missing event, an unknown event and an
/// event of a kind that does not fit the topic give `None`.
fn event_names_readable(
    conn: &Connection,
    cache: &mut std::collections::HashMap<board_core::ItemId, Option<BoardId>>,
    topic: Topic,
    seq: Seq,
    member: AgentId,
) -> Result<Option<bool>> {
    let Ok(seq) = i64::try_from(seq.0) else {
        return Ok(None);
    };
    let row: Option<(String, String)> = conn
        .query_row("SELECT kind,data FROM events WHERE seq=?", [seq], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
        .map_err(db::error)?;
    let Some((kind, data)) = row else {
        return Ok(None);
    };
    let Some(body) = EventBody::decode(&kind, db::decode(&data)?).map_err(db::json_error)? else {
        return Ok(None);
    };
    let Some((items, boards)) = board_core::quoted_items(topic, &body) else {
        return Ok(None);
    };
    for item in items {
        if item_readable(conn, cache, item, member)?.is_none() {
            return Ok(Some(false));
        }
    }
    for board in boards {
        if !db::is_board_member(conn, board, member)? {
            return Ok(Some(false));
        }
    }
    Ok(Some(true))
}

fn enrich_payload(
    conn: &Connection,
    payload: &mut DeliveryPayload,
    notices: &[Message],
) -> std::result::Result<(), HeadFailure> {
    for (message, notice) in payload.messages.iter_mut().zip(notices) {
        if message.sender_name.is_none() {
            message.sender_name = Some(match message.sender {
                Some(sender) => conn
                    .query_row(
                        "SELECT name FROM agents WHERE id=?",
                        [sender.to_string()],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(db::error)?
                    .unwrap_or_else(|| sender.to_string()),
                None => "fleet-board".to_owned(),
            });
        }
        if let Some(item) = message
            .reference
            .as_ref()
            .and_then(|reference| reference.item)
        {
            let display: Option<(String, i64, String)> = conn
                .query_row(
                    "SELECT b.slug,i.number,i.title FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=?",
                    [item.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(db::error)?;
            if let Some((board, number, title)) = display {
                message.item_ref = Some(format!("{board}#{number}"));
                if !hides_item_title(conn, message.topic, seq_of(message))? {
                    message.item_title = Some(title);
                }
            }
        }
        if message.topic == Some(Topic::WaitingOn) && message.item_title.is_some() {
            message.wait_target = resolve_wait_target(conn, notice)?;
        }
        if message.topic == Some(Topic::Status)
            && let Some(seq) = message
                .reference
                .as_ref()
                .and_then(|reference| reference.seq)
            && let Some((from, to)) = event_transition(conn, seq)?
        {
            message.status_from = Some(from);
            message.status_to = Some(to);
        }
    }
    Ok(())
}
/// The largest number of unread messages one delivery batch freezes.
const MAX_BATCH: i64 = 100;
/// The first `?3` live rows of a channel's lane (`?1`, `?2`) in `seq` order,
/// each with its message when unread. The lane's live head index gives them
/// in order, so the `LIMIT` ends the scan: a new batch reads a bounded prefix
/// of its lane, however long the lane is.
const LANE_PREFIX: &str = "SELECT d.seq,d.state,d.next_at,m.data FROM deliveries d INDEXED BY deliveries_live_head_lane LEFT JOIN messages m ON m.id=d.message_id AND m.read_at IS NULL WHERE d.channel_id=?1 AND d.lane=?2 AND d.state IN ('pending','retrying','in_flight') ORDER BY d.seq LIMIT ?3";
/// Freezes the pending rows of that prefix through `seq` `?4` as batch `?1`.
const LANE_ASSIGN: &str = "UPDATE deliveries INDEXED BY deliveries_live_head_lane SET batch_key=?1 WHERE channel_id=?2 AND lane=?3 AND state IN ('pending','retrying','in_flight') AND seq<=?4 AND state='pending'";

/// Active batch keys none of whose members is still unread, decided once per
/// batch (one pass over the batch rows, each joined to its message by id)
/// rather than re-scanning the batch for every member row.
fn drained_batches(scope: &str) -> String {
    format!(
        "SELECT d.batch_key FROM deliveries d LEFT JOIN messages m ON m.id=d.message_id AND m.read_at IS NULL WHERE d.state IN {ACTIVE} AND d.batch_key IS NOT NULL{scope} GROUP BY d.batch_key HAVING COUNT(m.id)=0"
    )
}

/// Called inside the read/removal/disable transaction. Frozen batches are
/// cancelled as a unit only when no unread member remains; their payload and
/// key must otherwise remain byte-for-byte stable through retries.
/// `excluded` is an exclusion snapshot (a JSON array of channel ids) whose
/// rows stay as they are.
pub(crate) fn cancel_stale(conn: &Connection, now: Timestamp, excluded: &str) -> Result<()> {
    let keep = "channel_id NOT IN (SELECT value FROM json_each(?2))";
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=?1 WHERE state IN {ACTIVE} AND {keep} AND channel_id IN (SELECT c.id FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.active=0 OR a.state!='active')"),params![now.0,excluded]).map_err(db::error)?;
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=?1 WHERE state='pending' AND batch_key IS NULL AND {keep} AND NOT EXISTS(SELECT 1 FROM messages m WHERE m.id=deliveries.message_id AND m.read_at IS NULL)"),params![now.0,excluded]).map_err(db::error)?;
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=?1 WHERE state IN {ACTIVE} AND {keep} AND batch_key IN ({DRAINED_BATCHES})", DRAINED_BATCHES = drained_batches("")),params![now.0,excluded]).map_err(db::error)?;
    Ok(())
}
/// Per-event cancellation stays inside one recipient's indexed channel set.
pub(crate) fn cancel_agent(conn: &Connection, agent: AgentId, now: Timestamp) -> Result<()> {
    let scope = "channel_id IN (SELECT id FROM delivery_channels WHERE agent=?)";
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=? WHERE state IN {ACTIVE} AND {scope} AND channel_id IN (SELECT c.id FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.active=0 OR a.state!='active')"),params![now.0,agent.to_string()]).map_err(db::error)?;
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=? WHERE state='pending' AND batch_key IS NULL AND {scope} AND NOT EXISTS(SELECT 1 FROM messages m WHERE m.id=deliveries.message_id AND m.read_at IS NULL)"),params![now.0,agent.to_string()]).map_err(db::error)?;
    conn.execute(&format!("UPDATE deliveries SET state='cancelled',finished_at=? WHERE state IN {ACTIVE} AND batch_key IN ({DRAINED_BATCHES})", DRAINED_BATCHES = drained_batches(&format!(" AND d.{scope}"))),params![now.0,agent.to_string()]).map_err(db::error)?;
    Ok(())
}
pub(crate) fn cancel_message(conn: &Connection, message: MessageId, now: Timestamp) -> Result<()> {
    conn.execute("UPDATE deliveries SET state='cancelled',finished_at=? WHERE message_id=? AND state='pending' AND batch_key IS NULL",params![now.0,message.to_string()]).map_err(db::error)?;
    Ok(())
}
type ChannelRow = (String, Option<i64>, Option<String>, Option<String>);

fn channel_row(conn: &Connection, id: &str) -> rusqlite::Result<Option<ChannelRow>> {
    conn.query_row(
        "SELECT data,next_probe_at,pending_session,repoint_refused FROM delivery_channels WHERE id=? AND active=1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
}

fn channel(conn: &Connection, id: &str) -> Result<DeliveryChannel> {
    channel_from_row(channel_row(conn, id).map_err(db::error)?)
}

fn channel_from_row(row: Option<ChannelRow>) -> Result<DeliveryChannel> {
    let (data, next_probe_at, pending_session, repoint_refused) =
        row.ok_or(StoreError::NotFound {
            what: "delivery channel",
        })?;
    let mut channel: DeliveryChannel = db::decode(&data)?;
    channel.next_probe_at = next_probe_at.map(Timestamp);
    channel.pending_session = pending_session;
    channel.repoint_refused = repoint_refused.as_deref().map(db::decode).transpose()?;
    Ok(channel)
}

pub(crate) fn validate_escalate_to(conn: &Connection, name: &AgentName, field: &str) -> Result<()> {
    let active: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE name=? AND state='active')",
            [name.as_str()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    if !active {
        return Err(StoreError::Invalid(format!(
            "{field} must name an existing active agent"
        )));
    }
    Ok(())
}
/// The channel record and the owner's agent record that a health change
/// rewrites, each checked to name the row that holds it. The claim path does
/// not use this check.
fn health_records(conn: &Connection, id: &str) -> Result<(DeliveryChannel, Agent)> {
    let channel = channel(conn, id)?;
    if channel.id != id {
        return Err(StoreError::Internal(
            "a delivery channel record names another channel".into(),
        ));
    }
    let agent: String = conn
        .query_row(
            "SELECT agent FROM delivery_channels WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    let owner = agent.parse::<AgentId>()?;
    let agent: Agent = db::one(conn, "agents", owner, "agent")?;
    if agent.id != owner {
        return Err(StoreError::Internal(
            "an agent record names another agent".into(),
        ));
    }
    Ok((channel, agent))
}

/// What a health change does to the channel's `last_error`.
enum LastError {
    Keep,
    Clear,
    /// Replace it, unless the stored one is the same failure (its `at` stays).
    Set(DeliveryFailure),
}

/// Changes a channel's health and `last_error`, and records `last` as its
/// `last_delivery` when the change finishes a batch. `last_delivery` is
/// bookkeeping: it alone never writes an event.
fn set_health(
    m: &mut Mutation<'_>,
    id: &str,
    state: DeliveryChannelState,
    dead: u32,
    error: LastError,
    last: Option<DeliveryResult>,
) -> Result<()> {
    let (mut channel, mut agent) = health_records(m.conn, id)?;
    let old = channel.state;
    channel.state = state;
    if let Some(result) = last {
        // The completion order: one more than the highest order on the
        // agent's channels (this channel included). This transaction is on
        // the serialized writer, so the order only goes up for the agent,
        // whatever the clock does.
        let order = agent
            .delivery_channels
            .iter()
            .chain(std::iter::once(&channel))
            .filter_map(|known| known.last_delivery)
            .map(|known| known.order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        channel.last_delivery = Some(LastDelivery {
            result,
            at: m.ctx.now,
            order,
        });
    }
    let error_changed = match error {
        LastError::Keep => false,
        LastError::Clear => channel.last_error.take().is_some(),
        LastError::Set(failure) => {
            let same = channel
                .last_error
                .as_ref()
                .is_some_and(|stored| stored.same_as(&failure));
            if !same {
                channel.last_error = Some(failure);
            }
            !same
        }
    };
    // A channel that stays degraded keeps its probe schedule (a recorded
    // probe failure must not move it); entering degraded schedules the first.
    if !(old == DeliveryChannelState::Degraded && state == DeliveryChannelState::Degraded) {
        channel.next_probe_at = (state == DeliveryChannelState::Degraded)
            .then(|| Timestamp(m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS)));
    }
    m.conn
        .execute(
            "UPDATE delivery_channels SET state=?,consecutive_dead=?,next_probe_at=?,data=? WHERE id=?",
            params![
                db::enum_text(&state)?,
                dead,
                channel.next_probe_at.map(|at| at.0),
                db::encode(&channel)?,
                id
            ],
        )
        .map_err(db::error)?;
    if let Some(current) = agent.delivery_channels.iter_mut().find(|c| c.id == id) {
        *current = channel.clone();
    }
    m.conn
        .execute(
            "UPDATE agents SET data=? WHERE id=?",
            params![db::encode(&agent)?, agent.id.to_string()],
        )
        .map_err(db::error)?;
    if old != state || error_changed {
        m.emit(
            None,
            None,
            board_core::EventBody::AgentUpdated {
                agent: agent.clone(),
            },
        )?;
    }
    if old == DeliveryChannelState::Degraded && state == DeliveryChannelState::Ok {
        // The degraded wait never counts toward a retry budget: each retrying
        // batch of the channel opens a new interval at its next claim, however
        // it came to be retrying during the degrade (it was in backoff when the
        // other lane degraded the channel, its lease expired, or it failed
        // after the degrade). A batch still in flight was claimed before the
        // degrade, which kept the degrade time in its `next_at`: its interval
        // start moves later by the degraded wait, so its own outcome charges
        // the time before the degrade and after the recovery only.
        m.conn
            .execute(
                "UPDATE deliveries SET interval_at=CASE state WHEN 'retrying' THEN NULL ELSE interval_at+?1-next_at END WHERE channel_id=?2 AND state IN ('retrying','in_flight')",
                params![m.ctx.now.0, id],
            )
            .map_err(db::error)?;
        let rearmed = rearm_unread(m, &agent, &channel)?;
        notify_recovered(m, &agent, &channel, rearmed)?;
    } else if old != DeliveryChannelState::Degraded && state == DeliveryChannelState::Degraded {
        // A batch of the channel in flight now (the other lane's) was claimed
        // before the degrade. The degrade charges it nothing: only its own
        // outcome does. Its `next_at` (not read while in flight) keeps the
        // degrade time, so a retry recorded during the degrade charges its
        // interval up to the degrade only, and the recovery moves its
        // interval start later by the degraded wait.
        m.conn
            .execute(
                "UPDATE deliveries SET next_at=?1 WHERE channel_id=?2 AND state='in_flight'",
                params![m.ctx.now.0, id],
            )
            .map_err(db::error)?;
        notify_degraded(m, &agent, &channel)?;
    }
    Ok(())
}

fn escalation_recipient(conn: &Connection, channel: &DeliveryChannel) -> Result<Option<AgentId>> {
    let setting = crate::inbox::settings(conn)?.delivery.escalate_to;
    let Some(name) = channel.registration.escalate_to().cloned().or(setting) else {
        return Ok(None);
    };
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM agents WHERE name=? AND state='active'",
            [name.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?;
    Ok(id.map(|id| id.parse()).transpose()?)
}

fn admit_escalation(
    m: &mut Mutation<'_>,
    owner: &Agent,
    channel: &DeliveryChannel,
    topic: Topic,
    subject: &str,
    body: &str,
) -> Result<()> {
    let Some(recipient) = escalation_recipient(m.conn, channel)? else {
        return Ok(());
    };
    crate::inbox::admit_notification(
        m,
        Message {
            id: MessageId::new(),
            recipient,
            thread: None,
            sender: None,
            kind: MessageKind::Notification,
            topic: Some(topic),
            subject: Some(MessageSubject::parse(subject)?),
            body: MessageBody::parse(body)?,
            reference: Some(MessageRef {
                agent: Some(owner.id),
                channel: Some(channel.id.clone()),
                ..MessageRef::default()
            }),
            created_at: m.ctx.now,
            read_at: None,
            instructions: None,
            answers: None,
            role: Some(board_core::RecipientRole::Escalation),
            urgency: None,
            urgent: false,
        },
        None,
    )
}

fn notify_degraded(m: &mut Mutation<'_>, owner: &Agent, channel: &DeliveryChannel) -> Result<()> {
    let kind = db::enum_text(&channel.registration.kind())?;
    // One fleet caller refusal degrades a channel at once:
    // say so, with the fix, instead of "after 3 failed deliveries".
    let refused = channel
        .last_error
        .as_ref()
        .is_some_and(|failure| failure.reason == DeliveryFailureReason::UnauthorizedCaller);
    let body = if refused {
        format!(
            "Delivery channel {} ({kind}) of agent {} degraded: fleet refused boardd as a caller (unauthorized_caller). Its messages stay in its inbox. Run boardd under launchd, not from a fleet session (docs/macos-launchd.md), then probe it as the local administrator: `board agent test-delivery {} --admin` (it also prints the reason). fleet-board probes the channel every 15 minutes and on the agent's next request, and tells you when it recovers.",
            channel.id, owner.name, owner.name
        )
    } else {
        format!(
            "Delivery channel {} ({kind}) of agent {} degraded after 3 failed deliveries. Its messages stay in its inbox. fleet-board probes the channel every 15 minutes and on the agent's next request, and tells you when it recovers.",
            channel.id, owner.name
        )
    };
    admit_escalation(
        m,
        owner,
        channel,
        Topic::DeliveryDegraded,
        &format!("Delivery to {} degraded", owner.name),
        &body,
    )
}

fn notify_recovered(
    m: &mut Mutation<'_>,
    owner: &Agent,
    channel: &DeliveryChannel,
    rearmed: u64,
) -> Result<()> {
    let kind = db::enum_text(&channel.registration.kind())?;
    let (noun, verb) = if rearmed == 1 {
        ("message", "was")
    } else {
        ("messages", "were")
    };
    admit_escalation(
        m,
        owner,
        channel,
        Topic::DeliveryRecovered,
        &format!("Delivery to {} recovered", owner.name),
        &format!(
            "Delivery channel {} ({kind}) of agent {} recovered; {rearmed} unread {noun} {verb} re-armed for delivery.",
            channel.id, owner.name
        ),
    )
}

fn rearm_unread(m: &Mutation<'_>, owner: &Agent, channel: &DeliveryChannel) -> Result<u64> {
    let message_ids: Vec<String> = {
        let mut statement = m.conn.prepare("SELECT m.id FROM messages m WHERE m.recipient=? AND m.read_at IS NULL AND NOT EXISTS(SELECT 1 FROM deliveries d WHERE d.channel_id=? AND d.message_id=m.id AND d.state IN ('pending','retrying','in_flight')) ORDER BY m.seq").map_err(db::error)?;
        let rows = statement
            .query_map(params![owner.id.to_string(), channel.id], |row| row.get(0))
            .map_err(db::error)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(db::error)?
    };
    let quiet_ms = i64::from(channel.registration.quiet_secs()).saturating_mul(1_000);
    let next_at = m.ctx.now.0.saturating_add(quiet_ms);
    for message_id in &message_ids {
        // A re-armed message is late already, so it goes in the immediate
        // lane whatever its first lane was.
        m.conn.execute("INSERT INTO deliveries(channel_id,message_id,state,created_at,next_at,batch_key,batch_data,attempt,started_at,finished_at,failing_ms,interval_at,waits,lane) VALUES(?,?,'pending',?,?,NULL,NULL,0,NULL,NULL,0,NULL,0,'immediate') ON CONFLICT(channel_id,message_id) DO UPDATE SET state='pending',created_at=excluded.created_at,next_at=excluded.next_at,batch_key=NULL,batch_data=NULL,attempt=0,started_at=NULL,finished_at=NULL,failing_ms=0,interval_at=NULL,waits=0,lane='immediate' WHERE deliveries.state NOT IN ('pending','retrying','in_flight')",params![channel.id,message_id,m.ctx.now.0,next_at]).map_err(db::error)?;
    }
    u64::try_from(message_ids.len()).map_err(db::invalid)
}

/// Records a pending fleet session while leaving the approved routing unchanged.
pub(crate) fn request_repoint(
    m: &mut Mutation<'_>,
    agent_id: AgentId,
    channel_id: &str,
    session: &str,
) -> Result<Agent> {
    if !board_core::delivery::valid_session(session) {
        return Err(StoreError::Invalid(
            "invalid fleet session reference".into(),
        ));
    }
    let mut agent: Agent = db::one(m.conn, "agents", agent_id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Err(StoreError::Invalid(
            "agent must be active to repoint a channel".into(),
        ));
    }
    let index = agent
        .delivery_channels
        .iter()
        .position(|channel| channel.id == channel_id)
        .ok_or_else(|| {
            StoreError::Invalid("channel must name this agent's fleet channel".into())
        })?;
    let mut channel = agent.delivery_channels[index].clone();
    let board_core::DeliveryChannelRegistration::Fleet {
        session: current, ..
    } = &channel.registration
    else {
        return Err(StoreError::Invalid(
            "channel must be a fleet channel".into(),
        ));
    };
    if channel.pending_session.as_deref() == Some(session)
        || (session == current && channel.pending_session.is_none())
    {
        return Ok(agent);
    }
    channel.pending_session = (session != current).then(|| session.to_owned());
    channel.repoint_refused = None;
    agent.delivery_channels[index] = channel.clone();
    m.conn
        .execute(
            "UPDATE delivery_channels SET pending_session=?,repoint_refused=NULL,data=? WHERE id=? AND agent=? AND active=1",
            params![channel.pending_session, db::encode(&channel)?, channel_id, agent_id.to_string()],
        )
        .map_err(db::error)?;
    crate::operations::save_agent(m.conn, &agent)?;
    m.conn
        .execute(
            "UPDATE deliveries SET state='cancelled',finished_at=? WHERE channel_id=? AND batch_key IS NOT NULL AND state IN ('pending','retrying','in_flight')",
            params![m.ctx.now.0, channel_id],
        )
        .map_err(db::error)?;
    rearm_unread(m, &agent, &channel)?;
    m.emit(
        None,
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

/// Settles the worker's observation only if this pending session is still current.
pub(crate) fn settle_repoint(
    m: &mut Mutation<'_>,
    agent_id: AgentId,
    channel_id: &str,
    pending_session: &str,
    refusal: Option<board_core::RepointRefusedReason>,
) -> Result<bool> {
    let mut agent: Agent = db::one(m.conn, "agents", agent_id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Ok(false);
    }
    let Some(index) = agent
        .delivery_channels
        .iter()
        .position(|channel| channel.id == channel_id)
    else {
        return Ok(false);
    };
    let mut channel = agent.delivery_channels[index].clone();
    if channel.pending_session.as_deref() != Some(pending_session) {
        return Ok(false);
    }
    if let Some(reason) = refusal {
        channel.pending_session = None;
        channel.repoint_refused = Some(board_core::RepointRefused {
            at: m.ctx.now,
            reason,
        });
    } else {
        let board_core::DeliveryChannelRegistration::Fleet { session, .. } =
            &mut channel.registration
        else {
            return Ok(false);
        };
        pending_session.clone_into(session);
        channel.pending_session = None;
        channel.repoint_refused = None;
    }
    agent.delivery_channels[index] = channel.clone();
    let refused = channel
        .repoint_refused
        .as_ref()
        .map(db::encode)
        .transpose()?;
    m.conn
        .execute(
            "UPDATE delivery_channels SET pending_session=NULL,repoint_refused=?,data=? WHERE id=? AND agent=? AND active=1",
            params![refused, db::encode(&channel)?, channel_id, agent_id.to_string()],
        )
        .map_err(db::error)?;
    crate::operations::save_agent(m.conn, &agent)?;
    m.emit(
        None,
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    match refusal {
        Some(reason) => notify_repoint_refused(m, &agent, &channel, reason)?,
        None => notify_repointed(m, &agent, &channel)?,
    }
    Ok(true)
}

fn notify_repointed(m: &mut Mutation<'_>, owner: &Agent, channel: &DeliveryChannel) -> Result<()> {
    admit_escalation(
        m,
        owner,
        channel,
        Topic::DeliveryRepointed,
        &format!("Fleet delivery to {} was repointed", owner.name),
        &format!(
            "Fleet channel {} of agent {} was repointed after worker verification.",
            channel.id, owner.name
        ),
    )
}

fn notify_repoint_refused(
    m: &mut Mutation<'_>,
    owner: &Agent,
    channel: &DeliveryChannel,
    reason: board_core::RepointRefusedReason,
) -> Result<()> {
    let detail = match reason {
        board_core::RepointRefusedReason::OtherWorktree => {
            "the sessions belong to different worktrees or projects"
        }
        board_core::RepointRefusedReason::SessionUnknown => {
            "fleet could not show one of the sessions"
        }
        board_core::RepointRefusedReason::Unknown => "fleet did not verify the requested session",
    };
    admit_escalation(
        m,
        owner,
        channel,
        Topic::DeliveryRepointRefused,
        &format!("Fleet delivery to {} kept its session", owner.name),
        &format!(
            "Fleet channel {} of agent {} kept its current session because {detail}.",
            channel.id, owner.name
        ),
    )
}

/// The number of due channels a scheduled probe claim reads at a time.
const PROBE_SCAN_PAGE: i64 = 32;

pub(crate) fn claim_probes(
    m: &mut Mutation<'_>,
    agent: Option<AgentId>,
    limit: u32,
) -> Result<Vec<ProbeClaim>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let agent_id = agent.map(|id| id.to_string());
    // The due channels are read in pages, in due order, so a large backlog is
    // not collected at once. A claimed channel leaves the due set of a
    // scheduled pass (its next probe is in the future) and a skipped one
    // stays, so the next page starts after the skipped ones. A pass for one
    // agent keeps every channel due, so it reads them all in one page (an
    // agent has few). So does a pass at a time so late that a claimed
    // channel stays due.
    let stays_due = m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS) <= m.ctx.now.0;
    let page = if agent_id.is_some() || stays_due {
        i64::MAX
    } else {
        PROBE_SCAN_PAGE
    };
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut probes = Vec::new();
    let mut skipped = 0_u32;
    'scan: loop {
        // An id that cannot be read counts as a skipped channel.
        let candidates: Vec<Option<String>> = {
            let mut statement = m
                .conn
                .prepare("SELECT c.id FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.active=1 AND c.state='degraded' AND a.state='active' AND (? IS NULL OR c.agent=?) AND (? IS NOT NULL OR c.next_probe_at IS NULL OR c.next_probe_at<=?) ORDER BY c.next_probe_at,c.id LIMIT ? OFFSET ?")
                .map_err(db::error)?;
            let rows = statement
                .query_map(
                    params![
                        agent_id,
                        agent_id,
                        agent_id,
                        m.ctx.now.0,
                        page,
                        i64::from(skipped)
                    ],
                    |row| Ok(row.get::<_, String>(0).ok()),
                )
                .map_err(db::error)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db::error)?
        };
        let full = i64::try_from(candidates.len()).unwrap_or(i64::MAX) >= page;
        for candidate in candidates {
            if probes.len() >= wanted {
                break 'scan;
            }
            // A channel whose records do not name it is skipped: the others
            // still claim, and nothing is written for it.
            let Some(id) = candidate else {
                skipped += 1;
                continue;
            };
            let (mut channel, mut owner) = match health_records(m.conn, &id) {
                Ok(records) => records,
                // A database error that ended the transaction is not a
                // damaged record: the claim stops and reports it.
                Err(error) if m.conn.is_autocommit() => return Err(error),
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            channel.next_probe_at = Some(Timestamp(
                m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS),
            ));
            m.conn
            .execute(
                "UPDATE delivery_channels SET next_probe_at=?,data=? WHERE id=? AND active=1 AND state='degraded'",
                params![
                    channel.next_probe_at.map(|at| at.0),
                    db::encode(&channel)?,
                    id
                ],
            )
            .map_err(db::error)?;
            if let Some(current) = owner
                .delivery_channels
                .iter_mut()
                .find(|current| current.id == id)
            {
                *current = channel.clone();
            }
            m.conn
                .execute(
                    "UPDATE agents SET data=? WHERE id=?",
                    params![db::encode(&owner)?, owner.id.to_string()],
                )
                .map_err(db::error)?;
            // Probe scheduling is the worker's bookkeeping, like an outbox
            // row's `next_at` (ARCHITECTURE §5): no event. Events carry no
            // channel routing anyway, so one would say nothing.
            probes.push(ProbeClaim {
                agent: AgentRef::from(&owner),
                channel,
                session: owner.harness_ref.unwrap_or_default(),
            });
        }
        if !full || probes.len() >= wanted {
            break;
        }
    }
    if skipped > 0 {
        tracing::warn!(
            unreadable = skipped,
            "delivery.probe_claim.channels_skipped"
        );
    }
    Ok(probes)
}

/// The oldest due head row of a channel, as its own columns say it is.
struct Head {
    channel: String,
    state: String,
    key: Option<String>,
    lane: String,
    attempt: i64,
    failing_ms: u64,
    owner: String,
}

/// Why one head channel cannot claim.
enum HeadFailure {
    /// A record of this channel cannot be read or does not name its row.
    Record,
    /// The store failed: no record is to blame.
    Store(StoreError),
}

fn head_failure_to_store(failure: HeadFailure) -> StoreError {
    match failure {
        HeadFailure::Store(error) => error,
        HeadFailure::Record => StoreError::Internal("unreadable delivery record".into()),
    }
}

impl From<StoreError> for HeadFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Whether a read failed because of the stored value, not the store.
fn is_record_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::QueryReturnedNoRows
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::Utf8Error(..)
    )
}

fn record_read(error: rusqlite::Error) -> HeadFailure {
    if is_record_error(&error) {
        HeadFailure::Record
    } else {
        HeadFailure::Store(db::error(error))
    }
}

/// Claims the oldest due batch. A head channel with a record that cannot be
/// read, or that does not name its row, is skipped for this call: nothing of
/// it is written, the claim goes on with the next due head in `seq` order, and
/// the rows of the skipped channel stay as they were. Every read of a record
/// of the head comes before the first write, so a skip has nothing to undo.
/// A failure of the store itself fails the call. Each skipped head logs its
/// delivery row id (and canonical channel id) once per row with the manual
/// clear path; no message text, payload or token is logged.
pub(crate) fn claim(m: &mut Mutation<'_>, excluded: &str) -> Result<Option<DeliveryBatch>> {
    let mut skipped: Vec<String> = Vec::new();
    let claimed = loop {
        let exclusion = exclusion_with(excluded, &skipped)?;
        // Stale cancellations normally happen at their originating mutation.
        // This also handles recovery from older binaries and incomplete legacy
        // rows.
        let sql = format!(
            "SELECT d.channel_id,d.state,d.batch_key,d.lane,d.attempt,d.failing_ms,c.agent,d.seq {DUE_HEADS} AND d.next_at<=?2 ORDER BY d.seq LIMIT 1"
        );
        // The channel is read first: a column of the head that cannot be
        // decoded then names the channel to skip.
        let found: Option<(String, i64, rusqlite::Result<Head>)> = m
            .conn
            .query_row(&sql, params![exclusion, m.ctx.now.0], |r| {
                let channel: String = r.get(0)?;
                let seq: i64 = r.get(7)?;
                let head = (|| {
                    Ok(Head {
                        channel: channel.clone(),
                        state: r.get(1)?,
                        key: r.get(2)?,
                        lane: r.get(3)?,
                        attempt: r.get(4)?,
                        failing_ms: db::unsigned(r, 5)?,
                        owner: r.get(6)?,
                    })
                })();
                Ok((channel, seq, head))
            })
            .optional()
            .map_err(db::error)?;
        let Some((channel, seq, head)) = found else {
            break None;
        };
        let outcome = match head {
            Ok(head) => claim_head(m, &exclusion, &head),
            Err(error) => Err(record_read(error)),
        };
        match outcome {
            Ok(batch) => break batch,
            Err(HeadFailure::Record) => {
                log_skipped_head(seq, &channel);
                skipped.push(channel);
            }
            Err(HeadFailure::Store(error)) => return Err(error),
        }
    };
    Ok(claimed)
}

/// Logs the delivery row id and canonical channel id once per skipped row
/// (bounded set cleared past its cap) with the manual clear path. Never logs
/// message text, payload or tokens.
fn log_skipped_head(seq: i64, channel: &str) {
    const MAX_LOGGED_SKIPS: usize = 512;
    static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(String, i64)>>> =
        std::sync::LazyLock::new(Default::default);
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (channel.to_owned(), seq);
    if !seen.insert(key) {
        return;
    }
    if seen.len() > MAX_LOGGED_SKIPS {
        seen.clear();
        seen.insert((channel.to_owned(), seq));
    }
    drop(seen);
    let safe_channel = channel
        .strip_prefix("chn_")
        .is_some_and(|rest| rest.parse::<MessageId>().is_ok())
        .then_some(channel);
    tracing::warn!(
        delivery_seq = seq,
        channel = safe_channel,
        "delivery.claim.head_skipped: clear by replacing the channel or disabling the agent"
    );
}

/// The exclusion snapshot of the caller with the channels skipped so far.
fn exclusion_with(excluded: &str, skipped: &[String]) -> Result<String> {
    if skipped.is_empty() {
        return Ok(excluded.to_owned());
    }
    let mut channels: Vec<String> = db::decode(excluded)?;
    channels.extend(skipped.iter().cloned());
    db::encode(&channels)
}

fn claim_head(
    m: &mut Mutation<'_>,
    excluded: &str,
    head: &Head,
) -> std::result::Result<Option<DeliveryBatch>, HeadFailure> {
    let id = head.channel.as_str();
    let lane = head.lane.as_str();
    let mut batch = if let Some(key) = &head.key {
        if head.state != "retrying" {
            return Err(HeadFailure::Record);
        }
        let data: Option<String> = m
            .conn
            .query_row(
                "SELECT batch_data FROM deliveries WHERE batch_key=? AND channel_id=? AND batch_data IS NOT NULL",
                params![key, id],
                |r| r.get(0),
            )
            .optional()
            .map_err(record_read)?;
        let mut batch: DeliveryBatch =
            db::decode(&data.ok_or(HeadFailure::Record)?).map_err(|_| HeadFailure::Record)?;
        let attempt = u32::try_from(head.attempt).map_err(|_| HeadFailure::Record)?;
        if !batch_names_the_row(&batch, id, key, attempt, &head.owner) {
            return Err(HeadFailure::Record);
        }
        batch.failing_ms = m
            .conn
            .query_row(
                "SELECT failing_ms FROM deliveries WHERE batch_key=? AND channel_id=? ORDER BY seq LIMIT 1",
                params![key, id],
                |row| db::unsigned(row, 0),
            )
            .optional()
            .map_err(record_read)?
            .ok_or(HeadFailure::Record)?;
        if matches!(
            batch.channel.registration,
            DeliveryChannelRegistration::Fleet { .. }
        ) && let Some(newest) = batch.payload.messages.last()
            && newest.topic == Some(Topic::Comment)
            && let Some(summary) = &mut batch.payload.summary
        {
            summary.body_excerpt = match read_message_record(m.conn, newest.id)? {
                Some(source) => board_core::DeliverySummary::of(&source).body_excerpt,
                None => String::new(),
            };
        }
        // A retry or a reclaim sets the frozen item names from the items'
        // current boards and the recipient's grants at this claim, and
        // stores the result with the batch under the same key.
        if m.admin_grants_only {
            let summary_mode =
                batch.channel.registration.content() == board_core::DeliveryContent::Summary;
            scope_item_names_checked(m.conn, &mut batch.payload, batch.agent.id, summary_mode)?;
        }
        batch
    } else {
        if head.state != "pending" {
            return Err(HeadFailure::Record);
        }
        let channel = channel_row(m.conn, id).map_err(record_read)?;
        let channel = channel_from_row(channel).map_err(|_| HeadFailure::Record)?;
        if channel.id != id {
            return Err(HeadFailure::Record);
        }
        let agent: Option<String> = m
            .conn
            .query_row("SELECT data FROM agents WHERE id=?", [&head.owner], |r| {
                r.get(0)
            })
            .optional()
            .map_err(record_read)?;
        let agent: Agent =
            db::decode(&agent.ok_or(HeadFailure::Record)?).map_err(|_| HeadFailure::Record)?;
        if agent.id.to_string() != head.owner {
            return Err(HeadFailure::Record);
        }
        // A batch freezes at most MAX_BATCH unread messages of its lane,
        // oldest first, from the lane's bounded prefix, so its payload and
        // every per-batch query stay bounded; the rest wait for the next
        // batch, and `unread` still carries the full count. A batch never
        // mixes lanes. The immediate lane sweeps the pending rows behind its
        // due head, as before lanes, up to the first row that a batch holds.
        // The digest lane takes only its due prefix: it stops at the first
        // unread row that is not due, so a row never goes out before an older
        // one.
        let digest = lane == DeliveryLane::Digest.as_str();
        let mut messages: Vec<Message> = Vec::new();
        let mut last = None;
        {
            let mut statement = m.conn.prepare(LANE_PREFIX).map_err(db::error)?;
            let rows = statement
                .query_map(params![id, lane, MAX_BATCH], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(db::error)?;
            for row in rows {
                let (seq, state, next_at, data) = row.map_err(record_read)?;
                // A batch of this lane holds the row already: stop there, so
                // a row that a recovery re-armed in front of a frozen batch
                // never takes newer rows out before it.
                if state != "pending" {
                    break;
                }
                // Read: `cancel_stale` cancels it.
                let Some(data) = data else {
                    continue;
                };
                if digest && next_at > m.ctx.now.0 {
                    break;
                }
                messages.push(db::decode(&data).map_err(|_| HeadFailure::Record)?);
                last = Some(seq);
            }
        }
        let Some(last) = last else {
            cancel_stale(m.conn, m.ctx.now, excluded)?;
            return Ok(None);
        };
        let mut payload = DeliveryPayload::from_messages(
            AgentRef::from(&agent),
            &messages,
            crate::inbox::unread(m.conn, agent.id)?,
            channel.registration.content(),
        );
        enrich_payload(m.conn, &mut payload, &messages)?;
        if m.admin_grants_only {
            let summary_mode =
                channel.registration.content() == board_core::DeliveryContent::Summary;
            scope_item_names_checked(m.conn, &mut payload, agent.id, summary_mode)?;
        }
        payload.session = agent.harness_ref.clone().unwrap_or_default();
        // Only a digest batch names its lane: an immediate payload stays
        // byte for byte what it was before lanes.
        payload.lane = digest.then_some(DeliveryLane::Digest);
        let key = format!("batch_{}", MessageId::new());
        m.conn
            .execute(LANE_ASSIGN, params![key, id, lane, last])
            .map_err(db::error)?;
        DeliveryBatch {
            key,
            channel,
            agent: AgentRef::from(&agent),
            payload,
            attempt: 0,
            created_at: m.ctx.now,
            failing_ms: head.failing_ms,
        }
    };
    batch.attempt = batch
        .attempt
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("delivery attempt counter exhausted".into()))?;
    m.conn.execute("UPDATE deliveries SET state='in_flight',attempt=?,started_at=?,interval_at=COALESCE(interval_at,?) WHERE batch_key=? AND channel_id=? AND state IN ('pending','retrying')",params![batch.attempt,m.ctx.now.0,m.ctx.now.0,batch.key,id]).map_err(db::error)?;
    // Store the envelope exactly once, on the batch's first row. Duplicating it
    // on every member would turn a 10k-message batch into quadratic disk usage.
    m.conn.execute("UPDATE deliveries SET batch_data=? WHERE seq=(SELECT MIN(seq) FROM deliveries WHERE batch_key=? AND channel_id=?)",params![db::encode(&batch)?,batch.key,id]).map_err(db::error)?;
    Ok(Some(batch))
}
/// After a `digest_secs` change, moves each pending digest row of the agent
/// that no batch holds to its due time under `prefs` when that is earlier,
/// never later; the lane stays. The due time keeps the quiet window of the
/// row's channel from the row's creation. One statement per channel moves
/// only the rows whose due time is earlier, inside SQLite: no row is loaded
/// into memory.
pub(crate) fn lower_digest_rows(
    conn: &Connection,
    agent: AgentId,
    prefs: &DeliveryPrefs,
    now: Timestamp,
) -> Result<()> {
    // `DeliveryPrefs::digest_due_at` in SQL, for the row's quiet bound
    // (`created_at` plus `?2` ms): the next digest time after now (`?3`,
    // now when digests are off) when the bound is not later; else the first
    // digest time (`?3` plus whole periods of `?4` ms) at or after the
    // bound, or the bound itself when digests are off.
    const DUE: &str = "CASE WHEN created_at+?2<=?3 THEN ?3 WHEN ?4=0 THEN created_at+?2 ELSE ?3+((created_at+?2-?3+?4-1)/?4)*?4 END";
    let first = prefs.digest_due_at(agent, now, Timestamp(i64::MIN));
    let period = i64::from(prefs.digest_secs).saturating_mul(1_000);
    let channels: Vec<(String, i64)> = {
        let mut statement = conn
            .prepare("SELECT id,COALESCE(json_extract(data,'$.quiet_secs'),0) FROM delivery_channels WHERE agent=?")
            .map_err(db::error)?;
        let rows = statement
            .query_map([agent.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db::error)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(db::error)?
    };
    let mut update = conn
        .prepare(&format!("UPDATE deliveries INDEXED BY deliveries_live_head_lane SET next_at={DUE} WHERE channel_id=?1 AND lane='digest' AND state IN ('pending','retrying','in_flight') AND state='pending' AND batch_key IS NULL AND {DUE}<next_at"))
        .map_err(db::error)?;
    for (channel, quiet_secs) in channels {
        update
            .execute(params![
                channel,
                quiet_secs.saturating_mul(1_000),
                first.0,
                period
            ])
            .map_err(db::error)?;
    }
    Ok(())
}
pub(crate) fn renew(m: &mut Mutation<'_>, batch: &DeliveryBatch) -> Result<bool> {
    if !current(m.conn, batch)? {
        return Ok(false);
    }
    // A batch claimed before its channel degraded (in the other lane) does
    // not start: it goes back to retrying with its frozen key, members and
    // failing budget, as a reclaimed lease does, and runs after the recovery.
    // The renew closes its interval and charges nothing, as a wait does: the
    // degraded wait does not count toward the retry budget, also when the
    // renew runs late. The next claim opens a new interval.
    let degraded: bool = m
        .conn
        .query_row(
            "SELECT state='degraded' FROM delivery_channels WHERE id=?",
            [&batch.channel.id],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    if degraded {
        m.conn
            .execute(
                "UPDATE deliveries SET state='retrying',next_at=?1,started_at=NULL,interval_at=NULL WHERE batch_key=?2 AND channel_id=?3 AND attempt=?4 AND state='in_flight'",
                params![m.ctx.now.0, batch.key, batch.channel.id, batch.attempt],
            )
            .map_err(db::error)?;
        return Ok(false);
    }
    m.conn
        .execute(
            "UPDATE deliveries SET started_at=? WHERE batch_key=? AND channel_id=? AND attempt=? AND state='in_flight'",
            params![m.ctx.now.0, batch.key, batch.channel.id, batch.attempt],
        )
        .map_err(db::error)?;
    Ok(true)
}
pub(crate) fn current(conn: &Connection, batch: &DeliveryBatch) -> Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM deliveries d JOIN delivery_channels c ON c.id=d.channel_id JOIN agents a ON a.id=c.agent JOIN messages m ON m.id=d.message_id WHERE d.batch_key=? AND d.channel_id=? AND d.attempt=? AND d.state='in_flight' AND d.started_at IS NOT NULL AND c.active=1 AND a.state='active' AND m.read_at IS NULL)",params![batch.key,batch.channel.id,batch.attempt],|r|r.get(0)).map_err(db::error)
}
pub(crate) fn finish(
    m: &mut Mutation<'_>,
    batch: &DeliveryBatch,
    outcome: DeliveryOutcome,
    failure: Option<DeliveryFailure>,
) -> Result<()> {
    if !current(m.conn, batch)? {
        return Ok(());
    }
    let (failing_ms, interval_at, waits, degraded_at): (u64, Option<i64>, u64, i64) = m
        .conn
        .query_row(
            "SELECT failing_ms,interval_at,waits,next_at FROM deliveries WHERE batch_key=? AND channel_id=? AND state='in_flight' AND attempt=? ORDER BY seq LIMIT 1",
            params![batch.key, batch.channel.id, batch.attempt],
            |row| {
                Ok((
                    db::unsigned(row, 0)?,
                    row.get(1)?,
                    db::unsigned(row, 2)?,
                    row.get(3)?,
                ))
            },
        )
        .optional()
        .map_err(db::error)?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no rows".into()))?;
    let started_at: i64 = m
        .conn
        .query_row(
            "SELECT started_at FROM deliveries WHERE batch_key=? AND channel_id=? AND state='in_flight' AND attempt=? ORDER BY seq LIMIT 1",
            params![batch.key, batch.channel.id, batch.attempt],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(db::error)?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no start time".into()))?;
    let (dead, degraded): (u32, bool) = m
        .conn
        .query_row(
            "SELECT consecutive_dead,state='degraded' FROM delivery_channels WHERE id=?",
            [&batch.channel.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db::error)?;
    // A result recorded during the degrade charges the interval up to the
    // degrade at most (the degrade kept its time in `next_at`), whatever
    // order the daemon runs it in.
    let interval_end = if degraded {
        m.ctx.now.0.min(degraded_at)
    } else {
        m.ctx.now.0
    };
    let interval_start = interval_at.unwrap_or(started_at);
    let interval_ms =
        u64::try_from(interval_end.saturating_sub(interval_start).max(0)).map_err(db::invalid)?;
    let (outcome, failing_ms, waits) = match outcome {
        DeliveryOutcome::Retry { next_at } => {
            let failing_ms = failing_ms.saturating_add(interval_ms);
            let failing_limit = u64::try_from(BATCH_FAILING_LIMIT_MS).map_err(db::invalid)?;
            if failing_ms >= failing_limit {
                (DeliveryOutcome::Dead, failing_ms, waits)
            } else {
                let remaining = i64::try_from(failing_limit - failing_ms).map_err(db::invalid)?;
                let latest = m.ctx.now.0.saturating_add(remaining);
                (
                    DeliveryOutcome::Retry {
                        next_at: Timestamp(next_at.0.min(latest)),
                    },
                    failing_ms,
                    waits,
                )
            }
        }
        DeliveryOutcome::Wait { next_at } => {
            let latest = m.ctx.now.0.saturating_add(WAIT_BACKOFF_CAP_MS);
            (
                DeliveryOutcome::Wait {
                    next_at: Timestamp(next_at.0.min(latest)),
                },
                failing_ms,
                waits.saturating_add(1),
            )
        }
        DeliveryOutcome::Delivered | DeliveryOutcome::Dead => (outcome, failing_ms, waits),
    };
    let (state, next) = match outcome {
        DeliveryOutcome::Delivered => ("delivered", m.ctx.now),
        DeliveryOutcome::Retry { next_at } | DeliveryOutcome::Wait { next_at } => {
            ("retrying", next_at)
        }
        DeliveryOutcome::Dead => ("dead", m.ctx.now),
    };
    // A batch that goes back to retrying during the degrade closes its
    // interval, as a degraded renew does; the next claim opens a new one.
    let interval_at = (!(degraded && state == "retrying")).then_some(m.ctx.now.0);
    m.conn.execute("UPDATE deliveries SET state=?,next_at=?,finished_at=?,started_at=NULL,failing_ms=?,interval_at=?,waits=? WHERE batch_key=? AND channel_id=? AND state='in_flight' AND attempt=?",params![state,next.0,if state=="retrying"{None}else{Some(m.ctx.now.0)},db::integer(failing_ms)?,interval_at,db::integer(waits)?,batch.key,batch.channel.id,batch.attempt]).map_err(db::error)?;
    // The process may have run: tell the agent in this transaction that a
    // later attempt can deliver the same messages again.
    if !matches!(outcome, DeliveryOutcome::Delivered)
        && failure.as_ref().is_some_and(|failure| {
            failure.reason == board_core::DeliveryFailureReason::MaybeStarted
        })
    {
        crate::inbox::emit(
            m,
            batch.agent.id,
            InboxEventBody::DeliveryMaybeStarted {
                channel: batch.channel.id.clone(),
                batch: batch.key.clone(),
                attempt: batch.attempt,
                message_ids: batch.payload.message_ids.clone(),
            },
        )?;
    }
    let error = failure.map_or(LastError::Keep, LastError::Set);
    // A degraded channel claims no batch, so a batch that finishes while the
    // channel is degraded was claimed before the degrade (in the other
    // lane). Only a probe or the local administrator clears a degrade, so
    // its success or retry keeps the channel degraded.
    match outcome {
        DeliveryOutcome::Delivered | DeliveryOutcome::Retry { .. } if degraded => {
            let last =
                matches!(outcome, DeliveryOutcome::Delivered).then_some(DeliveryResult::Delivered);
            set_health(
                m,
                &batch.channel.id,
                DeliveryChannelState::Degraded,
                dead,
                error,
                last,
            )?;
        }
        DeliveryOutcome::Delivered => {
            set_health(
                m,
                &batch.channel.id,
                DeliveryChannelState::Ok,
                0,
                LastError::Clear,
                Some(DeliveryResult::Delivered),
            )?;
        }
        DeliveryOutcome::Retry { .. } => {
            set_health(
                m,
                &batch.channel.id,
                DeliveryChannelState::Retrying,
                dead,
                error,
                None,
            )?;
        }
        DeliveryOutcome::Wait { .. } => {}
        DeliveryOutcome::Dead => {
            // fleet refusing boardd as a caller is fixed only by the operator:
            // degrade at once, so the escalation agent is told and recovery
            // re-arms every unread notice of this batch.
            let refused = matches!(
                &error,
                LastError::Set(failure)
                    if failure.reason == board_core::DeliveryFailureReason::UnauthorizedCaller
            );
            let dead = if refused {
                dead.saturating_add(1).max(3)
            } else {
                dead.saturating_add(1)
            };
            set_health(
                m,
                &batch.channel.id,
                if degraded || dead >= 3 {
                    DeliveryChannelState::Degraded
                } else {
                    DeliveryChannelState::Retrying
                },
                dead,
                error,
                Some(DeliveryResult::Failed),
            )?;
            crate::inbox::emit(
                m,
                batch.agent.id,
                InboxEventBody::DeliveryFailed {
                    channel: batch.channel.id.clone(),
                    batch: batch.key.clone(),
                    message_ids: batch.payload.message_ids.clone(),
                },
            )?;
        }
    }
    Ok(())
}
pub(crate) fn next_due(conn: &Connection, excluded: &str) -> Result<Option<Timestamp>> {
    let sql = format!("SELECT MIN(d.next_at) {DUE_HEADS}");
    conn.query_row(&sql, [excluded], |r| r.get::<_, Option<i64>>(0))
        .map(|v| v.map(Timestamp))
        .map_err(db::error)
}
/// The lease of a row has run out: it has no start time, or its start time
/// plus the timeout of its channel (60 s without one) plus 60 s is past.
const EXPIRED_LEASE: &str = "(d.started_at IS NULL OR d.started_at + (COALESCE(CASE WHEN json_valid(c.data) THEN json_extract(c.data,'$.timeout_secs') END,60)+60)*1000 < ?1)";

pub(crate) fn maintain(m: &mut Mutation<'_>) -> Result<()> {
    cancel_stale(m.conn, m.ctx.now, "[]")?;
    // Attempt timeout is stored in the frozen registration. Fleet has 60s.
    let expired = {
        let mut statement = m
            .conn
            .prepare(&format!(
                "SELECT d.batch_data,d.attempt,d.channel_id,d.batch_key,c.agent FROM deliveries d
                 LEFT JOIN delivery_channels c ON c.id=d.channel_id
                 WHERE d.state='in_flight' AND d.batch_data IS NOT NULL
                   AND {EXPIRED_LEASE}
                 ORDER BY d.seq"
            ))
            .map_err(db::error)?;
        let mut rows = statement.query([m.ctx.now.0]).map_err(db::error)?;
        let mut found = Vec::new();
        while let Some(row) = rows.next().map_err(db::error)? {
            found.push(expired_row(row));
        }
        found
    };
    // An in-flight batch with no stored record on any row cannot be read:
    // count it, once for each batch.
    let recordless: u32 = m
        .conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM deliveries d LEFT JOIN delivery_channels c ON c.id=d.channel_id WHERE d.state='in_flight' AND d.batch_key IS NOT NULL GROUP BY d.channel_id,d.batch_key HAVING SUM(d.batch_data IS NOT NULL)=0 AND SUM({EXPIRED_LEASE})>0)"
            ),
            [m.ctx.now.0],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    let (mut unreadable, mut unwritable) = (recordless, 0_u32);
    for row in expired {
        let failure = match row {
            Some(row) => reclaim_row(m, &row)?,
            None => Some(RowFailure::Decode),
        };
        match failure {
            None => {}
            Some(RowFailure::Decode) => unreadable += 1,
            Some(RowFailure::Store) => unwritable += 1,
        }
    }
    if unreadable + unwritable > 0 {
        tracing::warn!(unreadable, unwritable, "delivery.maintain.rows_skipped");
    }
    let deliveries = m.conn.execute("DELETE FROM deliveries WHERE (state IN ('delivered','cancelled') AND finished_at<?) OR (state='dead' AND finished_at<?)",params![m.ctx.now.0.saturating_sub(86_400_000),m.ctx.now.0.saturating_sub(7*86_400_000)]).map_err(db::error)?;
    let channels = m.conn.execute("DELETE FROM delivery_channels WHERE active=0 AND NOT EXISTS(SELECT 1 FROM deliveries d WHERE d.channel_id=delivery_channels.id)",[]).map_err(db::error)?;
    m.truncate_wal |= deliveries > 0 || channels > 0;
    Ok(())
}
/// One expired row as its relational columns say it is: its channel, its
/// batch key and the owner of its channel. The stored batch record gives the
/// payload and nothing else.
struct Expired {
    channel: String,
    key: String,
    agent: String,
    attempt: u32,
    data: String,
}

/// Reads one expired row. `None`: a column has another type than the schema
/// says, a number is out of range, or a text is not valid UTF-8.
fn expired_row(row: &rusqlite::Row<'_>) -> Option<Expired> {
    let (
        ValueRef::Text(data),
        ValueRef::Integer(attempt),
        ValueRef::Text(channel),
        ValueRef::Text(key),
        ValueRef::Text(agent),
    ) = (
        row.get_ref(0).ok()?,
        row.get_ref(1).ok()?,
        row.get_ref(2).ok()?,
        row.get_ref(3).ok()?,
        row.get_ref(4).ok()?,
    )
    else {
        return None;
    };
    let attempt = u32::try_from(attempt).ok()?;
    let data = std::str::from_utf8(data).ok()?;
    let channel = std::str::from_utf8(channel).ok()?;
    let key = std::str::from_utf8(key).ok()?;
    let agent = std::str::from_utf8(agent).ok()?;
    Some(Expired {
        channel: channel.to_owned(),
        key: key.to_owned(),
        agent: agent.to_owned(),
        attempt,
        data: data.to_owned(),
    })
}

/// Whether the batch record and the channel record name the row's own
/// channel, batch, attempt and owner, and the payload names the owner as its
/// recipient. The check of the agent record is in `health_records`; the check
/// that every in-flight member of the batch has this attempt is in
/// `reclaim_in_savepoint`.
fn names_the_row(expired: &Expired, batch: &DeliveryBatch, channel: &DeliveryChannel) -> bool {
    batch_names_the_row(
        batch,
        &expired.channel,
        &expired.key,
        expired.attempt,
        &expired.agent,
    ) && channel.id == expired.channel
}

/// Whether a stored batch names the channel, key, attempt and owner of its
/// row, and its payload names the owner as its recipient.
fn batch_names_the_row(
    batch: &DeliveryBatch,
    channel: &str,
    key: &str,
    attempt: u32,
    owner: &str,
) -> bool {
    batch.channel.id == channel
        && batch.key == key
        && batch.attempt == attempt
        && batch.agent.id.to_string() == owner
        && batch.payload.agent.id.to_string() == owner
}

/// Why one expired row was skipped; the row's text is never logged.
enum RowFailure {
    /// A record of the row cannot be read.
    Decode,
    /// A statement or event write for the row failed.
    Store,
}

impl From<StoreError> for RowFailure {
    fn from(_: StoreError) -> Self {
        Self::Store
    }
}

/// Reclaims one expired in-flight row in a savepoint of its own. `Ok(Some)`:
/// the row is skipped and nothing of it stays (no state change, no event, no
/// channel error). `Err`: the savepoint itself failed, so the pass fails.
fn reclaim_row(m: &mut Mutation<'_>, expired: &Expired) -> Result<Option<RowFailure>> {
    let Ok(batch) = db::decode::<DeliveryBatch>(&expired.data) else {
        return Ok(Some(RowFailure::Decode));
    };
    let lengths = (
        m.events.len(),
        m.inbox_events.len(),
        m.mention_notices.len(),
    );
    m.conn
        .execute_batch("SAVEPOINT maint_row")
        .map_err(db::error)?;
    match reclaim_in_savepoint(m, expired, batch) {
        Ok(()) => {
            m.conn
                .execute_batch("RELEASE maint_row")
                .map_err(db::error)?;
            Ok(None)
        }
        Err(failure) => {
            m.conn
                .execute_batch("ROLLBACK TO maint_row; RELEASE maint_row")
                .map_err(db::error)?;
            m.events.truncate(lengths.0);
            m.inbox_events.truncate(lengths.1);
            m.mention_notices.truncate(lengths.2);
            Ok(Some(failure))
        }
    }
}

fn reclaim_in_savepoint(
    m: &mut Mutation<'_>,
    expired: &Expired,
    batch: DeliveryBatch,
) -> std::result::Result<(), RowFailure> {
    let found = m
        .conn
        .query_row(
            "SELECT c.data,c.consecutive_dead FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.id=? AND c.active=1 AND a.state='active'",
            [&expired.channel],
            |row| Ok((row.get::<_, String>(0).ok(), row.get::<_, u32>(1).ok())),
        )
        .optional()
        .map_err(db::error)?;
    let Some((Some(record), Some(dead))) = found else {
        return Err(RowFailure::Decode);
    };
    let channel: DeliveryChannel = db::decode(&record).map_err(|_| RowFailure::Decode)?;
    if !names_the_row(expired, &batch, &channel) {
        return Err(RowFailure::Decode);
    }
    health_records(m.conn, &expired.channel).map_err(|_| RowFailure::Decode)?;
    let mixed: bool = m
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM deliveries WHERE batch_key=? AND channel_id=? AND state='in_flight' AND attempt<>?)",
            params![expired.key, expired.channel, expired.attempt],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    if mixed {
        return Err(RowFailure::Decode);
    }
    let changed = m
        .conn
        .execute(
            "UPDATE deliveries SET state='retrying',next_at=?,started_at=NULL WHERE batch_key=? AND channel_id=? AND state='in_flight'",
            params![m.ctx.now.0, expired.key, expired.channel],
        )
        .map_err(db::error)?;
    if changed == 0 {
        return Err(RowFailure::Decode);
    }
    let owner = expired
        .agent
        .parse::<AgentId>()
        .map_err(|_| RowFailure::Decode)?;
    crate::inbox::emit(
        m,
        owner,
        InboxEventBody::DeliveryMaybeStarted {
            channel: expired.channel.clone(),
            batch: expired.key.clone(),
            attempt: expired.attempt,
            message_ids: batch.payload.message_ids,
        },
    )?;
    set_health(
        m,
        &expired.channel,
        channel.state,
        dead,
        LastError::Set(DeliveryFailure::new(
            DeliveryFailureReason::MaybeStarted,
            m.ctx.now,
        )),
        None,
    )?;
    Ok(())
}

pub(crate) fn probe_success(m: &mut Mutation<'_>, agent: AgentId, id: &str) -> Result<()> {
    let owns:bool=m.conn.query_row("SELECT EXISTS(SELECT 1 FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.id=? AND c.agent=? AND c.active=1 AND a.state='active')",params![id,agent.to_string()],|r|r.get(0)).map_err(db::error)?;
    if !owns {
        return Err(StoreError::NotFound {
            what: "delivery channel",
        });
    }
    set_health(m, id, DeliveryChannelState::Ok, 0, LastError::Clear, None)
}
pub(crate) fn probe_failed(
    m: &mut Mutation<'_>,
    agent: AgentId,
    id: &str,
    failure: DeliveryFailure,
) -> Result<()> {
    let dead: Option<u32> = m
        .conn
        .query_row(
            "SELECT c.consecutive_dead FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.id=? AND c.agent=? AND c.active=1 AND a.state='active'",
            params![id, agent.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    let Some(dead) = dead else {
        return Err(StoreError::NotFound {
            what: "delivery channel",
        });
    };
    // Health stays as it is: only the reason is recorded.
    let state = channel(m.conn, id)?.state;
    set_health(m, id, state, dead, LastError::Set(failure), None)
}
fn valid_hook_session(session: &str) -> Result<()> {
    if session.is_empty() || session.len() > 256 || session.chars().any(char::is_control) {
        return Err(StoreError::Invalid("invalid hook session".into()));
    }
    Ok(())
}

pub(crate) fn hook(
    conn: &Connection,
    agent: AgentId,
    session: &str,
    limit: u32,
) -> Result<HookMessages> {
    valid_hook_session(session)?;
    if !(1..=20).contains(&limit) {
        return Err(StoreError::Invalid("hook limit must be 1-20".into()));
    }
    let cursor: u64 = conn
        .query_row(
            "SELECT seq FROM hook_cursors WHERE agent=? AND session=?",
            params![agent.to_string(), session],
            |r| db::unsigned(r, 0),
        )
        .optional()
        .map_err(db::error)?
        .unwrap_or(0);
    let mut statement=conn.prepare("SELECT data,inbox_seq FROM messages WHERE recipient=? AND read_at IS NULL AND inbox_seq>? ORDER BY inbox_seq LIMIT ?").map_err(db::error)?;
    let rows = statement
        .query_map(
            params![agent.to_string(), db::integer(cursor)?, limit],
            |r| Ok((r.get::<_, String>(0)?, db::unsigned(r, 1)?)),
        )
        .map_err(db::error)?;
    let mut messages = Vec::new();
    let mut through = Seq(cursor);
    for row in rows {
        let (data, seq) = row.map_err(db::error)?;
        messages.push(db::decode(&data)?);
        through = Seq(seq);
    }
    Ok(HookMessages { messages, through })
}
pub(crate) fn ack(m: &mut Mutation<'_>, session: String, through: Seq) -> Result<Seq> {
    valid_hook_session(&session)?;
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let old: u64 = m
        .conn
        .query_row(
            "SELECT seq FROM hook_cursors WHERE agent=? AND session=?",
            params![agent.to_string(), session],
            |r| db::unsigned(r, 0),
        )
        .optional()
        .map_err(db::error)?
        .unwrap_or(0);
    if through.0 <= old {
        return Ok(Seq(old));
    }
    // Never accept a future position: that could hide messages not yet written.
    let head = crate::inbox::head(m.conn, db::store_id(m.conn)?, agent)?;
    if through > head.seq {
        return Err(StoreError::Invalid(
            "hook cursor is ahead of the inbox".into(),
        ));
    }
    m.conn.execute("INSERT INTO hook_cursors(agent,session,seq) VALUES(?,?,?) ON CONFLICT(agent,session) DO UPDATE SET seq=MAX(seq,excluded.seq)",params![agent.to_string(),session,db::integer(through.0)?]).map_err(db::error)?;
    crate::inbox::emit(
        m,
        agent,
        InboxEventBody::HookAcknowledged { session, through },
    )?;
    Ok(through)
}
