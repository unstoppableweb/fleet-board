use board_core::{
    AgentId, ClaimNextOwner, ConflictReason, EventBody, HandOffReason, ItemCard, ItemChange,
    ItemDetail, ItemId, ItemKind, Label, MoveReason, ReleaseDetail, StatusCategory, StatusMessage,
    input::{ClaimItem, ClaimNext, MoveTo, Position, Precondition, ReleaseItem, SetOwner},
};
use board_store::{ItemTransition, StoreError};

use super::{
    Query, active_agent, changed, emit, enter, is_open, load, member, move_policy, precondition,
    refresh_activity, save, status_change, subscribers, target, write::project_check,
};
use crate::store::{
    Mutation, Result,
    db::{col, decode, invalid},
    ops::{join, require_member, statuses},
};

/// Drops a new owner from the subscribers, with the change events after
/// the ownership event.
fn unsubscribe(t: &mut ItemDetail, owner: AgentId) -> Option<board_core::SubscriptionRef> {
    let position = t.card.subscriber_ids.iter().position(|id| *id == owner)?;
    t.card.subscriber_ids.remove(position);
    t.card.subscriber_count = t.card.subscriber_ids.len() as u64;
    let removed = t.subscribers.iter().position(|s| s.agent.id == owner);
    removed.map(|at| t.subscribers.remove(at))
}

fn emit_unsubscribed(
    m: &mut Mutation<'_, '_>,
    t: &ItemDetail,
    removed: Option<board_core::SubscriptionRef>,
) -> Result<()> {
    let Some(board_core::SubscriptionRef { agent, level }) = removed else {
        return Ok(());
    };
    let (added, removed, item) = (Vec::new(), vec![agent.clone()], t.card.clone());
    let level = ItemChange::SubscriptionLevel {
        agent,
        from: Some(level),
        to: None,
    };
    let subscribers = ItemChange::Subscribers {
        added: Vec::new(),
        removed: removed.clone(),
    };
    let updated = EventBody::ItemUpdated {
        item: item.clone(),
        fields: vec!["subscribers".into()],
        changes: Some(vec![subscribers, level]),
        dependency_recount_boards: Vec::new(),
    };
    emit(m, t.card.board_id, t.card.id, updated)?;
    let body = EventBody::SubscribersChanged {
        item,
        added,
        removed,
    };
    emit(m, t.card.board_id, t.card.id, body)
}

/// An `item_moved` body for `card`, which left `from_status`.
fn moved(
    card: &ItemCard,
    (from_status, changes): (board_core::StatusId, Option<Vec<ItemChange>>),
    message: Option<StatusMessage>,
) -> EventBody {
    let (item, reason, cleared_relation) = (card.clone(), MoveReason::Move, None);
    EventBody::ItemMoved {
        item,
        from_status,
        changes,
        reason,
        message,
        cleared_relation,
    }
}

/// Whether the actor owns the item.
fn actor_owns(m: &Mutation<'_, '_>, card: &ItemCard) -> bool {
    card.owner
        .as_ref()
        .is_some_and(|o| Some(o.id) == m.ctx.actor.id())
}

/// An `item_released` body for `card`, which left `from_status`.
fn released(
    card: &ItemCard,
    (from_status, changes): (board_core::StatusId, Option<Vec<ItemChange>>),
    previous_owner: board_core::AgentRef,
    (message, reason, detail): (Option<StatusMessage>, HandOffReason, Option<ReleaseDetail>),
) -> EventBody {
    let (item, reason, cleared_relation) = (card.clone(), Some(reason), None);
    EventBody::ItemReleased {
        item,
        from_status,
        changes,
        previous_owner,
        message,
        reason,
        detail,
        cleared_relation,
    }
}

fn already_owned(owner: &board_core::AgentRef) -> StoreError {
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
    let previous_owner = std::mem::replace(&mut item.card.owner, owner);
    item.card.claimed_at = None;
    item.card.owner_active_at = item.card.owner.as_ref().map(|_| m.ctx.now);
    let removed = match item.card.owner.as_ref().map(|o| o.id) {
        Some(owner) => unsubscribe(&mut item, owner),
        None => None,
    };
    changed(m, &mut item, true)?;
    let reason = match (stolen, item.card.owner.is_some()) {
        (true, _) => HandOffReason::Stolen,
        (false, true) => HandOffReason::Assigned,
        (false, false) => HandOffReason::Released,
    };
    let (card, reason, message) = (item.card.clone(), Some(reason), set.message);
    let body = EventBody::OwnerChanged {
        item: card,
        previous_owner,
        reason,
        message,
    };
    emit(m, item.card.board_id, id, body)?;
    emit_unsubscribed(m, &item, removed)?;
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
        return Ok(done(t.card));
    }
    if let Some(current) = &t.card.owner
        && current.id != claim.owner
        && !claim.steal
    {
        return Err(already_owned(current));
    }
    let old = t.card.clone();
    enter(m, &mut t, claim.to_status, StatusCategory::Active, None)?;
    if m.admin_grants_only {
        require_member(&mut m.c, t.card.board_id, owner.id)?;
    } else {
        join(m, t.card.board_id, owner.id, true)?;
    }
    let removed = unsubscribe(&mut t, owner.id);
    t.card.owner = Some(owner);
    t.card.claimed_at = Some(m.ctx.now);
    t.card.owner_active_at = Some(m.ctx.now);
    changed(m, &mut t, true)?;
    let reason = if was_done {
        HandOffReason::Reopened
    } else if old.owner.is_some() {
        HandOffReason::Stolen
    } else {
        HandOffReason::Claimed
    };
    let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
    #[rustfmt::skip]
    let body = EventBody::ItemClaimed {
        item: t.card.clone(), from_status: old.status_id, changes, previous_owner: old.owner,
        message: claim.message, reason: Some(reason), cleared_relation: None,
    };
    emit(m, t.card.board_id, id, body)?;
    emit_unsubscribed(m, &t, removed)?;
    Ok(done(t.card))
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
    let (status, position) = (Some(to.status), Some(to.position));
    enter(m, &mut t, status, StatusCategory::Backlog, position)?;
    // A rank that spaced the column moved this item too: compare with the row.
    let persisted: board_core::ItemDetail = m.c.data("items", id, "item")?;
    if t.card.status_id != persisted.card.status_id || t.card.rank != persisted.card.rank {
        changed(m, &mut t, true)?;
        let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
        let body = moved(&t.card, (old.status_id, changes), message);
        emit(m, old.board_id, id, body)?;
    }
    Ok(done(t.card))
}

/// Claims the highest-priority open task of the queued columns (or moves
/// the caller's own next task): one candidate per column, in column order.
pub(in crate::store) fn claim_next_task(
    m: &mut Mutation<'_, '_>,
    claim: ClaimNext,
) -> Result<Option<ItemTransition>> {
    let claim = claim.validate().map_err(invalid)?;
    crate::store::ops::member(m, claim.board)?;
    let mine = claim.owner == ClaimNextOwner::Mine;
    let actor = m.ctx.actor.as_agent().map(|a| a.id);
    let owner = match claim.owner {
        ClaimNextOwner::Unowned(owner) => owner,
        ClaimNextOwner::Mine => actor.ok_or(StoreError::Unauthorized)?,
    };
    active_agent(&mut m.c, owner)?;
    project_check(&mut m.c, claim.board, claim.project)?;
    let (board, task) = (claim.board, ItemKind::Task);
    let all = statuses(&mut m.c, board, task)?;
    for id in &claim.labels {
        let label: Label = m.c.data("labels", *id, "label")?;
        if label.board_id != claim.board || !label.applies_to.accepts(ItemKind::Task) {
            return Err(invalid("claim labels must apply to tasks on this board"));
        }
    }
    if claim.min_priority == Some(board_core::Priority::Unknown) {
        return Err(invalid("unknown priority"));
    }
    let from = if claim.from.is_empty() {
        let mut ids: Vec<_> = all
            .iter()
            .filter(|s| s.category == StatusCategory::Queued)
            .map(|s| s.id)
            .collect();
        if ids.is_empty() {
            let backlog = all
                .iter()
                .find(|s| s.category == StatusCategory::Backlog && s.name.as_str().eq_ignore_ascii_case("Backlog"))
                .ok_or_else(|| invalid("board has no queued task status or Backlog-category task status named Backlog; specify --from"))?;
            ids.push(backlog.id);
        }
        ids
    } else {
        claim.from
    };
    if from.iter().any(|id| !all.iter().any(|s| s.id == *id)) {
        return Err(invalid("from status belongs to another board"));
    }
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
            "SELECT card FROM @.items WHERE board_id=$1 AND status_id=$2 AND kind='task' AND open_deps=0",
        );
        q.params.push(Box::new(claim.board.to_string()));
        q.params.push(Box::new(status.id.to_string()));
        if mine {
            q.bind(" AND owner=?", owner.to_string());
        } else {
            q.push(" AND owner IS NULL");
        }
        if let Some(priority) = claim.min_priority {
            q.bind(" AND priority>=?", priority.level());
        }
        for label in &claim.labels {
            q.bind(
                " AND EXISTS(SELECT 1 FROM @.item_labels l WHERE l.item_id=items.id AND l.label_id=?)",
                label.to_string(),
            );
        }
        if let Some(project) = claim.project {
            q.bind(" AND project_id=?", project.to_string());
        }
        q.push(" ORDER BY priority DESC,rank,id LIMIT 1");
        if let Some(row) = q.rows(&mut m.c)?.first() {
            let candidate: ItemCard = decode(col(row, 0)?)?;
            let priority = candidate.priority;
            if best.as_ref().is_none_or(|best| priority > best.priority) {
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
    let claim = ClaimItem {
        owner,
        to_status: Some(to.id),
        steal: false,
        reopen: claim.reopen,
        message: claim.message,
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
    let old = t.card.clone();
    let actor_owns = actor_owns(m, &old);
    if let Some(current) = &old.owner
        && !actor_owns
        && !release.steal
    {
        return Err(already_owned(current));
    }
    if release.to_status.is_some() {
        enter(m, &mut t, release.to_status, StatusCategory::Backlog, None)?;
    }
    t.card.owner = None;
    t.card.claimed_at = None;
    t.card.owner_active_at = None;
    if old.owner.is_some() || t.card.status_id != old.status_id {
        changed(m, &mut t, true)?;
        let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
        let reason = [HandOffReason::Stolen, HandOffReason::Released][usize::from(actor_owns)];
        let body = match old.owner {
            Some(previous) => {
                let from = (old.status_id, changes);
                released(&t.card, from, previous, (release.message, reason, None))
            }
            None => moved(&t.card, (old.status_id, changes), release.message),
        };
        emit(m, t.card.board_id, id, body)?;
    }
    Ok(done(t.card))
}

pub(in crate::store) fn heartbeat_item(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemCard> {
    let mut item = load(&mut m.c, id, "item")?;
    if !actor_owns(m, &item.card) {
        let owner = item.card.owner.clone();
        return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner,
        }));
    }
    member(m, item.card.board_id, "item")?;
    if let Some(owner) = refresh_activity(m, &mut item.card) {
        save(&mut m.c, &item, None)?;
        let at = item.card.owner_active_at.unwrap_or(m.ctx.now);
        let body = EventBody::OwnerActivity {
            item_id: id,
            owner,
            at,
        };
        emit(m, item.card.board_id, id, body)?;
    }
    Ok(item.card)
}

/// Releases every item that `owner` holds, in id order, keeping status.
pub(in crate::store) fn release_owned_items(
    m: &mut Mutation<'_, '_>,
    owner: AgentId,
    reason: HandOffReason,
    detail: Option<ReleaseDetail>,
) -> Result<()> {
    let owned: Vec<ItemDetail> = m.c.datas(
        "SELECT data FROM @.items WHERE owner=$1 ORDER BY id",
        &[&owner.to_string()],
    )?;
    for mut item in owned {
        let previous_owner =
            item.card.owner.take().ok_or_else(|| {
                StoreError::Internal("owner index returned an unowned item".into())
            })?;
        item.card.claimed_at = None;
        item.card.owner_active_at = None;
        changed(m, &mut item, false)?;
        let from = (item.card.status_id, None);
        let body = released(&item.card, from, previous_owner, (None, reason, detail));
        emit(m, item.card.board_id, item.card.id, body)?;
    }
    Ok(())
}
