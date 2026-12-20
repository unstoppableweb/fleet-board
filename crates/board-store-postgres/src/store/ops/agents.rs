use board_core::{
    Agent, AgentId, AgentKind, AgentLookup, AgentPatch, AgentRef, AgentState,
    DeliveryChannelRegistration, EventBody, HandOffReason, ReleaseDetail, Timestamp,
};
use board_store::StoreError;

use super::{Conn, Mutation, Result, get_agent, items, members};
use crate::store::db::{col, deferred, encode, enum_text, invalid};

pub(super) fn is_active(agent: &Agent, at: Timestamp) -> bool {
    agent.state == AgentState::Active && agent.expires_at.is_none_or(|expiry| expiry > at)
}

pub(super) fn resolve_parent(
    c: &mut Conn<'_, '_>,
    lookup: &AgentLookup,
    at: Timestamp,
) -> Result<AgentRef> {
    let invalid_parent = || invalid("parent must name an existing active agent");
    let agent = get_agent(c, lookup).map_err(|err| match err {
        StoreError::NotFound { .. } => invalid_parent(),
        other => other,
    })?;
    if !is_active(&agent, at) {
        return Err(invalid_parent());
    }
    Ok(AgentRef::from(&agent))
}

pub(super) fn expiry(at: Timestamp, ttl_secs: u64) -> Result<Timestamp> {
    let lifetime = i64::try_from(ttl_secs)
        .ok()
        .and_then(|ttl| ttl.checked_mul(1_000))
        .ok_or_else(|| invalid("ttl_secs is too large"))?;
    at.0.checked_add(lifetime)
        .map(Timestamp)
        .ok_or_else(|| invalid("expires_at is out of range"))
}

pub(in crate::store) fn save_agent(c: &mut Conn<'_, '_>, agent: &Agent) -> Result<()> {
    c.exec(
        "UPDATE @.agents SET display_name=$2,harness=$3,harness_ref=$4,state=$5,last_seen_at=$6,data=$7 WHERE id=$1",
        &[&agent.id.to_string(), &agent.display_name, &agent.harness.map(|h| enum_text(&h)).transpose()?,
          &agent.harness_ref.as_ref().map(String::as_bytes), &enum_text(&agent.state)?,
          &agent.last_seen_at.map(|at| at.0), &encode(agent)?],
    )?;
    Ok(())
}

pub(in crate::store) fn next_agent_expiry(c: &mut Conn<'_, '_>) -> Result<Option<Timestamp>> {
    let row = c.row(
        "SELECT min(expires_at) FROM @.agents WHERE state='active' AND expires_at IS NOT NULL",
        &[],
    )?;
    Ok(col::<Option<i64>>(&row, 0)?.map(Timestamp))
}

/// Records last-seen telemetry: one row, with no event.
pub(in crate::store) fn touch_agent(
    c: &mut Conn<'_, '_>,
    id: AgentId,
    now: Timestamp,
) -> Result<()> {
    let mut agent: Agent = c.data("agents", id, "agent")?;
    if agent.last_seen_at.is_none_or(|seen| seen < now) {
        agent.last_seen_at = Some(now);
        save_agent(c, &agent)?;
    }
    Ok(())
}

pub(in crate::store) fn update_agent(
    m: &mut Mutation<'_, '_>,
    (id, patch): (AgentId, AgentPatch),
) -> Result<Agent> {
    let patch = patch.validate().map_err(invalid)?;
    let mut agent: Agent = m.c.data("agents", id, "agent")?;
    let old = agent.clone();
    if let Some(channels) = patch.delivery_channels {
        if !m.ctx.actor.is_local_admin() {
            return Err(invalid("delivery channels require the local administrator"));
        }
        if agent
            .delivery_channels
            .iter()
            .map(|channel| &channel.registration)
            .ne(&channels)
        {
            agent.delivery_channels =
                super::super::delivery::replace(m, id, channels)?;
        }
    }
    if let Some(value) = patch.display_name {
        agent.display_name = value;
    }
    if let Some(value) = patch.harness {
        agent.harness = value;
    }
    if let Some(value) = patch.harness_ref {
        if !m.ctx.actor.is_local_admin()
            && agent.delivery_channels.iter().any(|channel| {
                matches!(&channel.registration, DeliveryChannelRegistration::Exec { argv, .. }
                if argv.iter().any(|arg| arg.contains("{session}")))
            })
        {
            return Err(StoreError::LocalAdminRequired);
        }
        agent.harness_ref = value;
    }
    if let Some(prefs) = patch.delivery_prefs {
        agent.delivery_prefs = prefs.apply(&agent.delivery_prefs).map_err(invalid)?;
        if agent.delivery_prefs.digest_secs != old.delivery_prefs.digest_secs
            && m.c.flag(
                "SELECT EXISTS(\
                     SELECT 1 FROM @.delivery_channels c \
                     JOIN @.deliveries d ON d.channel_id=c.id \
                     WHERE c.agent=$1 AND d.lane='digest' \
                     AND d.state='pending' AND d.batch_key IS NULL\
                 )",
                &[&id.to_string()],
            )?
        {
            super::super::delivery::lower_digest_rows(
                &mut m.c,
                id,
                &agent.delivery_prefs,
                m.ctx.now,
            )?;
        }
    }
    if agent != old {
        save_agent(&mut m.c, &agent)?;
        m.emit(
            None,
            EventBody::AgentUpdated {
                agent: agent.clone(),
            },
        )?;
    }
    Ok(agent)
}

pub(in crate::store) fn disable_agent(m: &mut Mutation<'_, '_>, id: AgentId) -> Result<Agent> {
    disable(m, id, None)
}

/// Disables the agent and releases the items that it owns, in the same
/// transaction (`detail` says why).
fn disable(m: &mut Mutation<'_, '_>, id: AgentId, detail: Option<ReleaseDetail>) -> Result<Agent> {
    let mut agent: Agent = m.c.data("agents", id, "agent")?;
    if agent.state == AgentState::Disabled {
        return Ok(agent);
    }
    let id_text = id.to_string();
    super::super::delivery::cancel_agent(&mut m.c, id, m.ctx.now)?;
    agent.state = AgentState::Disabled;
    save_agent(&mut m.c, &agent)?;
    items::release_owned_items(m, (id, None), HandOffReason::AgentDisabled, detail)?;
    members::promote_admins(m, id)?;
    m.emit(
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

pub(in crate::store) fn expire_agents(
    m: &mut Mutation<'_, '_>,
    limit: u32,
) -> Result<Vec<AgentId>> {
    let ids = m.c.rows(
        "SELECT id FROM @.agents WHERE state='active' AND expires_at<=$1 ORDER BY expires_at,id LIMIT $2",
        &[&m.ctx.now.0, &i64::from(limit)],
    )?.iter().map(|row| col::<&str>(row, 0)?.parse().map_err(invalid)).collect::<Result<Vec<_>>>()?;
    let mut skips = [0; 3];
    for &id in &ids {
        let agent = disable(m, id, Some(ReleaseDetail::Expired))?;
        for board in members::agent_boards(&mut m.c, id, false)? {
            members::remove_membership(m, board, AgentRef::from(&agent), false, false)?;
        }
        if agent.kind != AgentKind::Human {
            let marked = items::mark_expired_waits(m, id)?;
            skips.iter_mut().zip(marked).for_each(|(sum, n)| *sum += n);
        }
    }
    // The counts only: never the text of a wait, an id or an error.
    if skips.iter().any(|n| *n > 0) {
        let [refused, unreadable_card, emit_failed] = skips;
        log::warn!(
            "expiry.marker.rows_skipped refused={refused} unreadable_card={unreadable_card} emit_failed={emit_failed}"
        );
    }
    Ok(ids)
}
