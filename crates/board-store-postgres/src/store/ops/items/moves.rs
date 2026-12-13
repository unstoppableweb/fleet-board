use board_core::{
    EventBody, ItemId, MoveReason, StatusCategory, StatusMessage,
    input::{MoveTo, Precondition},
};
use board_store::ItemTransition;

use super::{changed, emit, enter, load, member, move_policy, precondition, status_change};
use crate::store::{Mutation, Result};

pub(in crate::store) fn move_item(
    m: &mut Mutation<'_, '_>,
    (id, to, message, pre): (ItemId, MoveTo, Option<StatusMessage>, Precondition),
) -> Result<ItemTransition> {
    let mut t = load(&mut m.c, id, "item")?;
    member(m, t.card.board_id, "item")?;
    precondition(&t.card, pre)?;
    move_policy(m, &t.card, false)?;
    let old = t.card.clone();
    enter(
        m,
        &mut t,
        Some(to.status),
        StatusCategory::Backlog,
        Some(to.position),
    )?;
    // A rank that spaced the column moved this item too: compare with the row.
    let persisted: board_core::ItemDetail = m.c.data("items", id, "item")?;
    if t.card.status_id != persisted.card.status_id || t.card.rank != persisted.card.rank {
        changed(m, &mut t, true)?;
        let changes = status_change(&mut m.c, old.status_id, t.card.status_id)?;
        let body = EventBody::ItemMoved {
            item: t.card.clone(),
            from_status: old.status_id,
            changes: (!changes.is_empty()).then_some(changes),
            reason: MoveReason::Move,
            message,
            cleared_relation: None,
        };
        emit(m, old.board_id, id, body)?;
    }
    Ok(ItemTransition {
        item: t.card,
        cleared_relation: None,
    })
}
