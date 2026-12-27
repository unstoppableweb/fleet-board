use std::collections::BTreeSet;

use board_core::{
    BoardId, ConflictReason, EventBody, InboxEventBody, ItemChange, ItemDetail, ItemId, ItemKind,
    input::Precondition,
};
use board_store::StoreError;

use super::{
    changed, counters, deps, emit, emit_in, is_open,
    item_redaction::{Removal, Start},
    member, precondition, relations, snapshot,
};
use crate::store::{
    Mutation, Result,
    db::{col, decode, invalid, unsigned},
    favorites, inbox,
    ops::require_admin,
};

pub(in crate::store) fn delete_item(
    mutation: &mut Mutation<'_, '_>,
    (id, cascade, detach, pre): (ItemId, bool, bool, Precondition),
) -> Result<u64> {
    let item: ItemDetail = mutation.c.data("items", id, "item")?;
    member(mutation, item.card.board_id, "item")?;
    precondition(&item.card, pre)?;
    let start = Start::read(&mut mutation.c)?;
    let mut detached = Vec::new();
    if item.card.kind == ItemKind::Project {
        let tasks = mutation.c.rows(
            "SELECT data,milestone_id FROM @.items WHERE project_id=$1 ORDER BY id",
            &[&id.to_string()],
        )?;
        if !tasks.is_empty() && !detach {
            return Err(StoreError::Conflict(ConflictReason::HasTasks {
                count: u64::try_from(tasks.len()).map_err(invalid)?,
            }));
        }
        for row in tasks {
            let mut task: ItemDetail = decode(col(&row, 0)?)?;
            let cleared_milestone: Option<board_core::MilestoneId> = col::<Option<&str>>(&row, 1)?
                .map(str::parse)
                .transpose()
                .map_err(invalid)?;
            detached.push(task.card.id.to_string());
            let project = snapshot(&mut mutation.c, id, task.card.board_id)?;
            let before = task.clone();
            task.card.project_id = None;
            task.card.milestone = None;
            if cleared_milestone.is_some() {
                mutation.c.exec(
                    "UPDATE @.items SET milestone_id=NULL WHERE id=$1",
                    &[&task.card.id.to_string()],
                )?;
            }
            changed(mutation, &before, &mut task, false)?;
            let mut fields = vec!["project".to_owned()];
            let mut changes = vec![ItemChange::ProjectId {
                from: Some(project),
                to: None,
            }];
            if let Some(from) = cleared_milestone {
                fields.push("milestone".to_owned());
                changes.push(ItemChange::MilestoneId {
                    from: Some(from),
                    to: None,
                });
            }
            emit(
                mutation,
                task.card.board_id,
                task.card.id,
                EventBody::ItemUpdated {
                    item: task.card,
                    fields,
                    changes: Some(changes),
                    dependency_recount_boards: Vec::new(),
                },
            )?;
        }
    }
    let count = item.card.child_count.unwrap_or(0);
    if count > 0 && !cascade {
        return Err(StoreError::Conflict(ConflictReason::HasChildren { count }));
    }
    let tree = mutation.c.rows(
        "WITH RECURSIVE tree(id,path) AS (SELECT id, ARRAY[id] FROM @.items WHERE id=$1 \
         UNION ALL SELECT child.id,tree.path || child.id FROM @.items child \
         JOIN tree ON child.parent_id=tree.id) SELECT id FROM tree ORDER BY path || ARRAY['~']",
        &[&id.to_string()],
    )?;
    let ids = tree
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<Vec<_>>>()?;
    let removal = Removal::collect(
        &mut mutation.c,
        &ids,
        None,
        id.to_string(),
        start.with_linked(detached),
    )?;
    let deleted = ids.iter().copied().collect::<BTreeSet<_>>();
    let keys: Vec<_> = ids.iter().map(ToString::to_string).collect();
    favorites::notify_delete(mutation, &keys)?;
    let edges = deps::Removed::collect(mutation, &keys)?;
    mutation.c.exec(
        "UPDATE @.boards SET attachment_bytes=attachment_bytes-\
         (SELECT COALESCE(SUM(size),0)::bigint FROM @.attachments WHERE item_id=ANY($1)) WHERE id=$2",
        &[&keys, &item.card.board_id.to_string()],
    )?;
    for deleted_id in &ids {
        let current: ItemDetail = mutation.c.data("items", *deleted_id, "item")?;
        let card = current.card;
        relations::cleanup_for_delete(mutation, *deleted_id, &deleted)?;
        mutation.c.exec(
            "DELETE FROM @.items WHERE id=$1",
            &[&deleted_id.to_string()],
        )?;
        emit_in(
            mutation,
            (card.board_id, card.id),
            EventBody::ItemDeleted {
                item_id: card.id,
                kind: card.kind,
                project_id: card.project_id,
                status_id: card.status_id,
                version: card.version,
                parent_id: card.parent_id,
            },
            card.project_id,
        )?;
        let open = is_open(&mut mutation.c, card.status_id)?;
        counters(mutation, &card, -1, -i64::from(open))?;
    }
    edges.emit(mutation)?;
    removal.apply(mutation)?;
    u64::try_from(ids.len()).map_err(invalid)
}

pub(in crate::store) fn delete_board(
    mutation: &mut Mutation<'_, '_>,
    board: BoardId,
) -> Result<u64> {
    require_admin(mutation, board)?;
    let key = board.to_string();
    let row = mutation.c.row(
        "SELECT COUNT(*) FROM @.wiki_pages WHERE board_id=$1",
        &[&key],
    )?;
    let pages = unsigned(col(&row, 0)?)?;
    if pages != 0 {
        return Err(StoreError::Conflict(ConflictReason::WikiVaultNotEmpty {
            board,
            pages,
        }));
    }
    let start = Start::read(&mut mutation.c)?;
    let rows = mutation.c.rows(
        "SELECT id FROM @.items WHERE board_id=$1 ORDER BY id",
        &[&key],
    )?;
    let ids = rows
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<Vec<ItemId>>>()?;
    let keys: Vec<_> = ids.iter().map(ToString::to_string).collect();
    favorites::notify_delete(mutation, &keys)?;
    let edges = deps::Removed::collect(mutation, &keys)?;
    let removal = Removal::collect(&mut mutation.c, &ids, Some(board), key.clone(), start)?;
    let deleted = ids.iter().copied().collect();
    for item in &ids {
        relations::cleanup_for_delete(mutation, *item, &deleted)?;
    }
    mutation.c.exec(
        "UPDATE @.items SET milestone_id=NULL WHERE board_id=$1 AND milestone_id IS NOT NULL",
        &[&key],
    )?;
    let count = mutation
        .c
        .exec("DELETE FROM @.items WHERE board_id=$1", &[&key])?;
    edges.emit(mutation)?;
    for row in mutation.c.rows(
        "SELECT agent_id FROM @.board_members WHERE board_id=$1",
        &[&key],
    )? {
        let agent = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        mutation.deleted_board_grants.push((agent, board));
        if mutation.admin_grants_only {
            inbox::emit(mutation, agent, InboxEventBody::BoardAccessEnded {})?;
        }
    }
    mutation
        .c
        .exec("DELETE FROM @.boards WHERE id=$1", &[&key])?;
    mutation.emit(Some(board), EventBody::BoardDeleted { board_id: board })?;
    removal.apply(mutation)?;
    Ok(count)
}
