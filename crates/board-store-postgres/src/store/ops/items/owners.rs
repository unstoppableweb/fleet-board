//! Moves within a board, owner changes, claims, claim-next, release and
//! heartbeat, as in the SQLite store. A move or claim that changes the open
//! state of a task recounts its dependents, and a task that leaves the done
//! category loses its duplicate relation.

use board_core::{
    ActorRef, AgentRef, ClaimNextOwner, ConflictReason, EventBody, HandOffReason, ItemCard,
    ItemChange, ItemDetail, ItemId, ItemKind, Label, MoveReason, StatusCategory, StatusMessage,
    SubscriptionRef,
    input::{ClaimItem, ClaimNext, MoveTo, Position, Precondition, ReleaseItem, SetOwner},
};
use board_store::{ForbiddenReason, ItemTransition, StoreError};

use super::{
    Query, active_agent, changed, emit, enter, is_open, load, member, move_policy, precondition,
    refresh_activity, relations::transition_changes, reopened, status_change, subscribers, target,
    write::project_check,
};
use crate::store::{
    Mutation, Result,
    db::{col, decode, invalid},
    ops::{join, require_member, statuses},
};

/// Drops a new owner from the subscribers and returns its subscription.
fn unsubscribe(t: &mut ItemDetail, owner: &AgentRef) -> Result<Option<SubscriptionRef>> {
    if !t.card.subscriber_ids.contains(&owner.id) {
        return Ok(None);
    }
    t.card.subscriber_ids.retain(|id| *id != owner.id);
    t.card.subscriber_count = u64::try_from(t.card.subscriber_ids.len()).map_err(invalid)?;
    let at = t.subscribers.iter().position(|s| s.agent.id == owner.id);
    let removed = at.map(|at| t.subscribers.remove(at));
    Ok(Some(removed.unwrap_or_else(|| SubscriptionRef {
        agent: owner.clone(),
        level: board_core::SubscriptionLevel::default(),
    })))
}

/// The subscriber events of an owner that was a subscriber, after the
/// ownership event.
fn emit_unsubscribed(
    m: &mut Mutation<'_, '_>,
    card: &ItemCard,
    removed: Option<SubscriptionRef>,
) -> Result<()> {
    let Some(SubscriptionRef { agent, level }) = removed else {
        return Ok(());
    };
    let changes = vec![
        ItemChange::Subscribers {
            added: Vec::new(),
            removed: vec![agent.clone()],
        },
        ItemChange::SubscriptionLevel {
            agent: agent.clone(),
            from: Some(level),
            to: None,
        },
    ];
    #[rustfmt::skip]
    let updated = EventBody::ItemUpdated {
        item: card.clone(), fields: vec!["subscribers".into()], changes: Some(changes),
        dependency_recount_boards: Vec::new(),
    };
    emit(m, card.board_id, card.id, updated)?;
    #[rustfmt::skip]
    let body = EventBody::SubscribersChanged { item: card.clone(), added: Vec::new(), removed: vec![agent] };
    emit(m, card.board_id, card.id, body)
}

/// Whether the actor owns the item.
fn actor_owns(m: &Mutation<'_, '_>, card: &ItemCard) -> bool {
    card.owner
        .as_ref()
        .is_some_and(|o| Some(o.id) == m.ctx.actor.id())
}

fn already_owned(owner: &AgentRef) -> StoreError {
    StoreError::Conflict(ConflictReason::AlreadyOwned {
        owner: owner.clone(),
    })
}

const fn done(item: ItemCard) -> ItemTransition {
    ItemTransition {
        item,
        cleared_relation: None,
    }
}

/// Loads an item for an ownership change, with its subscriptions.
fn owned(m: &mut Mutation<'_, '_>, id: ItemId, pre: Precondition) -> Result<ItemDetail> {
    let mut t = load(&mut m.c, id, "item")?;
    t.subscribers = subscribers(&mut m.c, id)?;
    member(m, t.card.board_id, "item")?;
    precondition(&t.card, pre)?;
    Ok(t)
}

pub(in crate::store) fn set_owner(
    m: &mut Mutation<'_, '_>,
    (id, set, pre): (ItemId, SetOwner, Precondition),
) -> Result<ItemCard> {
    let mut item = owned(m, id, pre)?;
    // Under an owner policy, taking an owned item from its owner is the
    // owner's or an admin's call.
    if let Some(current) = &item.card.owner
        && set.owner != Some(current.id)
    {
        move_policy(m, &item.card, false)?;
    }
    let owner = set.owner.map(|id| active_agent(&mut m.c, id)).transpose()?;
    let actor_owns = actor_owns(m, &item.card);
    if let Some(current) = &item.card.owner
        && !actor_owns
        && item.card.owner != owner
        && !set.steal
    {
        return Err(already_owned(current));
    }
    if item.card.owner == owner {
        return Ok(item.card);
    }
    let stolen = item.card.owner.is_some() && !actor_owns;
    if let Some(owner) = &owner {
        join(m, item.card.board_id, owner.id, true)?;
    }
    let before = item.clone();
    let removed = owner
        .as_ref()
        .map(|owner| unsubscribe(&mut item, owner))
        .transpose()?
        .flatten();
    let previous_owner = std::mem::replace(&mut item.card.owner, owner);
    item.card.claimed_at = None;
    item.card
        .reset_owner_activity(previous_owner.as_ref(), m.ctx.now);
    changed(m, &before, &mut item, true)?;
    let reason = match (stolen, item.card.owner.is_some()) {
        (true, _) => HandOffReason::Stolen,
        (false, true) => HandOffReason::Assigned,
        (false, false) => HandOffReason::Released,
    };
    #[rustfmt::skip]
    let body = EventBody::OwnerChanged {
        item: item.card.clone(), previous_owner, reason: Some(reason), message: set.message,
    };
    emit(m, item.card.board_id, id, body)?;
    emit_unsubscribed(m, &item.card, removed)?;
    Ok(item.card)
}

pub(in crate::store) fn claim_item(
    m: &mut Mutation<'_, '_>,
    (id, claim, pre): (ItemId, ClaimItem, Precondition),
) -> Result<ItemTransition> {
    let mut t = owned(m, id, pre)?;
    move_policy(m, &t.card, true)?;
    let was_done = !is_open(&mut m.c, t.card.status_id)?;
    if was_done && !claim.reopen {
        return Err(StoreError::Conflict(ConflictReason::ItemDone));
    }
    let owner = active_agent(&mut m.c, claim.owner)?;
    if !was_done && t.card.owner.as_ref().map(|o| o.id) == Some(claim.owner) {
        if m.admin_grants_only {
            require_member(&mut m.c, t.card.board_id, claim.owner).map_err(|err| match err {
                StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                    StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember {
                        board: t.card.board_id,
                    })
                }
                other => other,
            })?;
        }
        return Ok(done(t.card));
    }
    if let Some(current) = &t.card.owner
        && current.id != claim.owner
        && !claim.steal
    {
        return Err(already_owned(current));
    }
    let before = t.clone();
    let cleared = enter(m, &mut t, claim.to_status, StatusCategory::Active, None)?;
    // A hosted claim does not enroll the owner: it must be a member.
    if m.admin_grants_only {
        require_member(&mut m.c, t.card.board_id, owner.id).map_err(|err| match err {
            StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember {
                    board: t.card.board_id,
                })
            }
            other => other,
        })?;
    } else {
        join(m, t.card.board_id, owner.id, true)?;
    }
    let removed = unsubscribe(&mut t, &owner)?;
    t.card.owner = Some(owner);
    t.card.claimed_at = Some(m.ctx.now);
    t.card
        .reset_owner_activity(before.card.owner.as_ref(), m.ctx.now);
    t.card.owner_assigned_at = Some(m.ctx.now);
    changed(m, &before, &mut t, !was_done)?;
    let old = before.card;
    let reason = if was_done {
        HandOffReason::Reopened
    } else if old.owner.is_some() {
        HandOffReason::Stolen
    } else {
        HandOffReason::Claimed
    };
    let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
    let changes = transition_changes(changes, cleared.as_ref());
    #[rustfmt::skip]
    let body = EventBody::ItemClaimed {
        item: t.card.clone(), from_status: old.status_id, changes, previous_owner: old.owner,
        message: claim.message, reason: Some(reason), cleared_relation: cleared.clone(),
    };
    emit(m, t.card.board_id, id, body)?;
    emit_unsubscribed(m, &t.card, removed)?;
    reopened(m, (&t.card, !was_done), cleared.as_ref())?;
    Ok(ItemTransition {
        item: t.card,
        cleared_relation: cleared,
    })
}

pub(in crate::store) fn move_item(
    m: &mut Mutation<'_, '_>,
    (id, to, message, pre): (ItemId, MoveTo, Option<StatusMessage>, Precondition),
) -> Result<ItemTransition> {
    let mut t = load(&mut m.c, id, "item")?;
    member(m, t.card.board_id, "item")?;
    precondition(&t.card, pre)?;
    move_policy(m, &t.card, false)?;
    let old = t.card.clone();
    let was_open = is_open(&mut m.c, old.status_id)?;
    let (status, position) = (Some(to.status), Some(to.position));
    let cleared = enter(m, &mut t, status, StatusCategory::Backlog, position)?;
    // A rank that spaced the column moved this item too: compare with the row.
    let persisted: ItemDetail = m.c.data("items", id, "item")?;
    if t.card.status_id != persisted.card.status_id || t.card.rank != persisted.card.rank {
        changed(m, &persisted, &mut t, true)?;
        let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
        let changes = transition_changes(changes, cleared.as_ref());
        #[rustfmt::skip]
        let body = EventBody::ItemMoved {
            item: t.card.clone(), from_status: old.status_id, changes, reason: MoveReason::Move,
            message, cleared_relation: cleared.clone(),
        };
        emit(m, t.card.board_id, id, body)?;
        reopened(m, (&t.card, was_open), cleared.as_ref())?;
    }
    Ok(ItemTransition {
        item: t.card,
        cleared_relation: cleared,
    })
}

/// The open status columns that claim-next reads, in column order.
fn queued(
    all: &[board_core::Status],
    from: Vec<board_core::StatusId>,
) -> Result<Vec<board_core::StatusId>> {
    if !from.is_empty() {
        if from.iter().any(|id| !all.iter().any(|s| s.id == *id)) {
            return Err(invalid("from status belongs to another board"));
        }
        return Ok(from);
    }
    let ids: Vec<_> = all
        .iter()
        .filter(|s| s.category == StatusCategory::Queued)
        .map(|s| s.id)
        .collect();
    if !ids.is_empty() {
        return Ok(ids);
    }
    let backlog = all.iter().find(|s| {
        s.category == StatusCategory::Backlog && s.name.as_str().eq_ignore_ascii_case("Backlog")
    });
    backlog.map(|s| vec![s.id]).ok_or_else(|| {
        invalid(
            "board has no queued task status or Backlog-category task status named Backlog; \
             specify --from",
        )
    })
}

/// Claims the highest-priority open task of the `from` columns (or moves
/// the caller's own next task): one candidate per column, in column order,
/// so equal priorities keep the earliest column.
pub(in crate::store) fn claim_next_task(
    m: &mut Mutation<'_, '_>,
    claim: ClaimNext,
) -> Result<Option<ItemTransition>> {
    let claim = claim.validate().map_err(invalid)?;
    crate::store::ops::member(m, claim.board)?;
    let mine = claim.owner == ClaimNextOwner::Mine;
    let owner = match claim.owner {
        ClaimNextOwner::Unowned(owner) => owner,
        // The caller's own tasks: the agent itself, not the local
        // administrator acting for it.
        ClaimNextOwner::Mine => match &m.ctx.actor {
            ActorRef::Agent { agent, .. } => agent.id,
            _ => return Err(StoreError::Unauthorized),
        },
    };
    active_agent(&mut m.c, owner)?;
    if !mine && m.admin_grants_only {
        require_member(&mut m.c, claim.board, owner).map_err(|err| match err {
            StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember {
                    board: claim.board,
                })
            }
            other => other,
        })?;
    }
    project_check(&mut m.c, claim.board, claim.project)?;
    let (board, task) = (claim.board, ItemKind::Task);
    let all = statuses(&mut m.c, board, task)?;
    for id in &claim.labels {
        let label: Label = m.c.data("labels", *id, "label")?;
        if label.board_id != board || !label.applies_to.accepts(task) {
            return Err(invalid("claim labels must apply to tasks on this board"));
        }
    }
    if claim.min_priority == Some(board_core::Priority::Unknown) {
        return Err(invalid("unknown priority"));
    }
    let from = queued(&all, claim.from)?;
    let to = target(
        &mut m.c,
        board,
        task,
        claim.to_status,
        StatusCategory::Active,
    )?;
    let mut best: Option<ItemCard> = None;
    for status in all.iter().filter(|s| {
        from.contains(&s.id)
            && (!mine || s.id != to.id)
            && (claim.reopen || s.category != StatusCategory::Done)
    }) {
        let mut q = Query::new(
            "SELECT card FROM @.items items WHERE items.board_id=$1 AND items.status_id=$2 \
             AND items.kind='task' AND items.open_deps=0",
        );
        q.params.push(Box::new(board.to_string()));
        q.params.push(Box::new(status.id.to_string()));
        if mine {
            q.bind(" AND items.owner=?", owner.to_string());
        } else {
            q.push(" AND items.owner IS NULL");
        }
        if let Some(priority) = claim.min_priority {
            q.bind(" AND items.priority>=?", priority.level());
        }
        for label in &claim.labels {
            q.bind(
                " AND EXISTS(SELECT 1 FROM @.item_labels l WHERE l.item_id=items.id AND l.label_id=?)",
                label.to_string(),
            );
        }
        if let Some(project) = claim.project {
            q.bind(" AND items.project_id=?", project.to_string());
        }
        q.push(" ORDER BY items.priority DESC,items.rank,items.id LIMIT 1");
        if let Some(row) = q.rows(&mut m.c)?.first() {
            let candidate: ItemCard = decode(col(row, 0)?)?;
            if best
                .as_ref()
                .is_none_or(|b| candidate.priority > b.priority)
            {
                best = Some(candidate);
            }
        }
    }
    let Some(item) = best else {
        return Ok(None);
    };
    let pre = Precondition::default();
    if mine {
        let to = MoveTo {
            status: to.id,
            position: Position::Bottom,
        };
        return move_item(m, (item.id, to, claim.message, pre)).map(Some);
    }
    #[rustfmt::skip]
    let claim = ClaimItem {
        owner, to_status: Some(to.id), steal: false, reopen: claim.reopen, message: claim.message,
    };
    claim_item(m, (item.id, claim, pre)).map(Some)
}

pub(in crate::store) fn release_item(
    m: &mut Mutation<'_, '_>,
    (id, release, pre): (ItemId, ReleaseItem, Precondition),
) -> Result<ItemTransition> {
    let mut t = load(&mut m.c, id, "item")?;
    member(m, t.card.board_id, "item")?;
    precondition(&t.card, pre)?;
    move_policy(m, &t.card, false)?;
    let before = t.clone();
    let old = &before.card;
    let actor_owns = actor_owns(m, old);
    let was_open = is_open(&mut m.c, old.status_id)?;
    if let Some(current) = &old.owner
        && !actor_owns
        && !release.steal
    {
        return Err(already_owned(current));
    }
    let cleared = match release.to_status {
        Some(_) => enter(m, &mut t, release.to_status, StatusCategory::Backlog, None)?,
        None => None,
    };
    t.card.owner = None;
    t.card.claimed_at = None;
    t.card.owner_active_at = None;
    t.card.owner_assigned_at = None;
    if old.owner.is_some() || t.card.status_id != old.status_id {
        changed(m, &before, &mut t, true)?;
        let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
        let changes = transition_changes(changes, cleared.as_ref());
        let (item, from_status, message) = (t.card.clone(), old.status_id, release.message);
        let cleared_relation = cleared.clone();
        let reason = if actor_owns {
            HandOffReason::Released
        } else {
            HandOffReason::Stolen
        };
        #[rustfmt::skip]
        let body = match before.card.owner {
            Some(previous_owner) => EventBody::ItemReleased {
                item, from_status, changes, previous_owner, message, reason: Some(reason),
                detail: None, cleared_relation,
            },
            None => EventBody::ItemMoved {
                item, from_status, changes, reason: MoveReason::Move, message, cleared_relation,
            },
        };
        emit(m, t.card.board_id, id, body)?;
        reopened(m, (&t.card, was_open), cleared.as_ref())?;
    }
    Ok(ItemTransition {
        item: t.card,
        cleared_relation: cleared,
    })
}

pub(in crate::store) fn heartbeat_item(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemCard> {
    let mut item = load(&mut m.c, id, "item")?;
    // A hosted caller outside the item's board sees a missing item, never
    // its owner.
    let hosted = m.admin_grants_only && !m.ctx.actor.is_local_admin();
    if hosted {
        member(m, item.card.board_id, "item")?;
    }
    if !actor_owns(m, &item.card) {
        let owner = item.card.owner.clone();
        return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner,
        }));
    }
    if !hosted {
        member(m, item.card.board_id, "item")?;
    }
    if let Some(owner) = refresh_activity(m, &mut item.card) {
        let at = item.card.owner_active_at.ok_or_else(|| {
            StoreError::Internal("owner activity event requires an activity timestamp".into())
        })?;
        // One statement writes the activity time in its column and in the
        // stored card and detail; the child rows of the item are not read
        // or written.
        m.c.exec(
            "UPDATE @.items SET owner_active_at=GREATEST(owner_assigned_at,$2),\
             card=jsonb_set(card::jsonb,'{owner_active_at}',to_jsonb($2::int8))::text,\
             data=jsonb_set(data::jsonb,'{owner_active_at}',to_jsonb($2::int8))::text WHERE id=$1",
            &[&id.to_string(), &at.0],
        )?;
        let body = EventBody::OwnerActivity {
            item_id: id,
            owner,
            at,
        };
        emit(m, item.card.board_id, id, body)?;
    }
    Ok(item.card)
}
