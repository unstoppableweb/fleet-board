//! Push delivery outbox for PostgreSQL. No outbound I/O runs here.
use super::db::{
    Conn, Mutation, col, decode, encode, enum_text, integer, invalid, settings, unsigned,
};
use board_core::{
    Agent, AgentId, AgentName, AgentRef, BoardId, DeliveryChannel, DeliveryChannelRegistration,
    DeliveryChannelState, DeliveryFailure, DeliveryFailureReason, DeliveryLane, DeliveryPayload,
    DeliveryPrefs, DeliveryResult, EventBody, InboxEventBody, ItemChange, LastDelivery, Message,
    MessageBody, MessageId, MessageKind, MessageRef, MessageSubject, Seq, Timestamp, Topic,
};
use board_store::{
    BATCH_FAILING_LIMIT_MS, CHANNEL_PROBE_INTERVAL_MS, ChannelExclusion, ChannelProbe,
    DeliveryBatch, DeliveryOutcome, StoreError, WAIT_BACKOFF_CAP_MS,
};
use std::collections::BTreeMap;

/// Visit one live head per channel and lane. `$1` is the exclusion array
/// of channel ids to skip; a channel in that array is not visited. The
/// head's delivery row is joined directly: a future retry or in-flight
/// head blocks later arrivals of its own lane only.
const DUE_HEADS: &str = "\
FROM @.delivery_channels c \
JOIN @.agents a ON a.id=c.agent \
CROSS JOIN (VALUES ('immediate'::text), ('digest'::text)) l(lane) \
JOIN @.deliveries d ON d.seq=(\
    SELECT seq FROM @.deliveries head \
    WHERE head.channel_id=c.id AND head.lane=l.lane \
    AND head.state = ANY(ARRAY['pending','retrying','in_flight']) \
    ORDER BY head.seq LIMIT 1\
) \
WHERE c.active=1 AND c.state != 'degraded' AND a.state='active' \
AND d.state = ANY(ARRAY['pending','retrying']) \
AND NOT (c.id = ANY($1))";

const MAX_BATCH: i64 = 100;

/// First `$3` live rows of a channel's lane (`$1`, `$2`) in seq order.
const LANE_PREFIX: &str = "\
SELECT d.seq,d.state,d.next_at,m.data \
FROM @.deliveries d \
LEFT JOIN @.messages m ON m.id=d.message_id AND m.read_at IS NULL \
WHERE d.channel_id=$1 AND d.lane=$2 \
AND d.state = ANY(ARRAY['pending','retrying','in_flight']) \
ORDER BY d.seq LIMIT $3";

/// Freeze the pending prefix through seq `$4` as batch `$1`.
const LANE_ASSIGN: &str = "\
UPDATE @.deliveries SET batch_key=$1 \
WHERE channel_id=$2 AND lane=$3 \
AND state = ANY(ARRAY['pending','retrying','in_flight']) \
AND seq<=$4 AND state='pending'";

/// A lease expired: no start, or start plus channel timeout plus 60 s is past.
/// `$1` is the now timestamp. A channel timeout is 1 to 60 s. Malformed JSON,
/// a non-integer or an out-of-range timeout falls back to 60 s, so one damaged
/// channel row never aborts workspace-wide maintenance (the largest lease is
/// (60 + 60) * 1000, which cannot overflow). Nested `CASE` keeps each cast
/// behind the check that makes it safe.
const EXPIRED_LEASE: &str = "\
(d.started_at IS NULL OR d.started_at + \
(COALESCE(\
    CASE WHEN c.data IS JSON OBJECT THEN \
        CASE WHEN (c.data::jsonb->>'timeout_secs') ~ '^[0-9]{1,2}$' THEN \
            CASE WHEN (c.data::jsonb->>'timeout_secs')::bigint BETWEEN 1 AND 60 \
            THEN (c.data::jsonb->>'timeout_secs')::bigint END \
        END \
    END,\
    60\
)+60)*1000 < $1)";

// ── Public API ────────────────────────────────────────────────────────────────

/// Each active channel gets messages in inbox order, at its own delivery time.
pub(super) fn enqueue(m: &mut Mutation<'_, '_>, messages: &[Message], human: bool) -> Result<()> {
    let recipients: Vec<_> = messages
        .iter()
        .map(|message| message.recipient.to_string())
        .collect();
    let rows = m.c.rows(
        "SELECT a.id,a.data::jsonb->>'delivery_prefs',c.id,COALESCE((c.data::jsonb->>'quiet_secs')::bigint,0) \
         FROM @.agents a LEFT JOIN @.delivery_channels c ON c.agent=a.id AND c.active=1 AND a.state='active' \
         WHERE a.id=ANY($1::text[]) ORDER BY a.id,c.id",
        &[&recipients],
    )?;
    let mut routes = BTreeMap::new();
    for row in &rows {
        let agent: AgentId = col::<&str>(row, 0)?.parse().map_err(invalid)?;
        let route = routes
            .entry(agent)
            .or_insert_with(|| (DeliveryPrefs::default(), Vec::new()));
        if route.1.is_empty() {
            route.0 = col::<Option<&str>>(row, 1)?
                .map(decode)
                .transpose()?
                .unwrap_or_default();
        }
        if let Some(channel) = col::<Option<&str>>(row, 2)? {
            route.1.push((channel, col::<i64>(row, 3)?));
        }
    }
    let (mut channels, mut ids, mut times, mut lanes) = (vec![], vec![], vec![], vec![]);
    let now = m.ctx.now;
    for message in messages {
        let (prefs, active) = routes
            .get(&message.recipient)
            .ok_or(StoreError::NotFound { what: "agent" })?;
        let lane = prefs.lane(message, human && message.topic != Some(Topic::Overflow));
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
        for &(channel, quiet_secs) in active {
            let quiet_until = Timestamp(now.0.saturating_add(quiet_secs.saturating_mul(1_000)));
            let due = match lane {
                DeliveryLane::Digest if quiet_secs == 0 => {
                    prefs.next_digest_at(message.recipient, now)
                }
                DeliveryLane::Digest => prefs.digest_due_at(message.recipient, now, quiet_until),
                _ => quiet_until,
            };
            channels.push(channel);
            ids.push(message.id.to_string());
            times.push(due.0);
            lanes.push(lane.as_str());
        }
    }
    m.c.exec(
        "INSERT INTO @.deliveries(channel_id,message_id,created_at,next_at,lane) \
         SELECT channel,id,$5,due,lane FROM unnest($1::text[],$2::text[],$3::int8[],$4::text[]) \
         WITH ORDINALITY u(channel,id,due,lane,ord) ORDER BY ord",
        &[&channels, &ids, &times, &lanes, &now.0],
    )?;
    Ok(())
}

/// Replaces the agent's delivery channels with new registrations.
/// Requires the local administrator.
pub(in crate::store) fn replace(
    m: &mut Mutation<'_, '_>,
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
            validate_escalate_to(&mut m.c, target, "delivery_channels.escalate_to")?;
        }
    }
    m.c.exec(
        "UPDATE @.delivery_channels SET active=0 WHERE agent=$1",
        &[&agent.to_string()],
    )?;
    m.c.exec(
        "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
         WHERE state = ANY(ARRAY['pending','retrying','in_flight']) \
         AND channel_id IN (SELECT id FROM @.delivery_channels WHERE agent=$2)",
        &[&m.ctx.now.0, &agent.to_string()],
    )?;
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
            m.c.exec(
                "INSERT INTO @.delivery_channels(id,agent,data) VALUES($1,$2,$3)",
                &[&channel.id, &agent.to_string(), &encode(&channel)?],
            )?;
            Ok(channel)
        })
        .collect()
}

/// Cancels stale delivery rows not in `excluded`. Three passes: inactive
/// channels/agents, unread-drained pending rows, and drained batches.
fn cancel_stale(c: &mut Conn<'_, '_>, now: Timestamp, excluded: &[String]) -> Result<()> {
    let excluded_vec: Vec<String> = excluded.to_vec();
    c.exec(
        "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
         WHERE state = ANY(ARRAY['pending','retrying','in_flight']) \
         AND NOT (channel_id = ANY($2)) \
         AND channel_id IN (\
             SELECT c.id FROM @.delivery_channels c \
             JOIN @.agents a ON a.id=c.agent \
             WHERE c.active=0 OR a.state!='active'\
         )",
        &[&now.0, &excluded_vec],
    )?;
    c.exec(
        "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
         WHERE state='pending' AND batch_key IS NULL \
         AND NOT (channel_id = ANY($2)) \
         AND NOT EXISTS(\
             SELECT 1 FROM @.messages m \
             WHERE m.id=deliveries.message_id AND m.read_at IS NULL\
         )",
        &[&now.0, &excluded_vec],
    )?;
    let drained = drained_batches(" AND NOT (d.channel_id = ANY($2))");
    c.exec(
        &format!(
            "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
             WHERE state = ANY(ARRAY['pending','retrying','in_flight']) \
             AND NOT (channel_id = ANY($2)) \
             AND batch_key IN ({drained})"
        ),
        &[&now.0, &excluded_vec],
    )?;
    Ok(())
}

/// Per-event cancellation scoped to one agent's channels.
pub(in crate::store) fn cancel_agent(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    now: Timestamp,
) -> Result<()> {
    cancel_agents(c, &[agent.to_string()], now)
}

pub(super) fn cancel_agents(c: &mut Conn<'_, '_>, agents: &[String], now: Timestamp) -> Result<()> {
    let scope = "channel_id IN (SELECT id FROM @.delivery_channels WHERE agent=ANY($2::text[]))";
    c.exec(
        &format!(
            "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
             WHERE state = ANY(ARRAY['pending','retrying','in_flight']) \
             AND {scope} \
             AND channel_id IN (\
                 SELECT c.id FROM @.delivery_channels c \
                 JOIN @.agents a ON a.id=c.agent \
                 WHERE c.active=0 OR a.state!='active'\
             )"
        ),
        &[&now.0, &agents],
    )?;
    c.exec(
        &format!(
            "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
             WHERE state='pending' AND batch_key IS NULL \
             AND {scope} \
             AND NOT EXISTS(\
                 SELECT 1 FROM @.messages m \
                 WHERE m.id=deliveries.message_id AND m.read_at IS NULL\
             )"
        ),
        &[&now.0, &agents],
    )?;
    let agent_scope = format!("d.{scope}");
    let drained = drained_batches(&format!(" AND {agent_scope}"));
    c.exec(
        &format!(
            "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
             WHERE state = ANY(ARRAY['pending','retrying','in_flight']) \
             AND batch_key IN ({drained})"
        ),
        &[&now.0, &agents],
    )?;
    Ok(())
}

/// Checks that `name` is an active agent.
pub(super) fn validate_escalate_to(
    c: &mut Conn<'_, '_>,
    name: &AgentName,
    field: &str,
) -> Result<()> {
    let active = c.flag(
        "SELECT EXISTS(\
             SELECT 1 FROM @.agents WHERE name=$1 AND state='active'\
         )",
        &[&name.as_str()],
    )?;
    if !active {
        return Err(invalid(format!(
            "{field} must name an existing active agent"
        )));
    }
    Ok(())
}

type Skips = Vec<(i64, String)>;

/// Claims the oldest due batch. Reports new skip markers after the write.
pub(super) fn claim(
    m: &mut Mutation<'_, '_>,
    excluded: &ChannelExclusion,
) -> Result<(Option<DeliveryBatch>, Skips)> {
    let excluded_base: Vec<String> = excluded.iter().cloned().collect();
    let mut skipped: Vec<String> = Vec::new();
    let mut marked = Vec::new();
    let claimed = loop {
        let exclusion = exclusion_with(&excluded_base, &skipped);
        let sql = format!(
            "SELECT d.channel_id,d.state,d.batch_key,d.lane,\
             d.attempt,d.failing_ms,c.agent,d.seq \
             {DUE_HEADS} AND d.next_at<=$2 ORDER BY d.seq LIMIT 1"
        );
        let row = m.c.opt(&sql, &[&exclusion, &m.ctx.now.0])?;
        let Some(row) = row else {
            break None;
        };
        let channel: String = col(&row, 0)
            .map_err(|_| StoreError::Internal("unreadable channel_id in due head".into()))?;
        let mut seq: i64 =
            col(&row, 7).map_err(|_| StoreError::Internal("unreadable seq in due head".into()))?;
        let head = (|| -> std::result::Result<Head, HeadFailure> {
            Ok(Head {
                channel: channel.clone(),
                state: col::<String>(&row, 1).map_err(HeadFailure::Store)?,
                key: col::<Option<String>>(&row, 2).map_err(HeadFailure::Store)?,
                lane: col::<String>(&row, 3).map_err(HeadFailure::Store)?,
                attempt: col::<i64>(&row, 4).map_err(HeadFailure::Store)?,
                failing_ms: unsigned(col::<i64>(&row, 5).map_err(HeadFailure::Store)?)
                    .map_err(|_| HeadFailure::Record)?,
                owner: col::<String>(&row, 6).map_err(HeadFailure::Store)?,
            })
        })();
        let outcome = match head {
            Ok(head) => claim_head(m, &exclusion, &head, &mut seq),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(batch) => break batch,
            Err(HeadFailure::Record) => {
                let inserted = m.c.exec(
                    "INSERT INTO @.settings(key,value) VALUES($1,'true') ON CONFLICT DO NOTHING",
                    &[&format!("delivery.skipped:{seq}")],
                )?;
                if inserted != 0 {
                    marked.push((seq, channel.clone()));
                }
                skipped.push(channel);
            }
            Err(HeadFailure::Store(error)) => return Err(error),
        }
    };
    Ok((claimed, marked))
}

/// Records an outcome for an in-flight batch, then updates channel health.
pub(super) fn finish(
    m: &mut Mutation<'_, '_>,
    batch: &DeliveryBatch,
    outcome: DeliveryOutcome,
    failure: Option<board_core::DeliveryFailure>,
) -> Result<()> {
    if !current(&mut m.c, batch)? {
        return Ok(());
    }
    let head_row =
        m.c.opt(
            "SELECT failing_ms,interval_at,waits,next_at \
             FROM @.deliveries \
             WHERE batch_key=$1 AND channel_id=$2 \
             AND state='in_flight' AND attempt=$3 \
             ORDER BY seq LIMIT 1",
            &[&batch.key, &batch.channel.id, &i64::from(batch.attempt)],
        )?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no rows".into()))?;
    let failing_ms = unsigned(col::<i64>(&head_row, 0)?)?;
    let interval_at: Option<i64> = col(&head_row, 1)?;
    let waits = unsigned(col::<i64>(&head_row, 2)?)?;
    let degraded_at: i64 = col(&head_row, 3)?;
    let start_row =
        m.c.opt(
            "SELECT started_at \
             FROM @.deliveries \
             WHERE batch_key=$1 AND channel_id=$2 \
             AND state='in_flight' AND attempt=$3 \
             ORDER BY seq LIMIT 1",
            &[&batch.key, &batch.channel.id, &i64::from(batch.attempt)],
        )?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no start time".into()))?;
    let started_at: i64 = col::<Option<i64>>(&start_row, 0)?
        .ok_or_else(|| StoreError::Internal("current delivery batch has no start time".into()))?;
    let channel_row = m.c.row(
        "SELECT consecutive_dead,state='degraded' \
         FROM @.delivery_channels WHERE id=$1",
        &[&batch.channel.id],
    )?;
    let dead_i64: i64 = col(&channel_row, 0)?;
    let dead = u32::try_from(dead_i64).map_err(invalid)?;
    let degraded: bool = col(&channel_row, 1)?;
    let interval_end = if degraded {
        m.ctx.now.0.min(degraded_at)
    } else {
        m.ctx.now.0
    };
    let interval_start = interval_at.unwrap_or(started_at);
    let interval_ms =
        u64::try_from(interval_end.saturating_sub(interval_start).max(0)).map_err(invalid)?;
    let (outcome, failing_ms, waits) = match outcome {
        DeliveryOutcome::Retry { next_at } => {
            let failing_ms = failing_ms.saturating_add(interval_ms);
            let failing_limit = u64::try_from(BATCH_FAILING_LIMIT_MS).map_err(invalid)?;
            if failing_ms >= failing_limit {
                (DeliveryOutcome::Dead, failing_ms, waits)
            } else {
                let remaining = i64::try_from(failing_limit - failing_ms).map_err(invalid)?;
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
    let interval_at_val: Option<i64> = (!(degraded && state == "retrying")).then_some(m.ctx.now.0);
    let finished_at_val: Option<i64> = (state != "retrying").then_some(m.ctx.now.0);
    m.c.exec(
        "UPDATE @.deliveries \
         SET state=$1,next_at=$2,finished_at=$3,started_at=NULL,\
         failing_ms=$4,interval_at=$5,waits=$6 \
         WHERE batch_key=$7 AND channel_id=$8 \
         AND state='in_flight' AND attempt=$9",
        &[
            &state,
            &next.0,
            &finished_at_val,
            &integer(failing_ms)?,
            &interval_at_val,
            &integer(waits)?,
            &batch.key,
            &batch.channel.id,
            &i64::from(batch.attempt),
        ],
    )?;
    if matches!(outcome, DeliveryOutcome::Delivered) {
        super::inbox::clear_fleet_delivered(m, batch)?;
    }
    if !matches!(outcome, DeliveryOutcome::Delivered)
        && failure
            .as_ref()
            .is_some_and(|f| f.reason == board_core::DeliveryFailureReason::MaybeStarted)
    {
        super::inbox::emit(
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
            let refused = matches!(
                &error,
                LastError::Set(f)
                    if f.reason == board_core::DeliveryFailureReason::UnauthorizedCaller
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
            super::inbox::emit(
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

/// Extends the lease of an in-flight batch. Returns `false` when the
/// batch is no longer current or the channel is degraded.
pub(super) fn renew(m: &mut Mutation<'_, '_>, batch: &DeliveryBatch) -> Result<bool> {
    if !current(&mut m.c, batch)? {
        return Ok(false);
    }
    let degraded = m.c.flag(
        "SELECT state='degraded' FROM @.delivery_channels WHERE id=$1",
        &[&batch.channel.id],
    )?;
    if degraded {
        m.c.exec(
            "UPDATE @.deliveries \
             SET state='retrying',next_at=$1,started_at=NULL,interval_at=NULL \
             WHERE batch_key=$2 AND channel_id=$3 AND attempt=$4 AND state='in_flight'",
            &[
                &m.ctx.now.0,
                &batch.key,
                &batch.channel.id,
                &i64::from(batch.attempt),
            ],
        )?;
        return Ok(false);
    }
    m.c.exec(
        "UPDATE @.deliveries SET started_at=$1 \
         WHERE batch_key=$2 AND channel_id=$3 AND attempt=$4 AND state='in_flight'",
        &[
            &m.ctx.now.0,
            &batch.key,
            &batch.channel.id,
            &i64::from(batch.attempt),
        ],
    )?;
    Ok(true)
}

/// Whether the batch's lease is still active on the store.
pub(super) fn current(c: &mut Conn<'_, '_>, batch: &DeliveryBatch) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(\
             SELECT 1 FROM @.deliveries d \
             JOIN @.delivery_channels ch ON ch.id=d.channel_id \
             JOIN @.agents a ON a.id=ch.agent \
             JOIN @.messages m ON m.id=d.message_id \
             WHERE d.batch_key=$1 AND d.channel_id=$2 AND d.attempt=$3 \
             AND d.state='in_flight' AND d.started_at IS NOT NULL \
             AND ch.active=1 AND a.state='active' AND m.read_at IS NULL\
         )",
        &[&batch.key, &batch.channel.id, &i64::from(batch.attempt)],
    )
}

/// Reclaims expired in-flight rows and prunes old records.
pub(super) fn maintain(m: &mut Mutation<'_, '_>) -> Result<()> {
    let now = m.ctx.now;
    cancel_stale(&mut m.c, now, &[])?;
    let expired_rows = m.c.rows(
        &format!(
            "SELECT d.batch_data,d.attempt,d.channel_id,d.batch_key,c.agent \
             FROM @.deliveries d \
             LEFT JOIN @.delivery_channels c ON c.id=d.channel_id \
             WHERE d.state='in_flight' AND d.batch_data IS NOT NULL \
             AND {EXPIRED_LEASE} \
             ORDER BY d.seq"
        ),
        &[&now.0],
    )?;
    let expired: Vec<Option<Expired>> = expired_rows.iter().map(expired_row).collect();

    let recordless_row = m.c.row(
        &format!(
            "SELECT COUNT(*) FROM (\
                 SELECT 1 FROM @.deliveries d \
                 LEFT JOIN @.delivery_channels c ON c.id=d.channel_id \
                 WHERE d.state='in_flight' AND d.batch_key IS NOT NULL \
                 GROUP BY d.channel_id,d.batch_key \
                 HAVING SUM((d.batch_data IS NOT NULL)::int)=0 \
                 AND SUM(({EXPIRED_LEASE})::int)>0\
             ) sub"
        ),
        &[&now.0],
    )?;
    let recordless: u32 = u32::try_from(col::<i64>(&recordless_row, 0)?).unwrap_or(u32::MAX);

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
    m.c.exec(
        "DELETE FROM @.deliveries \
         WHERE (state IN ('delivered','cancelled') AND finished_at<$1) \
         OR (state='dead' AND finished_at<$2)",
        &[
            &now.0.saturating_sub(86_400_000_i64),
            &now.0.saturating_sub(7 * 86_400_000_i64),
        ],
    )?;
    m.c.exec(
        "DELETE FROM @.delivery_channels \
         WHERE active=0 AND NOT EXISTS(\
             SELECT 1 FROM @.deliveries d WHERE d.channel_id=delivery_channels.id\
         )",
        &[],
    )?;
    Ok(())
}

/// Leases degraded channels due for probing.
pub(super) fn claim_probes(
    m: &mut Mutation<'_, '_>,
    agent: Option<AgentId>,
    limit: u32,
) -> Result<Vec<ChannelProbe>> {
    const PROBE_SCAN_PAGE: i64 = 32;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let agent_id = agent.map(|id| id.to_string());
    let stays_due = m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS) <= m.ctx.now.0;
    let page: i64 = if agent_id.is_some() || stays_due {
        i64::MAX
    } else {
        PROBE_SCAN_PAGE
    };
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut probes: Vec<ChannelProbe> = Vec::new();
    let mut skipped: i64 = 0;
    let now = m.ctx.now;
    'scan: loop {
        let candidate_rows = m.c.rows(
            "SELECT c.id FROM @.delivery_channels c \
             JOIN @.agents a ON a.id=c.agent \
             WHERE c.active=1 AND c.state='degraded' AND a.state='active' \
             AND ($1::text IS NULL OR c.agent=$1) \
             AND ($1::text IS NOT NULL OR c.next_probe_at IS NULL \
                 OR c.next_probe_at<=$2) \
             ORDER BY c.next_probe_at NULLS FIRST,c.id LIMIT $3 OFFSET $4",
            &[&agent_id, &now.0, &page, &skipped],
        )?;
        let full = i64::try_from(candidate_rows.len()).unwrap_or(i64::MAX) >= page;
        let candidates: Vec<Option<String>> = candidate_rows
            .iter()
            .map(|row| col::<String>(row, 0).ok())
            .collect();
        for candidate in candidates {
            if probes.len() >= wanted {
                break 'scan;
            }
            let Some(id) = candidate else {
                skipped += 1;
                continue;
            };
            let (mut channel, mut owner) = match health_records_checked(&mut m.c, &id) {
                Ok(records) => records,
                Err(HeadFailure::Record) => {
                    skipped += 1;
                    continue;
                }
                Err(HeadFailure::Store(err)) => return Err(err),
            };
            channel.next_probe_at =
                Some(Timestamp(now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS)));
            let channel_data = encode(&channel)?;
            m.c.exec(
                "UPDATE @.delivery_channels \
                 SET next_probe_at=$1,data=$2 \
                 WHERE id=$3 AND active=1 AND state='degraded'",
                &[&channel.next_probe_at.map(|at| at.0), &channel_data, &id],
            )?;
            if let Some(current) = owner.delivery_channels.iter_mut().find(|c| c.id == id) {
                *current = channel.clone();
            }
            super::ops::agents::save_agent(&mut m.c, &owner)?;
            probes.push(ChannelProbe {
                agent: AgentRef::from(&owner),
                channel,
                session: owner.harness_ref.clone().unwrap_or_default(),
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

/// Records a successful probe: resets channel to Ok.
pub(super) fn probe_success(m: &mut Mutation<'_, '_>, agent: AgentId, id: &str) -> Result<()> {
    let owns = m.c.flag(
        "SELECT EXISTS(\
             SELECT 1 FROM @.delivery_channels c \
             JOIN @.agents a ON a.id=c.agent \
             WHERE c.id=$1 AND c.agent=$2 AND c.active=1 AND a.state='active'\
         )",
        &[&id, &agent.to_string()],
    )?;
    if !owns {
        return Err(StoreError::NotFound {
            what: "delivery channel",
        });
    }
    set_health(m, id, DeliveryChannelState::Ok, 0, LastError::Clear, None)
}

/// Records a failed probe: keeps degraded state, updates `last_error`.
pub(super) fn probe_failed(
    m: &mut Mutation<'_, '_>,
    agent: AgentId,
    id: &str,
    failure: DeliveryFailure,
) -> Result<()> {
    let row = m.c.opt(
        "SELECT c.consecutive_dead \
         FROM @.delivery_channels c \
         JOIN @.agents a ON a.id=c.agent \
         WHERE c.id=$1 AND c.agent=$2 AND c.active=1 AND a.state='active'",
        &[&id, &agent.to_string()],
    )?;
    let Some(row) = row else {
        return Err(StoreError::NotFound {
            what: "delivery channel",
        });
    };
    let dead = u32::try_from(col::<i64>(&row, 0)?).map_err(invalid)?;
    let state = channel(&mut m.c, id)?.state;
    set_health(m, id, state, dead, LastError::Set(failure), None)
}

/// Sets a pending fleet session on the channel, cancels frozen batches,
/// and re-arms unread messages.
pub(super) fn request_repoint(
    m: &mut Mutation<'_, '_>,
    agent_id: AgentId,
    channel_id: &str,
    session: &str,
) -> Result<Agent> {
    if !board_core::delivery::valid_session(session) {
        return Err(StoreError::Invalid(
            "invalid fleet session reference".into(),
        ));
    }
    let mut agent: Agent = m.c.data("agents", agent_id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Err(StoreError::Invalid(
            "agent must be active to repoint a channel".into(),
        ));
    }
    let index = agent
        .delivery_channels
        .iter()
        .position(|c| c.id == channel_id)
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
    m.c.exec(
        "UPDATE @.delivery_channels \
         SET pending_session=$1,repoint_refused=NULL,data=$2 \
         WHERE id=$3 AND agent=$4 AND active=1",
        &[
            &channel.pending_session,
            &encode(&channel)?,
            &channel_id,
            &agent_id.to_string(),
        ],
    )?;
    super::ops::agents::save_agent(&mut m.c, &agent)?;
    m.c.exec(
        "UPDATE @.deliveries \
         SET state='cancelled',finished_at=$1 \
         WHERE channel_id=$2 AND batch_key IS NOT NULL \
         AND state = ANY(ARRAY['pending','retrying','in_flight'])",
        &[&m.ctx.now.0, &channel_id],
    )?;
    rearm_unread(m, &agent, &channel)?;
    m.emit(
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

/// Settles the worker's observation for the pending session.
pub(super) fn settle_repoint(
    m: &mut Mutation<'_, '_>,
    agent_id: AgentId,
    channel_id: &str,
    pending_session: &str,
    refusal: Option<board_core::RepointRefusedReason>,
) -> Result<bool> {
    let mut agent: Agent = m.c.data("agents", agent_id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Ok(false);
    }
    let Some(index) = agent
        .delivery_channels
        .iter()
        .position(|c| c.id == channel_id)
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
    let refused_encoded = channel.repoint_refused.as_ref().map(encode).transpose()?;
    m.c.exec(
        "UPDATE @.delivery_channels \
         SET pending_session=NULL,repoint_refused=$1,data=$2 \
         WHERE id=$3 AND agent=$4 AND active=1",
        &[
            &refused_encoded,
            &encode(&channel)?,
            &channel_id,
            &agent_id.to_string(),
        ],
    )?;
    super::ops::agents::save_agent(&mut m.c, &agent)?;
    m.emit(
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

/// After a `digest_secs` change, moves each pending unbatched digest
/// row of the agent earlier when the new due time is earlier.
pub(in crate::store) fn lower_digest_rows(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    prefs: &DeliveryPrefs,
    now: Timestamp,
) -> Result<()> {
    // DUE_PG: next digest time for a row, respecting quiet window.
    // $1=channel_id, $2=quiet_ms, $3=first digest time, $4=period_ms
    const DUE_PG: &str = "CASE WHEN created_at+$2<=$3 THEN $3 \
         WHEN $4::bigint=0 THEN created_at+$2 \
         ELSE $3+((created_at+$2-$3+$4-1)/$4)*$4 END";
    let first = prefs.digest_due_at(agent, now, Timestamp(i64::MIN));
    let period = i64::from(prefs.digest_secs).saturating_mul(1_000);
    let channel_rows = c.rows(
        "SELECT id, COALESCE((data::jsonb->>'quiet_secs')::bigint, 0) \
         FROM @.delivery_channels WHERE agent=$1",
        &[&agent.to_string()],
    )?;
    let channels: Vec<(String, i64)> = channel_rows
        .iter()
        .map(|row| Ok((col::<String>(row, 0)?, col::<i64>(row, 1)?)))
        .collect::<Result<_>>()?;
    for (channel_id, quiet_secs) in channels {
        c.exec(
            &format!(
                "UPDATE @.deliveries SET next_at={DUE_PG} \
                 WHERE channel_id=$1 AND lane='digest' \
                 AND state = ANY(ARRAY['pending','retrying','in_flight']) \
                 AND state='pending' AND batch_key IS NULL \
                 AND {DUE_PG}<next_at"
            ),
            &[
                &channel_id,
                &quiet_secs.saturating_mul(1_000),
                &first.0,
                &period,
            ],
        )?;
    }
    Ok(())
}

/// Delivery row counts by state.
pub(super) fn delivery_counts(c: &mut Conn<'_, '_>) -> Result<BTreeMap<String, u64>> {
    let rows = c.rows(
        "SELECT state,COUNT(*) FROM @.deliveries GROUP BY state",
        &[],
    )?;
    rows.iter()
        .map(|row| {
            let state: String = col(row, 0)?;
            let count: i64 = col(row, 1)?;
            Ok((state, unsigned(count)?))
        })
        .collect()
}

pub(super) fn skipped_count(c: &mut Conn<'_, '_>) -> Result<u64> {
    let row = c.row(
        "SELECT count(*) FROM @.settings WHERE key LIKE 'delivery.skipped:%'",
        &[],
    )?;
    unsigned(col::<i64>(&row, 0)?)
}

/// The earliest due timestamp across all non-excluded channels.
pub(super) fn next_due(
    c: &mut Conn<'_, '_>,
    excluded: &ChannelExclusion,
) -> Result<Option<Timestamp>> {
    let excluded_ids: Vec<String> = excluded.iter().cloned().collect();
    let sql = format!("SELECT MIN(d.next_at) {DUE_HEADS}");
    let row = c.row(&sql, &[&excluded_ids])?;
    Ok(col::<Option<i64>>(&row, 0)?.map(Timestamp))
}

/// Reads a frozen batch snapshot by channel and batch key.
pub(super) fn batch(
    c: &mut Conn<'_, '_>,
    channel: &str,
    key: &str,
) -> Result<Option<DeliveryBatch>> {
    let row = c.opt(
        "SELECT batch_data FROM @.deliveries \
         WHERE batch_key=$1 AND channel_id=$2 AND batch_data IS NOT NULL \
         ORDER BY seq LIMIT 1",
        &[&key, &channel],
    )?;
    row.map(|row| decode::<DeliveryBatch>(col(&row, 0)?))
        .transpose()
}

/// Counts notices by topic and urgency, plus how many named an item and were
/// acted on by the recipient within the report window.
pub(super) fn report(
    c: &mut Conn<'_, '_>,
    board: Option<BoardId>,
    since: Option<Timestamp>,
) -> Result<board_core::DeliveryReport> {
    let window = board_core::DELIVERY_REPORT_ACTED_WINDOW_MS;
    let since_ms = since.map_or(i64::MIN, |ts| ts.0);
    let board_id = board.map(|b| b.to_string());
    let rows = c.rows(
        "SELECT m.topic, m.data::jsonb->>'urgency', COUNT(*), COUNT(m.item), \
         COALESCE(SUM(CASE \
           WHEN m.item IS NULL THEN 0 \
           WHEN m.event_seq IS NOT NULL THEN CASE WHEN EXISTS(SELECT 1 FROM @.events e \
             WHERE e.item_id=m.item AND e.seq>m.event_seq \
             AND e.actor=m.recipient AND e.at>=m.created_at AND e.at<=m.created_at+$3) \
             THEN 1 ELSE 0 END \
           ELSE CASE WHEN EXISTS(SELECT 1 FROM @.events e \
             WHERE e.item_id=m.item AND e.actor=m.recipient \
             AND e.at>m.created_at AND e.at<=m.created_at+$3) \
             THEN 1 ELSE 0 END \
         END), 0)::bigint \
         FROM @.messages m WHERE m.created_at>=$1 AND ($2::text IS NULL OR m.board=$2) \
         GROUP BY 1, 2 ORDER BY 1 NULLS FIRST, 2 NULLS FIRST",
        &[&since_ms, &board_id, &window],
    )?;
    let report_rows = rows
        .iter()
        .map(|row| {
            let topic: Option<String> = col(row, 0)?;
            let urgency: Option<String> = col(row, 1)?;
            let notices = unsigned(col::<i64>(row, 2)?)?;
            let with_item = unsigned(col::<i64>(row, 3)?)?;
            let acted = unsigned(col::<i64>(row, 4)?)?;
            Ok(board_core::DeliveryReportRow {
                topic: topic.map(|t| decode::<Topic>(&encode(&t)?)).transpose()?,
                urgency: urgency
                    .map(|u| decode::<board_core::Urgency>(&encode(&u)?))
                    .transpose()?,
                notices,
                with_item,
                acted,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(board_core::DeliveryReport {
        acted_window_secs: u64::try_from(window / 1_000).map_err(invalid)?,
        rows: report_rows,
    })
}

const NAMES_TWO_BOARDS: [Topic; 3] = [Topic::Duplicate, Topic::Board, Topic::Overflow];

fn is_board_member(c: &mut Conn<'_, '_>, board: BoardId, member: AgentId) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2)",
        &[&board.to_string(), &member.to_string()],
    )
}

fn granted_item(
    c: &mut Conn<'_, '_>,
    item: board_core::ItemId,
    member: AgentId,
) -> std::result::Result<Option<(String, i64, String, BoardId)>, HeadFailure> {
    let row = c
        .opt(
            "SELECT b.slug, i.number, i.title, b.id \
             FROM @.items i JOIN @.boards b ON b.id=i.board_id \
             WHERE i.id=$1",
            &[&item.to_string()],
        )
        .map_err(HeadFailure::Store)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let slug: String = col(&row, 0).map_err(|_| HeadFailure::Record)?;
    let number: i64 = col(&row, 1).map_err(|_| HeadFailure::Record)?;
    let title: String = col(&row, 2).map_err(|_| HeadFailure::Record)?;
    let board: BoardId = col::<&str>(&row, 3)
        .map_err(|_| HeadFailure::Record)?
        .parse()
        .map_err(|_| HeadFailure::Record)?;
    let granted = is_board_member(c, board, member).map_err(HeadFailure::Store)?;
    Ok(granted.then_some((slug, number, title, board)))
}

fn read_message_record(
    c: &mut Conn<'_, '_>,
    id: MessageId,
) -> std::result::Result<Option<Message>, HeadFailure> {
    let row = c
        .opt(
            "SELECT data FROM @.messages WHERE id=$1",
            &[&id.to_string()],
        )
        .map_err(HeadFailure::Store)?;
    row.map(|row| {
        decode(col::<&str>(&row, 0).map_err(|_| HeadFailure::Record)?)
            .map_err(|_| HeadFailure::Record)
    })
    .transpose()
}

/// The task of one notice, for a member with a grant on the task's current
/// board.
struct NoticeTask {
    item_ref: String,
    title: String,
    /// The member also holds a grant on the board that the notice stored.
    source_granted: bool,
    /// The inbox row of a comment or mention notice.
    notice: Option<String>,
    /// The kind and data of a status notice's source event.
    event: Option<(String, String)>,
}

/// Reads the tasks of `messages` in one statement, so that each task and its
/// grants come from one snapshot and the comment and status notices of a
/// batch add no statement of their own. Returns one entry for each message,
/// `None` without an item or without a grant on the item's current board.
fn read_notice_tasks(
    c: &mut Conn<'_, '_>,
    messages: &[board_core::DeliveryMessage],
    member: AgentId,
) -> std::result::Result<Vec<Option<NoticeTask>>, HeadFailure> {
    let mut tasks: Vec<Option<NoticeTask>> = messages.iter().map(|_| None).collect();
    let (mut items, mut sources) = (Vec::new(), Vec::new());
    let (mut notices, mut events) = (Vec::new(), Vec::new());
    for message in messages {
        let reference = message.reference.as_ref();
        items.push(reference.and_then(|r| r.item).map(|item| item.to_string()));
        sources.push(
            reference
                .and_then(|r| r.board)
                .map(|board| board.to_string()),
        );
        let commented = matches!(message.topic, Some(Topic::Comment | Topic::Mentioned));
        notices.push(commented.then(|| message.id.to_string()));
        let status = message.topic == Some(Topic::Status);
        events.push(
            seq_of(message)
                .filter(|_| status)
                .and_then(|seq| i64::try_from(seq.0).ok()),
        );
    }
    if items.iter().all(Option::is_none) {
        return Ok(tasks);
    }
    let rows = c
        .rows(
            "SELECT r.n, b.slug, i.number, i.title, \
                 r.source IS NOT NULL AND (r.source=i.board_id OR EXISTS(\
                     SELECT 1 FROM @.board_members s \
                     WHERE s.board_id=r.source AND s.agent_id=$1)), \
                 m.data, e.kind, e.data \
             FROM unnest($2::text[], $3::text[], $4::text[], $5::bigint[]) \
                 WITH ORDINALITY AS r(item, source, notice, seq, n) \
             JOIN @.items i ON i.id=r.item \
             JOIN @.boards b ON b.id=i.board_id \
             JOIN @.board_members g ON g.board_id=i.board_id AND g.agent_id=$1 \
             LEFT JOIN @.messages m ON m.id=r.notice \
             LEFT JOIN @.events e ON e.seq=r.seq",
            &[&member.to_string(), &items, &sources, &notices, &events],
        )
        .map_err(HeadFailure::Store)?;
    for row in &rows {
        let n: i64 = col(row, 0).map_err(|_| HeadFailure::Record)?;
        let slug: String = col(row, 1).map_err(|_| HeadFailure::Record)?;
        let number: i64 = col(row, 2).map_err(|_| HeadFailure::Record)?;
        let kind: Option<String> = col(row, 6).map_err(|_| HeadFailure::Record)?;
        let data: Option<String> = col(row, 7).map_err(|_| HeadFailure::Record)?;
        let task = NoticeTask {
            item_ref: format!("{slug}#{number}"),
            title: col(row, 3).map_err(|_| HeadFailure::Record)?,
            source_granted: col(row, 4).map_err(|_| HeadFailure::Record)?,
            notice: col(row, 5).map_err(|_| HeadFailure::Record)?,
            event: kind.zip(data),
        };
        let slot = usize::try_from(n - 1)
            .ok()
            .and_then(|at| tasks.get_mut(at))
            .ok_or(HeadFailure::Record)?;
        *slot = Some(task);
    }
    Ok(tasks)
}

/// Sets the names of a hosted payload from current grants for `member`. The
/// summary of a removal notice needs no grant and gives the number of the
/// claims.
pub(super) fn scope_item_names(
    c: &mut Conn<'_, '_>,
    payload: &mut DeliveryPayload,
    member: AgentId,
    summary_mode: bool,
) -> Result<()> {
    scope_item_names_checked(c, payload, member, summary_mode).map_err(head_failure_to_store)
}

fn scope_item_names_checked(
    c: &mut Conn<'_, '_>,
    payload: &mut DeliveryPayload,
    member: AgentId,
    summary_mode: bool,
) -> std::result::Result<(), HeadFailure> {
    let tasks = read_notice_tasks(c, &payload.messages, member)?;
    for (message, task) in payload.messages.iter_mut().zip(tasks) {
        let wait_target = message.wait_target.take();
        // The status names and a notice's author name are text of its task.
        message.status_from = None;
        message.status_to = None;
        if message.sender.is_none() {
            message.sender_name = Some("fleet-board".to_owned());
        }
        if message.reference.as_ref().and_then(|r| r.item).is_none() {
            continue;
        }
        message.item_ref = None;
        message.item_title = None;
        let Some(task) = task else {
            continue;
        };
        message.item_ref = Some(task.item_ref);
        if !hides_item_title_checked(c, message.topic, seq_of(message))? {
            message.item_title = Some(task.title);
        }
        // Text that the notice took from its task also needs a grant on the
        // board that it stored.
        if !task.source_granted {
            continue;
        }
        match message.topic {
            Some(Topic::WaitingOn) if message.item_title.is_some() => {
                message.wait_target = wait_target;
                if message.wait_target.is_none()
                    && let Some(notice) = read_message_record(c, message.id)?
                {
                    message.wait_target =
                        resolve_wait_target(c, &notice).map_err(HeadFailure::Store)?;
                }
            }
            Some(Topic::Status) => {
                if let Some((kind, data)) = task.event
                    && let Some((from, to)) = transition_of(c, &kind, &data)?
                {
                    message.status_from = Some(from);
                    message.status_to = Some(to);
                }
            }
            Some(Topic::Comment | Topic::Mentioned) => {
                if let Some(data) = task.notice {
                    let notice: Message = decode(&data).map_err(|_| HeadFailure::Record)?;
                    if let Some(author) = board_core::comment_notice_author(&notice) {
                        message.sender_name = Some(author);
                    }
                }
            }
            _ => {}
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
        Some(item) => granted_item(c, item, member)?.is_some(),
        None => true,
    };
    let board_granted = match reference.board {
        Some(board) => is_board_member(c, board, member).map_err(HeadFailure::Store)?,
        None => true,
    };
    // A removed member holds no grant on the board, and the hosted summary of
    // a removal notice gives the board and the number of the claims only.
    if newest.topic == Some(Topic::MemberRemoved) || (item_granted && board_granted) {
        payload.summary = read_message_record(c, newest.id)?
            .map(|source| board_core::DeliverySummary::of_hosted(&source));
    }
    Ok(())
}

// ── Private helpers ───────────────────────────────────────────────────────────

fn drained_batches(scope: &str) -> String {
    format!(
        "SELECT d.batch_key FROM @.deliveries d \
         LEFT JOIN @.messages m ON m.id=d.message_id AND m.read_at IS NULL \
         WHERE d.state = ANY(ARRAY['pending','retrying','in_flight']) \
         AND d.batch_key IS NOT NULL{scope} \
         GROUP BY d.batch_key HAVING COUNT(m.id)=0"
    )
}

fn channel(c: &mut Conn<'_, '_>, id: &str) -> Result<DeliveryChannel> {
    let row = c
        .opt(
            "SELECT data,next_probe_at,pending_session,repoint_refused \
             FROM @.delivery_channels WHERE id=$1 AND active=1",
            &[&id],
        )?
        .ok_or(StoreError::NotFound {
            what: "delivery channel",
        })?;
    let mut ch: DeliveryChannel = decode(col::<&str>(&row, 0)?)?;
    ch.next_probe_at = col::<Option<i64>>(&row, 1)?.map(Timestamp);
    ch.pending_session = col::<Option<String>>(&row, 2)?;
    ch.repoint_refused = col::<Option<&str>>(&row, 3)?.map(decode).transpose()?;
    Ok(ch)
}

/// Cancels pending unbatched deliveries of one message (for example a
/// superseded overflow digest).
pub(super) fn cancel_messages(
    c: &mut Conn<'_, '_>,
    messages: &[String],
    now: Timestamp,
) -> Result<()> {
    c.exec(
        "UPDATE @.deliveries SET state='cancelled',finished_at=$1 \
         WHERE message_id=ANY($2::text[]) AND state='pending' AND batch_key IS NULL",
        &[&now.0, &messages],
    )?;
    Ok(())
}

fn health_records_checked(
    c: &mut Conn<'_, '_>,
    id: &str,
) -> std::result::Result<(DeliveryChannel, Agent), HeadFailure> {
    let row = c
        .opt(
            "SELECT data,next_probe_at,pending_session,repoint_refused,agent \
             FROM @.delivery_channels WHERE id=$1 AND active=1",
            &[&id],
        )
        .map_err(HeadFailure::Store)?;
    let Some(row) = row else {
        return Err(HeadFailure::Record);
    };
    let mut ch: DeliveryChannel = decode(col::<&str>(&row, 0).map_err(|_| HeadFailure::Record)?)
        .map_err(|_| HeadFailure::Record)?;
    ch.next_probe_at = col::<Option<i64>>(&row, 1)
        .map_err(|_| HeadFailure::Record)?
        .map(Timestamp);
    ch.pending_session = col::<Option<String>>(&row, 2).map_err(|_| HeadFailure::Record)?;
    ch.repoint_refused = col::<Option<&str>>(&row, 3)
        .map_err(|_| HeadFailure::Record)?
        .map(decode)
        .transpose()
        .map_err(|_| HeadFailure::Record)?;
    if ch.id != id {
        return Err(HeadFailure::Record);
    }
    let owner_str: String = col(&row, 4).map_err(|_| HeadFailure::Record)?;
    let owner = owner_str
        .parse::<AgentId>()
        .map_err(|_| HeadFailure::Record)?;
    let agent_row = c
        .opt("SELECT data FROM @.agents WHERE id=$1", &[&owner_str])
        .map_err(HeadFailure::Store)?;
    let Some(agent_row) = agent_row else {
        return Err(HeadFailure::Record);
    };
    let agent: Agent = decode(col::<&str>(&agent_row, 0).map_err(|_| HeadFailure::Record)?)
        .map_err(|_| HeadFailure::Record)?;
    if agent.id != owner {
        return Err(HeadFailure::Record);
    }
    Ok((ch, agent))
}

fn health_records(c: &mut Conn<'_, '_>, id: &str) -> Result<(DeliveryChannel, Agent)> {
    let ch = channel(c, id)?;
    if ch.id != id {
        return Err(StoreError::Internal(
            "a delivery channel record names another channel".into(),
        ));
    }
    let row = c.row("SELECT agent FROM @.delivery_channels WHERE id=$1", &[&id])?;
    let owner_str: String = col(&row, 0)?;
    let owner = owner_str.parse::<AgentId>()?;
    let agent: Agent = c.data("agents", owner, "agent")?;
    if agent.id != owner {
        return Err(StoreError::Internal(
            "an agent record names another agent".into(),
        ));
    }
    Ok((ch, agent))
}

fn set_health(
    m: &mut Mutation<'_, '_>,
    id: &str,
    state: DeliveryChannelState,
    dead: u32,
    error: LastError,
    last: Option<DeliveryResult>,
) -> Result<()> {
    let (mut ch, mut agent) = health_records(&mut m.c, id)?;
    let old = ch.state;
    ch.state = state;
    if let Some(result) = last {
        let order = agent
            .delivery_channels
            .iter()
            .chain(std::iter::once(&ch))
            .filter_map(|known| known.last_delivery)
            .map(|known| known.order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        ch.last_delivery = Some(LastDelivery {
            result,
            at: m.ctx.now,
            order,
        });
    }
    let error_changed = match error {
        LastError::Keep => false,
        LastError::Clear => ch.last_error.take().is_some(),
        LastError::Set(failure) => {
            let same = ch
                .last_error
                .as_ref()
                .is_some_and(|stored| stored.same_as(&failure));
            if !same {
                ch.last_error = Some(failure);
            }
            !same
        }
    };
    if !(old == DeliveryChannelState::Degraded && state == DeliveryChannelState::Degraded) {
        ch.next_probe_at = (state == DeliveryChannelState::Degraded)
            .then(|| Timestamp(m.ctx.now.0.saturating_add(CHANNEL_PROBE_INTERVAL_MS)));
    }
    m.c.exec(
        "UPDATE @.delivery_channels \
         SET state=$2,consecutive_dead=$3,next_probe_at=$4,data=$5 WHERE id=$1",
        &[
            &id,
            &enum_text(&state)?,
            &i64::from(dead),
            &ch.next_probe_at.map(|at| at.0),
            &encode(&ch)?,
        ],
    )?;
    if let Some(current) = agent.delivery_channels.iter_mut().find(|c| c.id == id) {
        *current = ch.clone();
    }
    super::ops::agents::save_agent(&mut m.c, &agent)?;
    if old != state || error_changed {
        m.emit(
            None,
            EventBody::AgentUpdated {
                agent: agent.clone(),
            },
        )?;
    }
    if old == DeliveryChannelState::Degraded && state == DeliveryChannelState::Ok {
        m.c.exec(
            "UPDATE @.deliveries \
             SET interval_at=CASE state WHEN 'retrying' THEN NULL \
             ELSE interval_at+$1-next_at END \
             WHERE channel_id=$2 \
             AND state = ANY(ARRAY['retrying','in_flight'])",
            &[&m.ctx.now.0, &id],
        )?;
        let rearmed = rearm_unread(m, &agent, &ch)?;
        notify_recovered(m, &agent, &ch, rearmed)?;
    } else if old != DeliveryChannelState::Degraded && state == DeliveryChannelState::Degraded {
        m.c.exec(
            "UPDATE @.deliveries SET next_at=$1 \
             WHERE channel_id=$2 AND state='in_flight'",
            &[&m.ctx.now.0, &id],
        )?;
        notify_degraded(m, &agent, &ch)?;
    }
    Ok(())
}

fn rearm_unread(m: &mut Mutation<'_, '_>, owner: &Agent, channel: &DeliveryChannel) -> Result<u64> {
    let msg_rows = m.c.rows(
        "SELECT m.id FROM @.messages m \
         WHERE m.recipient=$1 AND m.read_at IS NULL \
         AND NOT EXISTS(\
             SELECT 1 FROM @.deliveries d \
             WHERE d.channel_id=$2 AND d.message_id=m.id \
             AND d.state = ANY(ARRAY['pending','retrying','in_flight'])\
         ) \
         ORDER BY m.inbox_seq",
        &[&owner.id.to_string(), &channel.id],
    )?;
    let message_ids: Vec<String> = msg_rows
        .iter()
        .map(|row| col::<String>(row, 0))
        .collect::<Result<_>>()?;
    let quiet_ms = i64::from(channel.registration.quiet_secs()).saturating_mul(1_000);
    let next_at = m.ctx.now.0.saturating_add(quiet_ms);
    for message_id in &message_ids {
        m.c.exec(
            "INSERT INTO @.deliveries(\
                 channel_id,message_id,state,created_at,next_at,lane\
             ) VALUES($1,$2,'pending',$3,$4,'immediate') \
             ON CONFLICT (channel_id,message_id) DO UPDATE SET \
             state='pending',created_at=EXCLUDED.created_at,\
             next_at=EXCLUDED.next_at,batch_key=NULL,batch_data=NULL,\
             attempt=0,started_at=NULL,finished_at=NULL,\
             failing_ms=0,interval_at=NULL,waits=0,lane='immediate' \
             WHERE deliveries.state NOT IN ('pending','retrying','in_flight')",
            &[&channel.id, &message_id, &m.ctx.now.0, &next_at],
        )?;
    }
    u64::try_from(message_ids.len()).map_err(invalid)
}

fn escalation_recipient(
    c: &mut Conn<'_, '_>,
    channel: &DeliveryChannel,
) -> Result<Option<AgentId>> {
    let setting = settings(c)?.delivery.escalate_to;
    let Some(name) = channel.registration.escalate_to().cloned().or(setting) else {
        return Ok(None);
    };
    let row = c.opt(
        "SELECT id FROM @.agents WHERE name=$1 AND state='active'",
        &[&name.as_str()],
    )?;
    row.map(|row| col::<String>(&row, 0)?.parse::<AgentId>().map_err(invalid))
        .transpose()
}

fn admit_escalation(
    m: &mut Mutation<'_, '_>,
    owner: &Agent,
    channel: &DeliveryChannel,
    topic: Topic,
    subject: &str,
    body: &str,
) -> Result<()> {
    let Some(recipient) = escalation_recipient(&mut m.c, channel)? else {
        return Ok(());
    };
    super::inbox::insert(
        m,
        &mut [Message {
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
            cleared_by_answer: false,
        }],
    )
}

fn notify_degraded(
    m: &mut Mutation<'_, '_>,
    owner: &Agent,
    channel: &DeliveryChannel,
) -> Result<()> {
    let kind = enum_text(&channel.registration.kind())?;
    let refused = channel
        .last_error
        .as_ref()
        .is_some_and(|f| f.reason == DeliveryFailureReason::UnauthorizedCaller);
    let body = if refused {
        format!(
            "Delivery channel {} ({kind}) of agent {} degraded: fleet refused boardd \
             as a caller (unauthorized_caller). Its messages stay in its inbox. \
             Run boardd under launchd, not from a fleet session \
             (docs/macos-launchd.md), then probe it as the local administrator: \
             `board agent test-delivery {} --admin` (it also prints the reason). \
             fleet-board probes the channel every 15 minutes and on the agent's \
             next request, and tells you when it recovers.",
            channel.id, owner.name, owner.name
        )
    } else {
        format!(
            "Delivery channel {} ({kind}) of agent {} degraded after 3 failed \
             deliveries. Its messages stay in its inbox. fleet-board probes the \
             channel every 15 minutes and on the agent's next request, and tells \
             you when it recovers.",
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
    m: &mut Mutation<'_, '_>,
    owner: &Agent,
    channel: &DeliveryChannel,
    rearmed: u64,
) -> Result<()> {
    let kind = enum_text(&channel.registration.kind())?;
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
            "Delivery channel {} ({kind}) of agent {} recovered; \
             {rearmed} unread {noun} {verb} re-armed for delivery.",
            channel.id, owner.name
        ),
    )
}

fn notify_repointed(
    m: &mut Mutation<'_, '_>,
    owner: &Agent,
    channel: &DeliveryChannel,
) -> Result<()> {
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
    m: &mut Mutation<'_, '_>,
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
            "Fleet channel {} of agent {} kept its current session \
             because {detail}.",
            channel.id, owner.name
        ),
    )
}

fn enrich_payload(
    c: &mut Conn<'_, '_>,
    payload: &mut DeliveryPayload,
    notices: &[Message],
    seqs: &[i64],
    failed_seq: &mut i64,
) -> std::result::Result<(), HeadFailure> {
    for ((message, notice), &seq) in payload.messages.iter_mut().zip(notices).zip(seqs) {
        *failed_seq = seq;
        if message.sender_name.is_none() {
            message.sender_name = Some(match message.sender {
                Some(sender) => c
                    .opt(
                        "SELECT name FROM @.agents WHERE id=$1",
                        &[&sender.to_string()],
                    )?
                    .map(|row| col::<String>(&row, 0))
                    .transpose()?
                    .unwrap_or_else(|| sender.to_string()),
                None => "fleet-board".to_owned(),
            });
        }
        if let Some(item) = message.reference.as_ref().and_then(|r| r.item) {
            let display = c.opt(
                "SELECT b.slug,i.number,i.title \
                 FROM @.items i JOIN @.boards b ON b.id=i.board_id \
                 WHERE i.id=$1",
                &[&item.to_string()],
            )?;
            if let Some(row) = display {
                let board: String = col(&row, 0)?;
                let number: i64 = col(&row, 1)?;
                let title: String = col(&row, 2)?;
                message.item_ref = Some(format!("{board}#{number}"));
                if !hides_item_title_checked(c, message.topic, seq_of(message))? {
                    message.item_title = Some(title);
                }
            }
        }
        if message.topic == Some(Topic::WaitingOn) && message.item_title.is_some() {
            message.wait_target = resolve_wait_target(c, notice)?;
        }
        if message.topic == Some(Topic::Status)
            && let Some(seq) = message.reference.as_ref().and_then(|r| r.seq)
            && let Some((from, to)) = event_transition(c, seq)?
        {
            message.status_from = Some(from);
            message.status_to = Some(to);
        }
    }
    Ok(())
}

fn event_transition(
    c: &mut Conn<'_, '_>,
    seq: Seq,
) -> std::result::Result<Option<(String, String)>, HeadFailure> {
    let Ok(seq_i64) = i64::try_from(seq.0) else {
        return Ok(None);
    };
    let Some(row) = c.opt("SELECT kind,data FROM @.events WHERE seq=$1", &[&seq_i64])? else {
        return Ok(None);
    };
    let kind: &str = col(&row, 0).map_err(|_| HeadFailure::Record)?;
    let data_str: &str = col(&row, 1).map_err(|_| HeadFailure::Record)?;
    transition_of(c, kind, data_str)
}

/// The status names before and after the event of `kind` with `data`. An
/// event with no status change entry reads the two names.
fn transition_of(
    c: &mut Conn<'_, '_>,
    kind: &str,
    data: &str,
) -> std::result::Result<Option<(String, String)>, HeadFailure> {
    let data = decode(data).map_err(|_| HeadFailure::Record)?;
    let Some(body) = EventBody::decode(kind, data).map_err(|_| HeadFailure::Record)? else {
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
    let Some((from_id, to_id)) = status_ids else {
        return Ok(None);
    };
    let from_row = c.opt(
        "SELECT name FROM @.statuses WHERE id=$1",
        &[&from_id.to_string()],
    )?;
    let to_row = c.opt(
        "SELECT name FROM @.statuses WHERE id=$1",
        &[&to_id.to_string()],
    )?;
    Ok(match (from_row, to_row) {
        (Some(f), Some(t)) => Some((col::<String>(&f, 0)?, col::<String>(&t, 0)?)),
        _ => None,
    })
}

fn resolve_wait_target(c: &mut Conn<'_, '_>, notice: &Message) -> Result<Option<AgentName>> {
    use board_core::inbox::{DELETED_BOARD_TEXT, DELETED_ITEM_TEXT};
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
        .is_none_or(|s| matches!(s.as_str(), DELETED_BOARD_TEXT | DELETED_ITEM_TEXT))
    {
        return Ok(None);
    }
    let board_exists = c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.boards WHERE id=$1)",
        &[&board.to_string()],
    )?;
    if !board_exists {
        return Ok(None);
    }
    let Ok(seq_i64) = i64::try_from(seq.0) else {
        return Ok(None);
    };
    let Some(row) = c.opt("SELECT kind,data FROM @.events WHERE seq=$1", &[&seq_i64])? else {
        return Ok(None);
    };
    let kind: String = col(&row, 0)?;
    let data_str: String = col(&row, 1)?;
    let Ok(data) = decode::<serde_json::Value>(&data_str) else {
        return Ok(None);
    };
    let Ok(Some(EventBody::ItemUpdated {
        item,
        changes: Some(changes),
        ..
    })) = board_core::EventBody::decode(&kind, data)
    else {
        return Ok(None);
    };
    if item.id != item_id || item.board_id != board {
        return Ok(None);
    }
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

fn seq_of(message: &board_core::DeliveryMessage) -> Option<Seq> {
    message.reference.as_ref().and_then(|r| r.seq)
}

/// Whether a frozen notice shows no item title: source event marks
/// the wait target as expired. Returns `false` for non-WaitingOn topics.
fn hides_item_title_checked(
    c: &mut Conn<'_, '_>,
    topic: Option<Topic>,
    seq: Option<Seq>,
) -> std::result::Result<bool, HeadFailure> {
    let (Some(Topic::WaitingOn), Some(seq)) = (topic, seq) else {
        return Ok(false);
    };
    let seq_i64 = i64::try_from(seq.0).map_err(|_| HeadFailure::Record)?;
    let row = c
        .opt(
            "SELECT CASE WHEN data IS JSON OBJECT \
                 THEN jsonb_path_exists(\
                     data::jsonb,\
                     '$.changes[*].target_expired ? (@ == true)'\
                 ) \
                 ELSE NULL END \
             FROM @.events WHERE seq=$1 AND kind='item_updated'",
            &[&seq_i64],
        )
        .map_err(HeadFailure::Store)?;
    let Some(row) = row else {
        return Ok(false);
    };
    match col::<Option<bool>>(&row, 0).map_err(HeadFailure::Store)? {
        Some(hides) => Ok(hides),
        None => Err(HeadFailure::Record),
    }
}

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

fn names_the_row(expired: &Expired, batch: &DeliveryBatch, ch: &DeliveryChannel) -> bool {
    batch_names_the_row(
        batch,
        &expired.channel,
        &expired.key,
        expired.attempt,
        &expired.agent,
    ) && ch.id == expired.channel
}

fn exclusion_with(excluded: &[String], skipped: &[String]) -> Vec<String> {
    if skipped.is_empty() {
        return excluded.to_vec();
    }
    let mut channels: Vec<String> = excluded.to_vec();
    channels.extend(skipped.iter().cloned());
    channels
}

pub(super) fn log_skipped_head(seq: i64, channel: &str) {
    let safe_channel = channel
        .strip_prefix("chn_")
        .is_some_and(|rest| rest.parse::<MessageId>().is_ok())
        .then_some(channel);
    tracing::warn!(
        delivery_seq = seq,
        channel = safe_channel,
        "delivery.claim.head_skipped"
    );
}

fn claim_head(
    m: &mut Mutation<'_, '_>,
    excluded: &[String],
    head: &Head,
    failed_seq: &mut i64,
) -> std::result::Result<Option<DeliveryBatch>, HeadFailure> {
    let id = head.channel.as_str();
    let lane = head.lane.as_str();
    let mut batch = if let Some(key) = &head.key {
        if head.state != "retrying" {
            return Err(HeadFailure::Record);
        }
        let data_row =
            m.c.opt(
                "SELECT batch_data FROM @.deliveries \
                 WHERE batch_key=$1 AND channel_id=$2 AND batch_data IS NOT NULL",
                &[&key, &id],
            )
            .map_err(HeadFailure::Store)?;
        let data: String = col::<Option<String>>(&data_row.ok_or(HeadFailure::Record)?, 0)
            .map_err(|_| HeadFailure::Record)?
            .ok_or(HeadFailure::Record)?;
        let mut batch: DeliveryBatch = decode(&data).map_err(|_| HeadFailure::Record)?;
        let attempt = u32::try_from(head.attempt).map_err(|_| HeadFailure::Record)?;
        if !batch_names_the_row(&batch, id, key, attempt, &head.owner) {
            return Err(HeadFailure::Record);
        }
        let failing_row =
            m.c.opt(
                "SELECT failing_ms FROM @.deliveries \
                 WHERE batch_key=$1 AND channel_id=$2 ORDER BY seq LIMIT 1",
                &[&key, &id],
            )
            .map_err(HeadFailure::Store)?
            .ok_or(HeadFailure::Record)?;
        batch.failing_ms = unsigned(col::<i64>(&failing_row, 0).map_err(|_| HeadFailure::Record)?)
            .map_err(|_| HeadFailure::Record)?;
        if matches!(
            batch.channel.registration,
            DeliveryChannelRegistration::Fleet { .. }
        ) && let Some(newest) = batch.payload.messages.last()
            && newest.topic == Some(Topic::Comment)
            && let Some(summary) = &mut batch.payload.summary
        {
            let msg_row =
                m.c.opt(
                    "SELECT data FROM @.messages WHERE id=$1",
                    &[&newest.id.to_string()],
                )
                .map_err(HeadFailure::Store)?;
            summary.body_excerpt = match msg_row {
                Some(row) => {
                    let d: &str = col(&row, 0).map_err(HeadFailure::Store)?;
                    let source: Message = decode(d).map_err(|_| HeadFailure::Record)?;
                    board_core::DeliverySummary::of(&source).body_excerpt
                }
                None => String::new(),
            };
        }
        if m.admin_grants_only {
            let summary_mode =
                batch.channel.registration.content() == board_core::DeliveryContent::Summary;
            scope_item_names_checked(&mut m.c, &mut batch.payload, batch.agent.id, summary_mode)?;
        }
        batch
    } else {
        if head.state != "pending" {
            return Err(HeadFailure::Record);
        }
        let ch = {
            let row =
                m.c.opt(
                    "SELECT data,next_probe_at,pending_session,repoint_refused \
                     FROM @.delivery_channels WHERE id=$1 AND active=1",
                    &[&id],
                )
                .map_err(HeadFailure::Store)?
                .ok_or(HeadFailure::Record)?;
            let mut ch: DeliveryChannel =
                decode(col::<&str>(&row, 0).map_err(|_| HeadFailure::Record)?)
                    .map_err(|_| HeadFailure::Record)?;
            ch.next_probe_at = col::<Option<i64>>(&row, 1)
                .map_err(|_| HeadFailure::Record)?
                .map(Timestamp);
            ch.pending_session = col::<Option<String>>(&row, 2).map_err(|_| HeadFailure::Record)?;
            ch.repoint_refused = col::<Option<&str>>(&row, 3)
                .map_err(|_| HeadFailure::Record)?
                .map(|s| decode(s).map_err(|_| HeadFailure::Record))
                .transpose()?;
            ch
        };
        if ch.id != id {
            return Err(HeadFailure::Record);
        }
        let agent_row =
            m.c.opt("SELECT data FROM @.agents WHERE id=$1", &[&head.owner])
                .map_err(HeadFailure::Store)?
                .ok_or(HeadFailure::Record)?;
        let agent: Agent = decode(col::<&str>(&agent_row, 0).map_err(|_| HeadFailure::Record)?)
            .map_err(|_| HeadFailure::Record)?;
        if agent.id.to_string() != head.owner {
            return Err(HeadFailure::Record);
        }
        let digest = lane == DeliveryLane::Digest.as_str();
        let now_i64 = m.ctx.now.0;
        let lane_rows =
            m.c.rows(LANE_PREFIX, &[&id, &lane, &MAX_BATCH])
                .map_err(HeadFailure::Store)?;
        let mut messages: Vec<Message> = Vec::new();
        let mut seqs = Vec::new();
        let head_seq = *failed_seq;
        for row in &lane_rows {
            let seq: i64 = col(row, 0).map_err(|_| HeadFailure::Record)?;
            *failed_seq = seq;
            let state: String = col(row, 1).map_err(|_| HeadFailure::Record)?;
            let next_at: i64 = col(row, 2).map_err(|_| HeadFailure::Record)?;
            let data: Option<String> = col(row, 3).map_err(|_| HeadFailure::Record)?;
            if state != "pending" {
                break;
            }
            let Some(data) = data else {
                continue;
            };
            if digest && next_at > now_i64 {
                break;
            }
            messages.push(decode(&data).map_err(|_| HeadFailure::Record)?);
            seqs.push(seq);
        }
        let Some(&last) = seqs.last() else {
            let now = m.ctx.now;
            cancel_stale(&mut m.c, now, excluded).map_err(HeadFailure::Store)?;
            return Ok(None);
        };
        let unread = super::inbox::unread(&mut m.c, agent.id).map_err(HeadFailure::Store)?;
        let mut payload = DeliveryPayload::from_messages(
            AgentRef::from(&agent),
            &messages,
            unread,
            ch.registration.content(),
        );
        enrich_payload(&mut m.c, &mut payload, &messages, &seqs, failed_seq)?;
        *failed_seq = head_seq;
        if m.admin_grants_only {
            let summary_mode = ch.registration.content() == board_core::DeliveryContent::Summary;
            scope_item_names_checked(&mut m.c, &mut payload, agent.id, summary_mode)?;
        }
        payload.session = agent.harness_ref.clone().unwrap_or_default();
        payload.lane = digest.then_some(DeliveryLane::Digest);
        let key = format!("batch_{}", MessageId::new());
        m.c.exec(LANE_ASSIGN, &[&key, &id, &lane, &last])
            .map_err(HeadFailure::Store)?;
        DeliveryBatch {
            key,
            channel: ch,
            agent: AgentRef::from(&agent),
            payload,
            attempt: 0,
            created_at: m.ctx.now,
            failing_ms: head.failing_ms,
        }
    };
    batch.attempt = batch.attempt.checked_add(1).ok_or_else(|| {
        HeadFailure::Store(StoreError::Internal(
            "delivery attempt counter exhausted".into(),
        ))
    })?;
    m.c.exec(
        "UPDATE @.deliveries \
         SET state='in_flight',attempt=$1,started_at=$2,\
         interval_at=COALESCE(interval_at,$2) \
         WHERE batch_key=$3 AND channel_id=$4 \
         AND state = ANY(ARRAY['pending','retrying'])",
        &[&i64::from(batch.attempt), &m.ctx.now.0, &batch.key, &id],
    )
    .map_err(HeadFailure::Store)?;
    m.c.exec(
        "UPDATE @.deliveries SET batch_data=$1 \
         WHERE seq=(\
             SELECT MIN(seq) FROM @.deliveries \
             WHERE batch_key=$2 AND channel_id=$3\
         )",
        &[
            &encode(&batch).map_err(HeadFailure::Store)?,
            &batch.key,
            &id,
        ],
    )
    .map_err(HeadFailure::Store)?;
    Ok(Some(batch))
}

fn reclaim_row(m: &mut Mutation<'_, '_>, expired: &Expired) -> Result<Option<RowFailure>> {
    let Ok(batch) = decode::<DeliveryBatch>(&expired.data) else {
        return Ok(Some(RowFailure::Decode));
    };
    let mark = m.staged_mark();
    m.c.exec("SAVEPOINT maint_row", &[])?;
    match reclaim_in_savepoint(m, expired, batch) {
        Ok(()) => {
            m.c.exec("RELEASE SAVEPOINT maint_row", &[])?;
            Ok(None)
        }
        Err(failure) => {
            m.c.exec("ROLLBACK TO SAVEPOINT maint_row", &[])?;
            m.c.exec("RELEASE SAVEPOINT maint_row", &[])?;
            m.rollback_staged(mark);
            Ok(Some(failure))
        }
    }
}

fn reclaim_in_savepoint(
    m: &mut Mutation<'_, '_>,
    expired: &Expired,
    batch: DeliveryBatch,
) -> std::result::Result<(), RowFailure> {
    let row =
        m.c.opt(
            "SELECT c.data,c.consecutive_dead \
             FROM @.delivery_channels c JOIN @.agents a ON a.id=c.agent \
             WHERE c.id=$1 AND c.active=1 AND a.state='active'",
            &[&expired.channel],
        )
        .map_err(|_| RowFailure::Store)?;
    let Some(row) = row else {
        return Err(RowFailure::Decode);
    };
    let record: &str = col(&row, 0).map_err(|_| RowFailure::Decode)?;
    let dead_i64: i64 = col(&row, 1).map_err(|_| RowFailure::Decode)?;
    let dead = u32::try_from(dead_i64).map_err(|_| RowFailure::Decode)?;
    let ch: DeliveryChannel = decode(record).map_err(|_| RowFailure::Decode)?;
    if !names_the_row(expired, &batch, &ch) {
        return Err(RowFailure::Decode);
    }
    health_records_checked(&mut m.c, &expired.channel).map_err(|err| match err {
        HeadFailure::Record => RowFailure::Decode,
        HeadFailure::Store(_) => RowFailure::Store,
    })?;
    let mixed =
        m.c.flag(
            "SELECT EXISTS(\
                 SELECT 1 FROM @.deliveries \
                 WHERE batch_key=$1 AND channel_id=$2 \
                 AND state='in_flight' AND attempt<>$3\
             )",
            &[&expired.key, &expired.channel, &i64::from(expired.attempt)],
        )
        .map_err(|_| RowFailure::Store)?;
    if mixed {
        return Err(RowFailure::Decode);
    }
    let changed =
        m.c.exec(
            "UPDATE @.deliveries \
             SET state='retrying',next_at=$1,started_at=NULL \
             WHERE batch_key=$2 AND channel_id=$3 AND state='in_flight'",
            &[&m.ctx.now.0, &expired.key, &expired.channel],
        )
        .map_err(|_| RowFailure::Store)?;
    if changed == 0 {
        return Err(RowFailure::Decode);
    }
    let owner = expired
        .agent
        .parse::<AgentId>()
        .map_err(|_| RowFailure::Decode)?;
    super::inbox::emit(
        m,
        owner,
        InboxEventBody::DeliveryMaybeStarted {
            channel: expired.channel.clone(),
            batch: expired.key.clone(),
            attempt: expired.attempt,
            message_ids: batch.payload.message_ids,
        },
    )
    .map_err(|_| RowFailure::Store)?;
    set_health(
        m,
        &expired.channel,
        ch.state,
        dead,
        LastError::Set(DeliveryFailure::new(
            DeliveryFailureReason::MaybeStarted,
            m.ctx.now,
        )),
        None,
    )
    .map_err(|_| RowFailure::Store)?;
    Ok(())
}

fn expired_row(row: &postgres::Row) -> Option<Expired> {
    let data = col::<String>(row, 0).ok()?;
    let attempt_i64 = col::<i64>(row, 1).ok()?;
    let attempt = u32::try_from(attempt_i64).ok()?;
    let channel = col::<String>(row, 2).ok()?;
    let key = col::<String>(row, 3).ok()?;
    let agent = col::<String>(row, 4).ok()?;
    Some(Expired {
        channel,
        key,
        agent,
        attempt,
        data,
    })
}

fn head_failure_to_store(failure: HeadFailure) -> StoreError {
    match failure {
        HeadFailure::Store(error) => error,
        HeadFailure::Record => StoreError::Internal("unreadable delivery record".into()),
    }
}

// ── Types ─────────────────────────────────────────────────────────────────────

struct Head {
    channel: String,
    state: String,
    key: Option<String>,
    lane: String,
    attempt: i64,
    failing_ms: u64,
    owner: String,
}

enum HeadFailure {
    Record,
    Store(StoreError),
}

impl From<StoreError> for HeadFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

struct Expired {
    channel: String,
    key: String,
    agent: String,
    attempt: u32,
    data: String,
}

enum LastError {
    Keep,
    Clear,
    Set(DeliveryFailure),
}

enum RowFailure {
    Decode,
    Store,
}

impl From<StoreError> for RowFailure {
    fn from(_: StoreError) -> Self {
        Self::Store
    }
}

type Result<T, E = StoreError> = std::result::Result<T, E>;
