//! Moves a task to another board, as in the SQLite store: the task keeps
//! its id, its comments and its relations, and the source board keeps its
//! old number and key as aliases. The source records a departure and the
//! target an arrival.

use std::collections::{BTreeMap, BTreeSet};

use board_core::{
    AgentId, AttachmentId, Board, BoardId, ClearedItemAssociations, ConflictReason, DuplicateOf,
    EventBody, EventKind, ItemBoardMoved, ItemBoardPosition, ItemBoardSource, ItemCard, ItemChange,
    ItemId, ItemKind, Label, ProjectId, Status, StatusCategory, StatusMessage, StatusRef,
    StatusRole,
    input::{Position, Precondition},
};
use board_store::{ForbiddenReason, StoreError};

use super::{
    changed, counter, deps, emit, emit_in, guard_duplicate, is_open, label_snapshot, load, member,
    precondition, rank, relations::transition_changes, snapshot, status, status_change,
    uses_board_admin, write::project_check,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, integer, invalid, unsigned},
    notify::Notice,
    ops::{join, statuses},
};

fn held(c: &mut Conn<'_, '_>, board: BoardId, agent: AgentId) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2)",
        &[&board.to_string(), &agent.to_string()],
    )
}

/// The status on the target board: the one requested, else the first of
/// the same category. A duplicate keeps the Duplicate role.
fn target_status(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    source: &Status,
    requested: Option<StatusRef>,
    item: &ItemCard,
) -> Result<Status> {
    if source.role == Some(StatusRole::Duplicate) && item.duplicate_of.is_some() {
        if requested.is_some() {
            return Err(invalid(
                "a duplicate task keeps its Duplicate status when it moves; move it out of Duplicate first",
            ));
        }
        return super::relations::duplicate_status(m, board);
    }
    let all = statuses(&mut m.c, board, ItemKind::Task)?;
    if let Some(reference) = requested {
        let found = all.into_iter().find(|s| match &reference {
            StatusRef::Id(id) => s.id == *id,
            StatusRef::Name(name) => s.name.as_str().eq_ignore_ascii_case(name.as_str()),
        });
        let found = found.ok_or_else(|| invalid("status must belong to the target board"))?;
        guard_duplicate(&mut m.c, item, &found)?;
        return Ok(found);
    }
    all.into_iter()
        .find(|s| s.category == source.category && s.role != Some(StatusRole::Duplicate))
        .ok_or(StoreError::Conflict(ConflictReason::NoStatusInCategory {
            category: source.category,
        }))
}

/// The item other than `id` that holds `key` on `board`: as an alias, or
/// (with `live`) as its key.
fn key_holder(
    c: &mut Conn<'_, '_>,
    (board, key, id): (BoardId, &str, ItemId),
    live: bool,
) -> Result<Option<ItemId>> {
    col::<Option<&str>>(
        &c.row(
            "SELECT COALESCE((SELECT id FROM @.items WHERE $4 AND board_id=$1 AND key=$2 AND id<>$3),\
             (SELECT item_id FROM @.item_key_aliases WHERE board_id=$1 AND key=$2 AND item_id<>$3))",
            &[&board.to_string(), &key, &id.to_string(), &live],
        )?,
        0,
    )?
    .map(|holder| holder.parse().map_err(invalid))
    .transpose()
}

/// The labels of the target board that match the task's labels by name and
/// apply to tasks, one per group, and the source labels left behind.
#[rustfmt::skip]
fn map_labels(
    m: &mut Mutation<'_, '_>, board: BoardId, original: &[board_core::LabelId],
) -> Result<(Vec<board_core::LabelId>, Vec<board_core::LabelSnapshot>)> {
    let sql = "SELECT data FROM @.labels WHERE board_id=$1 ORDER BY name_fold,id";
    let target: Vec<Label> = m.c.datas(sql, &[&board.to_string()])?;
    let mut matched = BTreeMap::new();
    for label in original {
        let source: Label = m.c.data("labels", *label, "label")?;
        let fits = |l: &&Label| l.applies_to.accepts(ItemKind::Task) && l.name.fold() == source.name.fold();
        if let Some(found) = target.iter().find(fits) {
            matched.insert(found.id, *label);
        }
    }
    let (mut mapped, mut kept, mut groups) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for label in &target {
        if let Some(source) = matched.get(&label.id) && label.group.is_none_or(|group| groups.insert(group)) {
            mapped.push(label.id);
            kept.insert(*source);
        }
    }
    mapped.sort_unstable();
    let dropped = original.iter().filter(|l| !kept.contains(l));
    Ok((mapped, dropped.map(|l| label_snapshot(&mut m.c, *l)).collect::<Result<_>>()?))
}

/// A member of the source with the creator's, the owner's or a source
/// admin's grant, who is a member of the target too.
fn check_access(
    m: &mut Mutation<'_, '_>,
    card: &ItemCard,
    source: &Board,
    to: BoardId,
) -> Result<()> {
    if m.ctx.actor.is_local_admin() {
        return Ok(());
    }
    member(m, source.id, "item")?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if !held(&mut m.c, to, actor)? {
        return Err(StoreError::Conflict(ConflictReason::NotAMember {
            board: to,
        }));
    }
    if m.admin_grants_only {
        m.checked_boards.push((to, false));
    }
    let mover = card.created_by.id == actor || card.owner.as_ref().is_some_and(|o| o.id == actor);
    if !mover && !uses_board_admin(m, source.id)? {
        return Err(StoreError::Forbidden(ForbiddenReason::MoveBoardSource {
            source_slug: source.slug.to_string(),
        }));
    }
    Ok(())
}

/// Checks the attachment quota of the target and moves the task's bytes.
#[rustfmt::skip]
fn move_bytes(m: &mut Mutation<'_, '_>, (id, from, to): (ItemId, BoardId, BoardId), quota: u64) -> Result<()> {
    let sum = "SELECT COALESCE(SUM(size),0)::int8 FROM @.attachments WHERE item_id=$1";
    let bytes = unsigned(col(&m.c.row(sum, &[&id.to_string()])?, 0)?)?;
    let used = "SELECT attachment_bytes FROM @.boards WHERE id=$1";
    let used = unsigned(col(&m.c.row(used, &[&to.to_string()])?, 0)?)?;
    if used > quota || bytes > quota.saturating_sub(used) {
        return Err(StoreError::Conflict(ConflictReason::QuotaExceeded { used, limit: quota }));
    }
    if bytes > 0 {
        let moved = integer(bytes)?;
        let take = "UPDATE @.boards SET attachment_bytes=attachment_bytes-$2 WHERE id=$1 AND attachment_bytes>=$2";
        if m.c.exec(take, &[&from.to_string(), &moved])? != 1 {
            return Err(StoreError::Internal("source attachment quota counter underflow".into()));
        }
        let add = "UPDATE @.boards SET attachment_bytes=attachment_bytes+$2 WHERE id=$1";
        m.c.exec(add, &[&to.to_string(), &moved])?;
    }
    m.c.exec("UPDATE @.attachments SET board_id=$2 WHERE item_id=$1", &[&id.to_string(), &to.to_string()])?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "one transaction, as in the SQLite store"
)]
pub(in crate::store) fn move_item_board(
    m: &mut Mutation<'_, '_>,
    (id, to_board, requested, to_project, message, pre, quota): (
        ItemId,
        BoardId,
        Option<StatusRef>,
        Option<ProjectId>,
        Option<StatusMessage>,
        Precondition,
        u64,
    ),
) -> Result<ItemBoardMoved> {
    let mut detail = load(&mut m.c, id, "item")?;
    if detail.card.kind != ItemKind::Task {
        return Err(invalid("only tasks can move between boards"));
    }
    let target: Board = m.c.data("boards", to_board, "board")?;
    if to_board == detail.card.board_id {
        return Err(invalid("task is already on the target board"));
    }
    let source: Board = m.c.data("boards", detail.card.board_id, "board")?;
    check_access(m, &detail.card, &source, to_board)?;
    precondition(&detail.card, pre)?;
    let sql = "SELECT count(*) FROM @.items WHERE parent_id=$1";
    let children: i64 = col(&m.c.row(sql, &[&id.to_string()])?, 0)?;
    if children > 0 {
        return Err(StoreError::Conflict(ConflictReason::HasChildren {
            count: unsigned(children)?,
        }));
    }
    for wait in super::waits::active_for_item(&mut m.c, id)? {
        if let Some(questions) = wait.data.questions {
            for question in questions {
                if let Some(ctx) = question.context
                    && let Ok(att_id) = ctx.parse::<AttachmentId>()
                {
                    let sql = "SELECT EXISTS(\
                        SELECT 1 FROM @.attachments \
                        WHERE id=$1 AND item_id<>$2)";
                    if m.c.flag(sql, &[&att_id.to_string(), &id.to_string()])? {
                        return Err(StoreError::Conflict(ConflictReason::WaitContextOtherItem));
                    }
                }
            }
        }
    }
    project_check(&mut m.c, to_board, to_project)?;
    let source_status = status(&mut m.c, detail.card.status_id)?;
    let to_status = target_status(m, to_board, &source_status, requested, &detail.card)?;
    let before = detail.clone();
    let from = ItemBoardPosition {
        board_id: source.id,
        slug: source.slug.clone(),
        number: detail.card.number,
    };
    // The key must be free on the target, and the alias that it leaves on
    // the source must be free or its own.
    if let Some(key) = detail.card.key.clone() {
        let key = key.as_str();
        let holder = match key_holder(&mut m.c, (to_board, key, id), true)? {
            Some(holder) => Some(holder),
            None => key_holder(&mut m.c, (source.id, key, id), false)?,
        };
        if let Some(item) = holder {
            let reason = ConflictReason::KeyExists { item };
            return Err(super::relations::conflict(m, item, reason)?);
        }
    }
    move_bytes(m, (id, source.id, to_board), quota)?;
    let mut people: BTreeSet<_> = detail.card.subscriber_ids.iter().copied().collect();
    people.extend(detail.card.owner.as_ref().map(|o| o.id));
    for wait in super::waits::active_for_item(&mut m.c, id)? {
        people.insert(wait.agent_id);
    }
    let mut joined = Vec::new();
    for agent in people {
        if held(&mut m.c, to_board, agent)? {
            continue;
        }
        let record: board_core::Agent = m.c.data("agents", agent, "agent")?;
        if record.state != board_core::AgentState::Active
            || record.expires_at.is_some_and(|at| at <= m.now_at_write)
        {
            continue;
        }
        join(m, to_board, agent, true)?;
        joined.push(board_core::AgentRef::from(&record));
    }
    // A notice of a dependent that the move clears reads the boards of its
    // blockers as they were before the move.
    if let ItemId::Task(task) = id {
        m.remember_dependent_boards(task)?;
    }
    let sql = "UPDATE @.boards SET next_number=next_number+1 WHERE id=$1 RETURNING next_number-1";
    let number = unsigned(col(&m.c.row(sql, &[&to_board.to_string()])?, 0)?)?;
    let (item_text, source_text) = (id.to_string(), source.id.to_string());
    m.c.exec(
        "INSERT INTO @.item_aliases(board_id,number,item_id) VALUES($1,$2,$3)",
        &[&source_text, &integer(detail.card.number)?, &item_text],
    )?;
    let key = detail.card.key.as_ref().map(board_core::ItemKey::as_str);
    if let Some(key) = key {
        m.c.exec(
            "INSERT INTO @.item_key_aliases(board_id,key,item_id) VALUES($1,$2,$3) \
             ON CONFLICT(board_id,key) DO NOTHING",
            &[&source_text, &key, &item_text],
        )?;
    }
    m.c.exec(
        "UPDATE @.items SET board_id=$2,number=$3,key=$4,milestone_id=NULL WHERE id=$1",
        &[&item_text, &to_board.to_string(), &integer(number)?, &key],
    )?;
    m.c.exec(
        "UPDATE @.item_waits SET board_id=$2,item_number=$3 WHERE item_id=$1 AND state='active'",
        &[&item_text, &to_board.to_string(), &integer(number)?],
    )?;
    let original = detail.card.labels.clone();
    let (mapped, dropped_labels) = map_labels(m, to_board, &original)?;
    let old_project = detail.card.project_id.map(ItemId::from);
    let old_parent = detail.card.parent_id.map(ItemId::from);
    let new_project = to_project.map(ItemId::from);
    let (old_open, new_open) = (
        is_open(&mut m.c, detail.card.status_id)?,
        to_status.category != StatusCategory::Done,
    );
    let mut snap =
        |id: Option<ItemId>, board: BoardId| id.map(|id| snapshot(&mut m.c, id, board)).transpose();
    let cleared = ClearedItemAssociations {
        project: snap(old_project, source.id)?,
        parent: snap(old_parent, source.id)?,
    };
    let old_project_on_target = snap(old_project, to_board)?;
    let new_project_on_source = snap(new_project, source.id)?;
    let new_project_on_target = snap(new_project, to_board)?;
    let old_parent_on_target = snap(old_parent, to_board)?;
    for (counted, delta, open) in [
        (old_project, -1, -i64::from(old_open)),
        (new_project, 1, i64::from(new_open)),
        (old_parent, -1, -i64::from(old_open)),
    ] {
        if let Some(counted) = counted {
            counter(m, counted, delta, open)?;
        }
    }
    let card = &mut detail.card;
    card.board_id = to_board;
    card.number = number;
    card.status_id = to_status.id;
    card.project_id = to_project;
    card.parent_id = None;
    card.labels.clone_from(&mapped);
    // An estimate off the target board's scale is cleared; the changes say so.
    if card
        .estimate
        .is_some_and(|e| !target.estimate_scale.accepts(e))
    {
        card.estimate = None;
    }
    detail.card.rank = rank(
        m,
        to_board,
        to_status.id,
        Position::Bottom,
        Some(&before.card),
    )?;
    let card = &mut detail.card;
    card.status_changed_at = m.ctx.now;
    card.completed_at = match (source_status.category, to_status.category) {
        (StatusCategory::Done, StatusCategory::Done) => before.card.completed_at,
        (_, StatusCategory::Done) => Some(m.ctx.now),
        _ => None,
    };
    // A task that leaves the done category loses its duplicate relation.
    let unlinked = if new_open && !old_open {
        detail.card.owner_assigned_at = detail.card.owner.as_ref().map(|_| m.ctx.now);
        super::relations::clear_duplicate(m, &mut detail)?
    } else {
        None
    };
    let cleared_milestone = detail.card.milestone.take().map(|ms| ms.id);
    changed(m, &before, &mut detail, true)?;
    if old_open != new_open {
        deps::refresh(m, &[source.id, to_board], &[(id, unlinked.as_ref())])?;
    }
    let to = ItemBoardPosition {
        board_id: to_board,
        slug: target.slug.clone(),
        number,
    };
    #[rustfmt::skip]
    let mut departure = vec![ItemChange::Board { from: from.clone(), to: to.clone() }];
    departure.extend(
        status_change(&mut m.c, before.card.status_id, detail.card.status_id)?.unwrap_or_default(),
    );
    let mut arrival = departure.clone();
    #[rustfmt::skip]
    let links = [
        (before.card.project_id != detail.card.project_id).then(|| (
            ItemChange::ProjectId { from: cleared.project.clone(), to: new_project_on_source },
            ItemChange::ProjectId { from: old_project_on_target, to: new_project_on_target },
        )),
        cleared_milestone.map(|from| (
            ItemChange::MilestoneId { from: Some(from), to: None },
            ItemChange::MilestoneId { from: Some(from), to: None },
        )),
        before.card.parent_id.is_some().then(|| (
            ItemChange::ParentId { from: cleared.parent.clone(), to: None },
            ItemChange::ParentId { from: old_parent_on_target, to: None },
        )),
    ];
    for (leaving, arriving) in links.into_iter().flatten() {
        departure.push(leaving);
        arrival.push(arriving);
    }
    let (estimate, mut shared) = (before.card.estimate, Vec::new());
    if estimate != detail.card.estimate {
        shared.push(ItemChange::Estimate {
            from: estimate,
            to: detail.card.estimate,
        });
    }
    if !mapped.is_empty() || !original.is_empty() {
        let mut labels = |ids: &[board_core::LabelId]| -> Result<Vec<_>> {
            ids.iter().map(|l| label_snapshot(&mut m.c, *l)).collect()
        };
        shared.push(ItemChange::Labels {
            added: labels(&mapped)?,
            removed: labels(&original)?,
        });
    }
    shared.extend(transition_changes(None, unlinked.as_ref()).unwrap_or_default());
    departure.extend(shared.iter().cloned());
    arrival.extend(shared);
    #[rustfmt::skip]
    let body = |departs: bool, changes| EventBody::ItemBoardChanged {
        item: detail.card.clone(), departure: departs, from: from.clone(), to: to.clone(),
        message: message.clone(), changes,
    };
    let (leave, arrive) = (body(true, departure), body(false, arrival));
    emit_in(m, (source.id, id), leave, before.card.project_id)?;
    // The arrival notices read the task as it was before the move; the
    // departure has none.
    m.expect_notice((id, EventKind::ItemBoardChanged), Notice::before(&before));
    emit(m, to_board, id, arrive)?;
    // The duplicates of the task name its new board and number.
    let rows = m.c.rows(
        "SELECT a FROM @.item_relations WHERE kind='duplicates' AND b=$1 ORDER BY a",
        &[&item_text],
    )?;
    for row in rows {
        let duplicate: ItemId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        let mut t = load(&mut m.c, duplicate, "duplicate task")?;
        #[rustfmt::skip]
        let pointer = DuplicateOf { id, board_id: to_board, number };
        if t.card.duplicate_of == Some(pointer) {
            continue;
        }
        let before = t.clone();
        t.card.duplicate_of = Some(pointer);
        changed(m, &before, &mut t, false)?;
        #[rustfmt::skip]
        let body = EventBody::ItemUpdated {
            item: t.card.clone(), fields: vec!["duplicate_of".to_owned()], changes: Some(Vec::new()),
            dependency_recount_boards: Vec::new(),
        };
        emit(m, t.card.board_id, duplicate, body)?;
    }
    Ok(ItemBoardMoved {
        item: detail.card,
        from: ItemBoardSource {
            board_id: source.id,
            number: from.number,
        },
        dropped_labels,
        cleared,
        joined,
    })
}
