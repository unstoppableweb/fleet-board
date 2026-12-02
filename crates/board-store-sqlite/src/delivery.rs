//! Transactional delivery outbox. No outbound I/O runs on this writer.
use crate::{
    Result,
    db::{self, Mutation},
};
use board_core::{
    Agent, AgentId, AgentName, AgentRef, DeliveryChannel, DeliveryChannelRegistration,
    DeliveryChannelState, DeliveryFailure, DeliveryFailureReason, DeliveryPayload, DeliveryResult,
    EventBody, InboxEventBody, ItemChange, LastDelivery, Message, MessageBody, MessageId,
    MessageKind, MessageRef, MessageSubject, Seq, Timestamp, Topic,
};
use board_store::{
    BATCH_FAILING_LIMIT_MS, CHANNEL_PROBE_INTERVAL_MS, DeliveryBatch, DeliveryOutcome,
    HookMessages, StoreError, WAIT_BACKOFF_CAP_MS,
};
use rusqlite::{Connection, OptionalExtension, params};

const ACTIVE: &str = "('pending','retrying','in_flight')";
/// A row whose batch was cancelled while in flight (a repoint, a read or a
/// channel change took it) and whose attempt has not finished: the cancel
/// keeps `started_at`, and only the attempt's finish, its failed renewal or
/// the maintenance backstop clears it (index `deliveries_detached`).
const DETACHED: &str = "deliveries.state='cancelled' AND deliveries.started_at IS NOT NULL";
/// A detached row that may go out again: its message is unread, the channel
/// has no cut for it, and the channel and its agent are active.
const REARMABLE: &str = "EXISTS(SELECT 1 FROM messages m WHERE m.id=deliveries.message_id AND m.read_at IS NULL) AND NOT EXISTS(SELECT 1 FROM delivery_cuts k WHERE k.channel_id=deliveries.channel_id AND k.message_id=deliveries.message_id) AND EXISTS(SELECT 1 FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.id=deliveries.channel_id AND c.active=1 AND a.state='active')";
/// Re-arms a row in place as `rearm_unread` does (`?1` is now), with the
/// channel's quiet window.
const REARM: &str = "state='pending',created_at=?1,next_at=?1+COALESCE((SELECT json_extract(c.data,'$.quiet_secs') FROM delivery_channels c WHERE c.id=deliveries.channel_id),0)*1000,batch_key=NULL,batch_data=NULL,attempt=0,started_at=NULL,finished_at=NULL,failing_ms=0,interval_at=NULL,waits=0";
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProbeClaim {
    pub(crate) agent: AgentRef,
    pub(crate) channel: DeliveryChannel,
    pub(crate) session: String,
}
// Visit one indexed live head per channel, rather than scanning every queued
// message. A future retry or an in-flight head blocks later arrivals, and so
// does a detached row that will go out again (`DETACHED` and `REARMABLE`):
// the end of its attempt re-arms it in place, before the newer rows. `?1`
// is the exclusion snapshot as a JSON array of channel ids: a channel the
// worker cannot admit has no due head either. Both conditions apply.
const DUE_HEADS: &str = "FROM delivery_channels c JOIN agents a ON a.id=c.agent JOIN deliveries d ON d.seq=(SELECT seq FROM deliveries head WHERE head.channel_id=c.id AND head.state IN ('pending','retrying','in_flight') ORDER BY head.seq LIMIT 1) WHERE c.active=1 AND c.state!='degraded' AND a.state='active' AND d.state IN ('pending','retrying') AND NOT EXISTS(SELECT 1 FROM deliveries INDEXED BY deliveries_detached WHERE deliveries.state='cancelled' AND deliveries.started_at IS NOT NULL AND deliveries.channel_id=c.id AND EXISTS(SELECT 1 FROM messages m WHERE m.id=deliveries.message_id AND m.read_at IS NULL) AND NOT EXISTS(SELECT 1 FROM delivery_cuts k WHERE k.channel_id=deliveries.channel_id AND k.message_id=deliveries.message_id)) AND c.id NOT IN (SELECT value FROM json_each(?1))";

/// Start-up recovery, fail closed (§8.5 "Restarts"): an attempt that was
/// in flight when the daemon stopped with no drain can have sent part of
/// its payload, so each one is cut ([`cut_started`]), in one transaction.
pub(crate) fn recover(conn: &Connection, now: Timestamp) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(db::error)?;
    let ctx = board_store::WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now,
        idempotency: None,
        surface: None,
    };
    let mut m = Mutation {
        conn,
        ctx: &ctx,
        events: Vec::new(),
        inbox_events: Vec::new(),
        mention_notices: Vec::new(),
        replayed: false,
        checkpoint: false,
        cut: false,
    };
    match cut_started(&mut m, None) {
        Ok(()) => conn.execute_batch("COMMIT").map_err(db::error),
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// A started attempt is past its timeout (stored in the frozen registration;
/// fleet has 60 s) plus one minute at time `?1`.
const EXPIRED: &str = "deliveries.started_at + (COALESCE((SELECT json_extract(c.data,'$.timeout_secs') FROM delivery_channels c WHERE c.id=deliveries.channel_id),60)+60)*1000 < ?1";

/// Fail closed (§8.5 "Cut attempts"): cuts each started attempt that no
/// worker will finish (all of them at a start-up, or those past the attempt
/// timeout plus one minute, `expired_before`), instead of sending it again.
/// For each such batch: its in-flight rows are dead, its detached rows lose
/// their `started_at`, each still unread message of its frozen payload gets
/// a cut on the channel, live copies of a cut message stop, and one
/// `delivery_failed` names the new cuts. The channel's health stays, as for
/// a late cut. A batch with no frozen payload left, or one that cannot be
/// decoded, is marked dead with no cut: nothing sends it again either, and
/// the start-up and the maintenance pass do not fail on it.
fn cut_started(m: &mut Mutation<'_>, expired_before: Option<i64>) -> Result<()> {
    let keys: Vec<String> = {
        // A batch in flight, or rows a repoint detached from a running
        // attempt whose message would otherwise go out again.
        let mut statement = m
            .conn
            .prepare(&format!(
                "SELECT DISTINCT batch_key FROM deliveries WHERE batch_key IS NOT NULL AND (state='in_flight' OR ({DETACHED} AND {REARMABLE})) AND (?1 IS NULL OR {EXPIRED})"
            ))
            .map_err(db::error)?;
        let rows = statement
            .query_map([expired_before], |row| row.get(0))
            .map_err(db::error)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(db::error)?
    };
    for key in keys {
        let dead = m
            .conn
            .execute(
                "UPDATE deliveries SET state='dead',finished_at=?1,started_at=NULL WHERE batch_key=?2 AND state IN ('retrying','in_flight')",
                params![m.ctx.now.0, key],
            )
            .map_err(db::error)?;
        let detached = m
            .conn
            .execute(
                &format!("UPDATE deliveries SET started_at=NULL WHERE batch_key=?2 AND {DETACHED}"),
                params![m.ctx.now.0, key],
            )
            .map_err(db::error)?;
        let data: Option<String> = m
            .conn
            .query_row(
                "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
                [&key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?;
        let Some(batch) = data.and_then(|data| db::decode::<DeliveryBatch>(&data).ok()) else {
            m.cut |= dead > 0 || detached > 0;
            continue;
        };
        let (message_ids, changed) = record_cuts(m, &batch)?;
        m.cut |= dead > 0 || detached > 0 || changed;
        if !message_ids.is_empty() {
            crate::inbox::emit(
                m,
                batch.agent.id,
                InboxEventBody::DeliveryFailed {
                    channel: batch.channel.id.clone(),
                    batch: batch.key.clone(),
                    message_ids,
                },
            )?;
        }
    }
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
pub(crate) fn enqueue(m: &Mutation<'_>, message: &Message) -> Result<()> {
    // Shadow mode: the classification is logged and
    // stored, and every row still goes into the channel's one lane. Only
    // enum names are logged: no text, no ids.
    tracing::debug!(
        topic = message.topic.map_or("direct", Topic::as_str),
        role = message
            .role
            .map_or("unknown", board_core::RecipientRole::as_str),
        urgency = message
            .urgency
            .map_or("unknown", board_core::Urgency::as_str),
        "delivery.classified"
    );
    m.conn.execute("INSERT INTO deliveries(channel_id,message_id,created_at,next_at) SELECT c.id,?,?,? FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.agent=? AND c.active=1 AND a.state='active'",params![message.id.to_string(),m.ctx.now.0,m.ctx.now.0,message.recipient.to_string()]).map_err(db::error)?;
    // A quiet channel holds each new row until `quiet_secs` after it was
    // created. Only a channel's head decides when its next batch is frozen
    // (and that freezes every row behind it), so the batch is due a fixed
    // window after its first message: later arrivals join it without
    // extending it, a steady stream is still delivered once per window, and
    // when the head is read and cancelled the next row keeps its own window
    // instead of becoming due at once. The registration count is bounded and
    // the new row is found by its channel and message.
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
        let due = m
            .ctx
            .now
            .0
            .saturating_add(i64::from(quiet_secs).saturating_mul(1_000));
        m.conn
            .execute(
                "UPDATE deliveries SET next_at=? WHERE channel_id=? AND message_id=? AND state='pending'",
                params![due, channel, message.id.to_string()],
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

fn event_transition(conn: &Connection, seq: Seq) -> Result<Option<(String, String)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT kind,data FROM events WHERE seq=?",
            [db::integer(seq.0)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db::error)?;
    let Some((kind, data)) = row else {
        return Ok(None);
    };
    let Some(body) = EventBody::decode(&kind, db::decode(&data)?).map_err(db::json_error)? else {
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

fn enrich_payload(conn: &Connection, payload: &mut DeliveryPayload) -> Result<()> {
    for message in &mut payload.messages {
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
                message.item_title = Some(title);
            }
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
const MAX_BATCH: usize = 100;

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
fn channel(conn: &Connection, id: &str) -> Result<DeliveryChannel> {
    type ChannelRow = (String, Option<i64>, Option<String>, Option<String>);
    let row: Option<ChannelRow> = conn
        .query_row(
            "SELECT data,next_probe_at,pending_session,repoint_refused FROM delivery_channels WHERE id=? AND active=1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(db::error)?;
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
    let mut channel = channel(m.conn, id)?;
    let old = channel.state;
    channel.state = state;
    let agent: String = m
        .conn
        .query_row(
            "SELECT agent FROM delivery_channels WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    let mut agent: Agent = db::one(m.conn, "agents", agent.parse::<AgentId>()?, "agent")?;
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
        let rearmed = rearm_unread(m, &agent, &channel)?;
        notify_recovered(m, &agent, &channel, rearmed)?;
    } else if old != DeliveryChannelState::Degraded && state == DeliveryChannelState::Degraded {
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
        // Skipped: a message with a live row, a row whose cancelled attempt
        // is still in flight (its finish re-arms it, unless the attempt was
        // cut) and a message with a cut on this channel (no second prompt).
        let mut statement = m.conn.prepare("SELECT m.id FROM messages m WHERE m.recipient=?1 AND m.read_at IS NULL AND NOT EXISTS(SELECT 1 FROM deliveries d WHERE d.channel_id=?2 AND d.message_id=m.id AND (d.state IN ('pending','retrying','in_flight') OR (d.state='cancelled' AND d.started_at IS NOT NULL))) AND NOT EXISTS(SELECT 1 FROM delivery_cuts k WHERE k.channel_id=?2 AND k.message_id=m.id) ORDER BY m.seq").map_err(db::error)?;
        let rows = statement
            .query_map(params![owner.id.to_string(), channel.id], |row| row.get(0))
            .map_err(db::error)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(db::error)?
    };
    let quiet_ms = i64::from(channel.registration.quiet_secs()).saturating_mul(1_000);
    let next_at = m.ctx.now.0.saturating_add(quiet_ms);
    for message_id in &message_ids {
        m.conn.execute("INSERT INTO deliveries(channel_id,message_id,state,created_at,next_at,batch_key,batch_data,attempt,started_at,finished_at,failing_ms,interval_at,waits) VALUES(?,?,'pending',?,?,NULL,NULL,0,NULL,NULL,0,NULL,0) ON CONFLICT(channel_id,message_id) DO UPDATE SET state='pending',created_at=excluded.created_at,next_at=excluded.next_at,batch_key=NULL,batch_data=NULL,attempt=0,started_at=NULL,finished_at=NULL,failing_ms=0,interval_at=NULL,waits=0 WHERE deliveries.state NOT IN ('pending','retrying','in_flight')",params![channel.id,message_id,m.ctx.now.0,next_at]).map_err(db::error)?;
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

pub(crate) fn claim_probes(
    m: &mut Mutation<'_>,
    agent: Option<AgentId>,
    limit: u32,
) -> Result<Vec<ProbeClaim>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let agent_id = agent.map(|id| id.to_string());
    let candidates: Vec<(String, String)> = {
        let mut statement = m.conn.prepare("SELECT c.id,c.agent FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE c.active=1 AND c.state='degraded' AND a.state='active' AND (? IS NULL OR c.agent=?) AND (? IS NOT NULL OR c.next_probe_at IS NULL OR c.next_probe_at<=?) ORDER BY c.next_probe_at,c.id LIMIT ?").map_err(db::error)?;
        let rows = statement
            .query_map(
                params![agent_id, agent_id, agent_id, m.ctx.now.0, limit],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db::error)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(db::error)?
    };
    let mut probes = Vec::with_capacity(candidates.len());
    for (id, agent) in candidates {
        let agent_id: AgentId = agent.parse()?;
        let mut owner: Agent = db::one(m.conn, "agents", agent_id, "agent")?;
        let mut channel = channel(m.conn, &id)?;
        channel.next_probe_at = Some(Timestamp(
            m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS),
        ));
        m.conn
            .execute(
                "UPDATE delivery_channels SET next_probe_at=?,data=? WHERE id=? AND active=1 AND state='degraded'",
                params![
                    channel.next_probe_at.map(|at| at.0),
                    db::encode(&channel)?,
                    channel.id
                ],
            )
            .map_err(db::error)?;
        if let Some(current) = owner
            .delivery_channels
            .iter_mut()
            .find(|current| current.id == channel.id)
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
    Ok(probes)
}

pub(crate) fn claim(m: &mut Mutation<'_>, excluded: &str) -> Result<Option<DeliveryBatch>> {
    // Stale cancellations normally happen at their originating mutation. This
    // also handles recovery from older binaries and incomplete legacy rows.
    let sql = format!(
        "SELECT d.channel_id,d.batch_key {DUE_HEADS} AND d.next_at<=?2 ORDER BY d.seq LIMIT 1"
    );
    let candidate: Option<(String, Option<String>)> = m
        .conn
        .query_row(&sql, params![excluded, m.ctx.now.0], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(db::error)?;
    let Some((id, key)) = candidate else {
        return Ok(None);
    };
    let mut batch = if let Some(key) = key {
        let data: String = m
            .conn
            .query_row(
                "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
                [key],
                |r| r.get(0),
            )
            .map_err(db::error)?;
        db::decode::<DeliveryBatch>(&data)?
    } else {
        let channel = channel(m.conn, &id)?;
        let agent: String = m
            .conn
            .query_row(
                "SELECT agent FROM delivery_channels WHERE id=?",
                [&id],
                |r| r.get(0),
            )
            .map_err(db::error)?;
        let agent: Agent = db::one(m.conn, "agents", agent.parse::<AgentId>()?, "agent")?;
        // A batch freezes at most MAX_BATCH unread messages, oldest first, so
        // its payload and every per-batch query stay bounded; the rest wait
        // for the next batch, and `unread` still carries the full count.
        let messages: Vec<Message> = db::rows(
            m.conn,
            &format!(
                "SELECT m.data FROM deliveries d JOIN messages m ON m.id=d.message_id WHERE d.channel_id=? AND d.state='pending' AND m.read_at IS NULL ORDER BY d.seq LIMIT {MAX_BATCH}"
            ),
            vec![id.clone().into()],
        )?;
        if messages.is_empty() {
            cancel_stale(m.conn, m.ctx.now, excluded)?;
            return Ok(None);
        }
        let mut payload = DeliveryPayload::from_messages(
            AgentRef::from(&agent),
            &messages,
            crate::inbox::unread(m.conn, agent.id)?,
            channel.registration.content(),
        );
        enrich_payload(m.conn, &mut payload)?;
        payload.session = agent.harness_ref.clone().unwrap_or_default();
        let key = format!("batch_{}", MessageId::new());
        let last: i64 = m
            .conn
            .query_row(
                &format!("SELECT MAX(seq) FROM (SELECT d.seq FROM deliveries d JOIN messages m ON m.id=d.message_id WHERE d.channel_id=? AND d.state='pending' AND m.read_at IS NULL ORDER BY d.seq LIMIT {MAX_BATCH})"),
                [&id],
                |r| r.get(0),
            )
            .map_err(db::error)?;
        m.conn
            .execute(
                "UPDATE deliveries SET batch_key=? WHERE channel_id=? AND state='pending' AND seq<=?",
                params![key, id, last],
            )
            .map_err(db::error)?;
        DeliveryBatch {
            key,
            channel,
            agent: AgentRef::from(&agent),
            payload,
            attempt: 0,
            created_at: m.ctx.now,
            failing_ms: 0,
        }
    };
    batch.failing_ms = m
        .conn
        .query_row(
            "SELECT failing_ms FROM deliveries WHERE batch_key=? ORDER BY seq LIMIT 1",
            [&batch.key],
            |row| db::unsigned(row, 0),
        )
        .optional()
        .map_err(db::error)?
        .ok_or_else(|| StoreError::Internal("claimed delivery batch has no rows".into()))?;
    batch.attempt = batch
        .attempt
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("delivery attempt counter exhausted".into()))?;
    m.conn.execute("UPDATE deliveries SET state='in_flight',attempt=?,started_at=?,interval_at=COALESCE(interval_at,?) WHERE batch_key=? AND state IN ('pending','retrying')",params![batch.attempt,m.ctx.now.0,m.ctx.now.0,batch.key]).map_err(db::error)?;
    // Store the envelope exactly once, on the batch's first row. Duplicating it
    // on every member would turn a 10k-message batch into quadratic disk usage.
    m.conn.execute("UPDATE deliveries SET batch_data=? WHERE seq=(SELECT MIN(seq) FROM deliveries WHERE batch_key=?)",params![db::encode(&batch)?,batch.key]).map_err(db::error)?;
    Ok(Some(batch))
}
pub(crate) fn renew(m: &mut Mutation<'_>, batch: &DeliveryBatch) -> Result<bool> {
    if !current(m.conn, batch)? {
        // The worker sends nothing after a failed renewal: an attempt that a
        // repoint detached goes back to its channel at once.
        settle_detached(m, batch, true)?;
        return Ok(false);
    }
    m.conn
        .execute(
            "UPDATE deliveries SET started_at=? WHERE batch_key=? AND attempt=? AND state='in_flight'",
            params![m.ctx.now.0, batch.key, batch.attempt],
        )
        .map_err(db::error)?;
    Ok(true)
}
pub(crate) fn current(conn: &Connection, batch: &DeliveryBatch) -> Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM deliveries d JOIN delivery_channels c ON c.id=d.channel_id JOIN agents a ON a.id=c.agent JOIN messages m ON m.id=d.message_id WHERE d.batch_key=? AND d.attempt=? AND d.state='in_flight' AND c.active=1 AND a.state='active' AND m.read_at IS NULL)",params![batch.key,batch.attempt],|r|r.get(0)).map_err(db::error)
}
pub(crate) fn finish(
    m: &mut Mutation<'_>,
    batch: &DeliveryBatch,
    outcome: DeliveryOutcome,
    failure: Option<DeliveryFailure>,
) -> Result<()> {
    if !current(m.conn, batch)? {
        let cut = outcome == DeliveryOutcome::Cut;
        if cut {
            // The rows are no longer this attempt's, so the channel's health
            // stays; the cut still holds, and a retry of the same frozen
            // batch, a later attempt of it already in flight, or a re-armed
            // copy of its messages would send the prompt again. The cuts go
            // by the frozen ids and retire those copies (`record_cuts`), and
            // an attempt in flight stops at its next check: this write
            // raises the redaction generation (`Mutation::cut`).
            let dead = m
                .conn
                .execute(
                    "UPDATE deliveries SET state='dead',finished_at=?,started_at=NULL WHERE batch_key=? AND state IN ('retrying','in_flight')",
                    params![m.ctx.now.0, batch.key],
                )
                .map_err(db::error)?;
            // A replay of this finish changes nothing: no event, no rise.
            let (message_ids, changed) = record_cuts(m, batch)?;
            m.cut = dead > 0 || changed;
            if !message_ids.is_empty() {
                crate::inbox::emit(
                    m,
                    batch.agent.id,
                    InboxEventBody::DeliveryFailed {
                        channel: batch.channel.id.clone(),
                        batch: batch.key.clone(),
                        message_ids,
                    },
                )?;
            }
        }
        return settle_detached(m, batch, !cut);
    }
    let (failing_ms, interval_at, waits): (u64, Option<i64>, u64) = m
        .conn
        .query_row(
            "SELECT failing_ms,interval_at,waits FROM deliveries WHERE batch_key=? AND state='in_flight' AND attempt=? ORDER BY seq LIMIT 1",
            params![batch.key, batch.attempt],
            |row| Ok((db::unsigned(row, 0)?, row.get(1)?, db::unsigned(row, 2)?)),
        )
        .optional()
        .map_err(db::error)?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no rows".into()))?;
    let started_at: i64 = m
        .conn
        .query_row(
            "SELECT started_at FROM deliveries WHERE batch_key=? AND state='in_flight' AND attempt=? ORDER BY seq LIMIT 1",
            params![batch.key, batch.attempt],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    let interval_start = interval_at.unwrap_or(started_at);
    let interval_ms =
        u64::try_from(m.ctx.now.0.saturating_sub(interval_start).max(0)).map_err(db::invalid)?;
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
        DeliveryOutcome::Delivered | DeliveryOutcome::Dead | DeliveryOutcome::Cut => {
            (outcome, failing_ms, waits)
        }
    };
    let (state, next) = match outcome {
        DeliveryOutcome::Delivered => ("delivered", m.ctx.now),
        DeliveryOutcome::Retry { next_at } | DeliveryOutcome::Wait { next_at } => {
            ("retrying", next_at)
        }
        DeliveryOutcome::Dead | DeliveryOutcome::Cut => ("dead", m.ctx.now),
    };
    m.conn.execute("UPDATE deliveries SET state=?,next_at=?,finished_at=?,started_at=NULL,failing_ms=?,interval_at=?,waits=? WHERE batch_key=? AND state='in_flight' AND attempt=?",params![state,next.0,if state=="retrying"{None}else{Some(m.ctx.now.0)},db::integer(failing_ms)?,m.ctx.now.0,db::integer(waits)?,batch.key,batch.attempt]).map_err(db::error)?;
    if outcome == DeliveryOutcome::Cut {
        // In the transaction that writes `delivery_failed` below; the batch
        // went dead, so the write always changes state.
        record_cuts(m, batch)?;
        m.cut = true;
    }
    let dead: u32 = m
        .conn
        .query_row(
            "SELECT consecutive_dead FROM delivery_channels WHERE id=?",
            [&batch.channel.id],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    let error = failure.map_or(LastError::Keep, LastError::Set);
    match outcome {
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
        DeliveryOutcome::Dead | DeliveryOutcome::Cut => {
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
                if dead >= 3 {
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
/// Writes one `delivery_cuts` row on the batch's channel for each message of
/// its frozen payload that is still unread (a read message is never
/// re-armed, so it needs none) and returns the ids of the new cuts, and
/// whether the write changed any row. It goes by the frozen ids, not by the
/// batch's rows: a re-arm (the maintenance backstop, or the finish of an
/// attempt that a repoint detached) clears their `batch_key`, and a later
/// claim can hold them in another batch. An earlier cut of the same message
/// keeps its time. Then no live copy of a cut message on the channel goes out
/// ([`retire_cut_copies`]).
fn record_cuts(m: &Mutation<'_>, batch: &DeliveryBatch) -> Result<(Vec<MessageId>, bool)> {
    let mut ids = Vec::new();
    for &id in &batch.payload.message_ids {
        let unread: bool = m
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id=? AND read_at IS NULL)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(db::error)?;
        if unread
            && m.conn
                .execute(
                    "INSERT INTO delivery_cuts(channel_id,message_id,cut_at) VALUES(?,?,?) ON CONFLICT(channel_id,message_id) DO NOTHING",
                    params![batch.channel.id, id.to_string(), m.ctx.now.0],
                )
                .map_err(db::error)?
                > 0
        {
            ids.push(id);
        }
    }
    let retired = retire_cut_copies(m, batch)?;
    let changed = !ids.is_empty() || retired > 0;
    Ok((ids, changed))
}

/// The live batches on channel `?2`, other than batch `?3`, that hold a
/// message with a cut on that channel.
const HOLDING_A_CUT: &str = "SELECT d.batch_key FROM deliveries d JOIN delivery_cuts k ON k.channel_id=d.channel_id AND k.message_id=d.message_id WHERE d.channel_id=?2 AND d.batch_key IS NOT NULL AND d.batch_key<>?3 AND d.state IN ('pending','retrying','in_flight')";

/// Stops each live copy of a cut message on the batch's channel, in the
/// write that records the cut: a pending copy is cancelled, and so is each
/// other batch that holds one. In such a batch, a row that waits for a retry
/// goes back to the channel at once if its message has no cut; a row in
/// flight keeps its `started_at`, so the end of that attempt re-arms it
/// ([`settle_detached`]), and the attempt stops at its send check
/// ([`Mutation::cut`]). Returns the number of rows it changed.
fn retire_cut_copies(m: &Mutation<'_>, batch: &DeliveryBatch) -> Result<usize> {
    let rearmed = m.conn
        .execute(
            &format!("UPDATE deliveries SET {REARM} WHERE state IN ('pending','retrying') AND batch_key IN ({HOLDING_A_CUT}) AND {REARMABLE}"),
            params![m.ctx.now.0, batch.channel.id, batch.key],
        )
        .map_err(db::error)?;
    let cancelled = m.conn
        .execute(
            &format!("UPDATE deliveries SET state='cancelled',finished_at=?1 WHERE state IN {ACTIVE} AND batch_key IN ({HOLDING_A_CUT})"),
            params![m.ctx.now.0, batch.channel.id, batch.key],
        )
        .map_err(db::error)?;
    let pending = m.conn
        .execute(
            "UPDATE deliveries SET state='cancelled',finished_at=?1 WHERE channel_id=?2 AND batch_key IS NULL AND state='pending' AND EXISTS(SELECT 1 FROM delivery_cuts k WHERE k.channel_id=deliveries.channel_id AND k.message_id=deliveries.message_id)",
            params![m.ctx.now.0, batch.channel.id],
        )
        .map_err(db::error)?;
    Ok(rearmed + cancelled + pending)
}

/// Ends this attempt's hold on rows that were cancelled while it was in
/// flight: with `rearm`, their messages go back to the channel (as the repoint
/// that cancelled them would have done at once); without it (a cut), they
/// stay where they are.
fn settle_detached(m: &Mutation<'_>, batch: &DeliveryBatch, rearm: bool) -> Result<()> {
    let attempt = batch.attempt;
    if rearm {
        m.conn
            .execute(
                &format!("UPDATE deliveries SET {REARM} WHERE batch_key=?2 AND attempt=?3 AND {DETACHED} AND {REARMABLE}"),
                params![m.ctx.now.0, batch.key, attempt],
            )
            .map_err(db::error)?;
    }
    m.conn
        .execute(
            &format!("UPDATE deliveries SET started_at=NULL WHERE batch_key=?1 AND attempt=?2 AND {DETACHED}"),
            params![batch.key, attempt],
        )
        .map_err(db::error)?;
    Ok(())
}
pub(crate) fn next_due(conn: &Connection, excluded: &str) -> Result<Option<Timestamp>> {
    let sql = format!("SELECT MIN(d.next_at) {DUE_HEADS}");
    conn.query_row(&sql, [excluded], |r| r.get::<_, Option<i64>>(0))
        .map(|v| v.map(Timestamp))
        .map_err(db::error)
}
pub(crate) fn maintain(m: &mut Mutation<'_>) -> Result<()> {
    cancel_stale(m.conn, m.ctx.now, "[]")?;
    // An in-flight lease past the attempt timeout (stored in the frozen
    // registration; fleet has 60 s) plus one minute, and a detached attempt
    // that never finished (a worker that stopped): either can have sent part
    // of its payload, so it is cut, never handed out again (fail closed).
    cut_started(m, Some(m.ctx.now.0))?;
    // The other detached rows (their message is read, cut, or on a channel
    // that is gone) lose their detached mark.
    m.conn
        .execute(
            &format!("UPDATE deliveries SET started_at=NULL WHERE {DETACHED} AND {EXPIRED}"),
            [m.ctx.now.0],
        )
        .map_err(db::error)?;
    // Only `deliveries` rows: `delivery_cuts` stays until the message is read
    // or deleted (or its channel is deleted below).
    m.conn.execute("DELETE FROM deliveries WHERE (state IN ('delivered','cancelled') AND finished_at<?) OR (state='dead' AND finished_at<?)",params![m.ctx.now.0.saturating_sub(86_400_000),m.ctx.now.0.saturating_sub(7*86_400_000)]).map_err(db::error)?;
    m.conn.execute("DELETE FROM delivery_channels WHERE active=0 AND NOT EXISTS(SELECT 1 FROM deliveries d WHERE d.channel_id=delivery_channels.id)",[]).map_err(db::error)?;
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
