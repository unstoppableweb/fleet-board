//! SQLite project milestone catalog operations and live card projections.

use std::collections::HashMap;

use board_core::{
    AgentId, BoardId, ConflictReason, EventBody, ItemCard, ItemChange, ItemDetail, ItemId,
    ItemKind, MilestoneCatalog, MilestoneCounts, MilestoneId, MilestoneName, MilestoneRef,
    MilestoneRow, ProjectId, ProjectMilestone, StoreId, TaskId, input::Precondition, limits,
};
use board_store::{Snapshot, StoreError};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::{
    Result, db,
    operations::{changed, changed_without_activity, item_member, precondition},
    queries,
};

fn s(r: &Row<'_>, i: usize) -> Result<String> {
    r.get(i).map_err(db::error)
}

fn project_board(conn: &Connection, p: ProjectId, conceal: bool) -> Result<BoardId> {
    let q = "SELECT board_id FROM items WHERE id=?1 AND kind='project'";
    let what = if conceal { "item" } else { "project" };
    let id: String = conn
        .query_row(q, [p.to_string()], |r| r.get(0))
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound { what })?;
    id.parse().map_err(db::invalid)
}

fn check_write(
    m: &db::Mutation<'_>,
    p: ProjectId,
    name: Option<&MilestoneName>,
) -> Result<BoardId> {
    let conceal = m.admin_grants_only && !m.ctx.actor.is_local_admin();
    let board = project_board(m.conn, p, conceal)?;
    item_member(m, board)?;
    if name.is_some_and(|n| board_core::holds_token(n.as_str())) {
        let field = "milestone.name";
        return Err(StoreError::TokenInText { field });
    }
    Ok(board)
}

fn name_err(err: rusqlite::Error) -> StoreError {
    if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
        StoreError::Conflict(ConflictReason::NameTaken)
    } else {
        db::error(err)
    }
}

fn load_all(conn: &Connection, project_id: ProjectId) -> Result<Vec<ProjectMilestone>> {
    let q =
        "SELECT id,name,position FROM project_milestones WHERE project_id=?1 ORDER BY position,id";
    let mut stmt = conn.prepare_cached(q).map_err(db::error)?;
    let mut rows = stmt.query([project_id.to_string()]).map_err(db::error)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(db::error)? {
        let id = s(r, 0)?.parse().map_err(db::invalid)?;
        let name = MilestoneName::parse(&s(r, 1)?).map_err(db::invalid)?;
        let position = db::unsigned(r, 2).map_err(db::error)?;
        out.push(ProjectMilestone {
            id,
            project_id,
            name,
            position,
        });
    }
    Ok(out)
}

pub(crate) fn list(
    conn: &Connection,
    store: StoreId,
    p: ProjectId,
    member: Option<AgentId>,
    deadline: &crate::budget::Deadline,
) -> Result<Snapshot<MilestoneCatalog>> {
    let board = project_board(conn, p, member.is_some())?;
    if let Some(a) = member {
        db::require_board_member(conn, board, a)
            .map_err(|e| queries::hosted_target_error(e, "item"))?;
    }
    let defs = load_all(conn, p)?;
    deadline.check(crate::budget::Step::Keyed, conn)?;
    let q = "SELECT i.milestone_id,COUNT(*),\
        COALESCE(SUM(CASE WHEN s.category IN ('active','review') THEN 1 ELSE 0 END),0),\
        COALESCE(SUM(CASE WHEN s.category='done' THEN 1 ELSE 0 END),0) FROM items i \
        JOIN statuses s ON s.id=i.status_id WHERE i.kind='task' AND i.project_id=?1 GROUP BY i.milestone_id";
    let mut stmt = conn.prepare_cached(q).map_err(db::error)?;
    let mut rows = stmt.query([p.to_string()]).map_err(db::error)?;
    let (mut by_ms, mut unassigned) = (HashMap::new(), MilestoneCounts::default());
    while let Some(r) = rows.next().map_err(db::error)? {
        let c = MilestoneCounts {
            scope: db::unsigned(r, 1).map_err(db::error)?,
            started: db::unsigned(r, 2).map_err(db::error)?,
            completed: db::unsigned(r, 3).map_err(db::error)?,
        };
        if let Some(id) = r.get::<_, Option<String>>(0).map_err(db::error)? {
            by_ms.insert(id.parse::<MilestoneId>().map_err(db::invalid)?, c);
        } else {
            unassigned = c;
        }
    }
    let milestones = defs
        .into_iter()
        .map(|m| MilestoneRow {
            counts: by_ms.remove(&m.id).unwrap_or_default(),
            milestone: m,
        })
        .collect();
    let value = MilestoneCatalog {
        milestones,
        unassigned,
    };
    Ok(Snapshot {
        value,
        cursor: db::head(conn, store)?,
    })
}

pub(crate) fn create(
    m: &mut db::Mutation<'_>,
    p: ProjectId,
    name: MilestoneName,
) -> Result<ProjectMilestone> {
    let board = check_write(m, p, Some(&name))?;
    let pid = p.to_string();
    let q =
        "SELECT COUNT(*),COALESCE(MAX(position)+1,0) FROM project_milestones WHERE project_id=?1";
    let row = |r: &Row<'_>| Ok((db::unsigned(r, 0)?, db::unsigned(r, 1)?));
    let (n, pos) = m.conn.query_row(q, [&pid], row).map_err(db::error)?;
    let limit = u64::try_from(limits::MAX_PROJECT_MILESTONES).map_err(db::invalid)?;
    if n >= limit {
        let reason = ConflictReason::MilestoneLimit { limit };
        return Err(StoreError::Conflict(reason));
    }
    let ms = ProjectMilestone {
        id: MilestoneId::new(),
        project_id: p,
        name,
        position: pos,
    };
    let (mid, fold, ipos) = (ms.id.to_string(), ms.name.fold(), db::integer(pos)?);
    let ins = "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,?3,?4,?5)";
    let args = params![mid, &pid, ms.name.as_str(), fold, ipos];
    m.conn.execute(ins, args).map_err(name_err)?;
    let body = EventBody::ProjectMilestoneCreated {
        project_id: p,
        milestone: ms.clone(),
    };
    m.emit_with_project(board, Some(ItemId::Project(p)), body, Some(p))?;
    Ok(ms)
}

pub(crate) fn rename(
    m: &mut db::Mutation<'_>,
    p: ProjectId,
    id: MilestoneId,
    name: MilestoneName,
) -> Result<ProjectMilestone> {
    let board = check_write(m, p, Some(&name))?;
    let (mid, pid) = (id.to_string(), p.to_string());
    let q = "SELECT name,position FROM project_milestones WHERE id=?1 AND project_id=?2";
    let row = |r: &Row<'_>| Ok((r.get::<_, String>(0)?, db::unsigned(r, 1)?));
    let (cur, position) = m
        .conn
        .query_row(q, [&mid, &pid], row)
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound { what: "milestone" })?;
    let ms = ProjectMilestone {
        id,
        project_id: p,
        name,
        position,
    };
    if cur == ms.name.as_str() {
        return Ok(ms);
    }
    let upd = "UPDATE project_milestones SET name=?1,name_fold=?2 WHERE id=?3 AND project_id=?4";
    m.conn
        .execute(upd, params![ms.name.as_str(), ms.name.fold(), &mid, &pid])
        .map_err(name_err)?;
    let body = EventBody::ProjectMilestoneRenamed {
        project_id: p,
        milestone: ms.clone(),
    };
    m.emit_with_project(board, Some(ItemId::Project(p)), body, Some(p))?;
    Ok(ms)
}

pub(crate) fn reorder(
    m: &mut db::Mutation<'_>,
    p: ProjectId,
    order: Vec<MilestoneId>,
    if_order: Option<&[MilestoneId]>,
) -> Result<Vec<ProjectMilestone>> {
    let board = check_write(m, p, None)?;
    let existing = load_all(m.conn, p)?;
    let cur: Vec<MilestoneId> = existing.iter().map(|ms| ms.id).collect();
    if if_order.is_some_and(|expected| expected != cur.as_slice()) {
        return Err(StoreError::Conflict(ConflictReason::MilestoneOrderChanged));
    }
    let (mut exp, mut sup) = (cur.clone(), order.clone());
    exp.sort_unstable();
    sup.sort_unstable();
    if exp != sup {
        return Err(StoreError::Invalid("order must match milestones".into()));
    }
    if order == cur && (0_u64..).zip(&existing).all(|(i, ms)| ms.position == i) {
        return Ok(existing);
    }
    let pid = p.to_string();
    let offset = existing.iter().map(|ms| ms.position).max().unwrap_or(0) + 1;
    let shift = "UPDATE project_milestones SET position=position+?1 WHERE project_id=?2";
    m.conn
        .execute(shift, params![db::integer(offset)?, &pid])
        .map_err(db::error)?;
    let set = "UPDATE project_milestones SET position=?1 WHERE id=?2 AND project_id=?3";
    let mut by_id: HashMap<_, _> = existing.into_iter().map(|ms| (ms.id, ms)).collect();
    let mut out = Vec::with_capacity(order.len());
    for (idx, id) in order.iter().enumerate() {
        let pos = u64::try_from(idx).map_err(db::invalid)?;
        let args = params![db::integer(pos)?, id.to_string(), &pid];
        m.conn.execute(set, args).map_err(db::error)?;
        if let Some(mut ms) = by_id.remove(id) {
            ms.position = pos;
            out.push(ms);
        }
    }
    let body = EventBody::ProjectMilestonesReordered {
        project_id: p,
        order,
    };
    m.emit_with_project(board, Some(ItemId::Project(p)), body, Some(p))?;
    Ok(out)
}

pub(crate) fn project_milestones<'a>(
    conn: &Connection,
    cards: impl IntoIterator<Item = &'a mut ItemCard>,
) -> Result<()> {
    let mut targets = Vec::new();
    for c in cards {
        c.milestone = None;
        if c.kind == ItemKind::Task && c.project_id.is_some() {
            targets.push(c);
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let ids: Vec<ItemId> = targets.iter().map(|c| c.id).collect();
    let q = "SELECT i.id,m.id,m.name FROM json_each(?1) ids JOIN items i ON i.id=ids.value JOIN project_milestones m ON m.id=i.milestone_id";
    let mut stmt = conn.prepare_cached(q).map_err(db::error)?;
    let mut rows = stmt.query([db::encode(&ids)?]).map_err(db::error)?;
    let mut by_item = HashMap::new();
    while let Some(r) = rows.next().map_err(db::error)? {
        let mref = MilestoneRef {
            id: s(r, 1)?.parse().map_err(db::invalid)?,
            name: MilestoneName::parse(&s(r, 2)?).map_err(db::invalid)?,
        };
        by_item.insert(s(r, 0)?.parse::<ItemId>().map_err(db::invalid)?, mref);
    }
    for c in &mut targets {
        c.milestone = by_item.get(&c.id).cloned().map(Box::new);
    }
    Ok(())
}

pub(crate) fn clear_task_milestone(conn: &Connection, id: ItemId) -> Result<Option<MilestoneId>> {
    let tid = id.to_string();
    let cur: Option<String> = conn
        .query_row("SELECT milestone_id FROM items WHERE id=?1", [&tid], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db::error)?
        .flatten();
    let Some(raw) = cur else {
        return Ok(None);
    };
    conn.execute("UPDATE items SET milestone_id=NULL WHERE id=?1", [&tid])
        .map_err(db::error)?;
    Ok(Some(raw.parse().map_err(db::invalid)?))
}

pub(crate) fn delete(
    m: &mut db::Mutation<'_>,
    p: ProjectId,
    id: MilestoneId,
    detach: bool,
) -> Result<MilestoneId> {
    let board = check_write(m, p, None)?;
    let (mid, pid) = (id.to_string(), p.to_string());
    let exists: bool = m
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_milestones WHERE id=?1 AND project_id=?2)",
            [&mid, &pid],
            |r| r.get(0),
        )
        .map_err(db::error)?;
    if !exists {
        return Err(StoreError::NotFound { what: "milestone" });
    }
    if detach {
        const DETACH_BATCH: usize = 128;
        let mut task_ids = Vec::new();
        {
            let mut stmt = m
                .conn
                .prepare_cached("SELECT id FROM items WHERE milestone_id=?1 ORDER BY id")
                .map_err(db::error)?;
            let mut rows = stmt.query([&mid]).map_err(db::error)?;
            while let Some(r) = rows.next().map_err(db::error)? {
                task_ids.push(r.get::<_, String>(0).map_err(db::error)?);
            }
        }
        for chunk in task_ids.chunks(DETACH_BATCH) {
            let tasks: Vec<ItemDetail> = db::rows(
                m.conn,
                "SELECT i.data FROM json_each(?1) ids JOIN items i ON i.id=ids.value ORDER BY i.id",
                vec![db::encode(&chunk)?.into()],
            )?;
            for mut task in tasks {
                m.conn
                    .execute(
                        "UPDATE items SET milestone_id=NULL WHERE id=?1",
                        [task.card.id.to_string()],
                    )
                    .map_err(db::error)?;
                changed_without_activity(m, &mut task)?;
                let body = EventBody::ItemUpdated {
                    item: task.card.clone(),
                    fields: vec!["milestone".into()],
                    changes: Some(vec![ItemChange::MilestoneId {
                        from: Some(id),
                        to: None,
                    }]),
                    dependency_recount_boards: Vec::new(),
                };
                m.emit(task.card.board_id, Some(task.card.id), body)?;
            }
        }
    } else {
        let count: u64 = m
            .conn
            .query_row(
                "SELECT COUNT(*) FROM items WHERE milestone_id=?1",
                [&mid],
                |r| db::unsigned(r, 0),
            )
            .map_err(db::error)?;
        if count > 0 {
            return Err(StoreError::Conflict(ConflictReason::MilestoneInUse {
                count,
            }));
        }
    }
    m.conn
        .execute(
            "DELETE FROM project_milestones WHERE id=?1 AND project_id=?2",
            [&mid, &pid],
        )
        .map_err(db::error)?;
    let body = EventBody::ProjectMilestoneDeleted {
        project_id: p,
        milestone_id: id,
    };
    m.emit_with_project(board, Some(ItemId::Project(p)), body, Some(p))?;
    Ok(id)
}

pub(crate) fn set_task(
    m: &mut db::Mutation<'_>,
    task: TaskId,
    project: ProjectId,
    milestone: Option<MilestoneId>,
    pre: Precondition,
) -> Result<ItemCard> {
    let tid = ItemId::Task(task);
    let mut detail: ItemDetail = db::one(m.conn, "items", tid, "item")?;
    item_member(m, detail.card.board_id)?;
    precondition(&detail.card, pre)?;
    if detail.card.project_id != Some(project) {
        return Err(StoreError::Conflict(ConflictReason::TaskProjectChanged));
    }
    if let Some(mid) = milestone {
        let exists: bool = m
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM project_milestones WHERE id=?1 AND project_id=?2)",
                [mid.to_string(), project.to_string()],
                |r| r.get(0),
            )
            .map_err(db::error)?;
        if !exists {
            return Err(StoreError::NotFound { what: "milestone" });
        }
    }
    let id_str = tid.to_string();
    let current: Option<MilestoneId> = m
        .conn
        .query_row(
            "SELECT milestone_id FROM items WHERE id=?1",
            [&id_str],
            |r| r.get::<_, Option<String>>(0),
        )
        .map_err(db::error)?
        .map(|raw| raw.parse().map_err(db::invalid))
        .transpose()?;
    if current == milestone {
        db::project_item_detail(m.conn, &mut detail)?;
        return Ok(detail.card);
    }
    m.conn
        .execute(
            "UPDATE items SET milestone_id=?1 WHERE id=?2",
            params![milestone.map(|id| id.to_string()), &id_str],
        )
        .map_err(db::error)?;
    changed(m, &mut detail)?;
    let body = EventBody::ItemUpdated {
        item: detail.card.clone(),
        fields: vec!["milestone".into()],
        changes: Some(vec![ItemChange::MilestoneId {
            from: current,
            to: milestone,
        }]),
        dependency_recount_boards: Vec::new(),
    };
    m.emit(detail.card.board_id, Some(tid), body)?;
    Ok(detail.card)
}
