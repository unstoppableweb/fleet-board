use std::collections::HashMap;

use board_core::{
    AgentId, BoardId, ConflictReason, EventBody, ItemCard, ItemChange, ItemId, ItemKind,
    MilestoneCatalog, MilestoneCounts, MilestoneId, MilestoneName, MilestoneRef, MilestoneRow,
    ProjectId, ProjectMilestone, StoreId, TaskId, input::Precondition, limits,
};
use board_store::{Snapshot, StoreError};

use super::{changed, emit, emit_in, load, member, precondition, read::hidden};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, head, integer, invalid, json_error, unsigned},
    ops::require_member,
};

fn u(r: &postgres::Row, i: usize) -> Result<u64> {
    unsigned(col::<i64>(r, i)?)
}

fn project_board(c: &mut Conn<'_, '_>, p: ProjectId, conceal: bool) -> Result<BoardId> {
    let what = if conceal { "item" } else { "project" };
    let sql = "SELECT board_id FROM @.items WHERE id=$1 AND kind='project'";
    let row = c
        .opt(sql, &[&p.to_string()])?
        .ok_or(StoreError::NotFound { what })?;
    col::<&str>(&row, 0)?.parse().map_err(invalid)
}

fn check_write(m: &mut Mutation<'_, '_>, p: ProjectId, name: Option<&str>) -> Result<BoardId> {
    let conceal = m.admin_grants_only && !m.ctx.actor.is_local_admin();
    let board = project_board(&mut m.c, p, conceal)?;
    member(m, board, if conceal { "item" } else { "project" })?;
    if name.is_some_and(board_core::holds_token) {
        return Err(StoreError::TokenInText {
            field: "milestone.name",
        });
    }
    Ok(board)
}

fn check_unique(c: &mut Conn<'_, '_>, pid: &str, fold: &str, skip: Option<&str>) -> Result<()> {
    let sql = "SELECT EXISTS(SELECT 1 FROM @.project_milestones \
        WHERE project_id=$1 AND name_fold=$2 AND ($3::text IS NULL OR id<>$3))";
    if c.flag(sql, &[&pid, &fold, &skip])? {
        return Err(StoreError::Conflict(ConflictReason::NameTaken));
    }
    Ok(())
}

fn load_all(c: &mut Conn<'_, '_>, project_id: ProjectId) -> Result<Vec<ProjectMilestone>> {
    let sql = "SELECT id,name,position FROM @.project_milestones WHERE project_id=$1 ORDER BY position,id";
    c.rows(sql, &[&project_id.to_string()])?
        .iter()
        .map(|r| {
            let id = col::<&str>(r, 0)?.parse().map_err(invalid)?;
            let name = MilestoneName::parse(col::<&str>(r, 1)?).map_err(invalid)?;
            #[rustfmt::skip]
            return Ok(ProjectMilestone { id, project_id, name, position: u(r, 2)? });
        })
        .collect()
}

pub(in crate::store) fn list_project_milestones(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    p: ProjectId,
    member_id: Option<AgentId>,
) -> Result<Snapshot<MilestoneCatalog>> {
    let board = project_board(c, p, member_id.is_some())?;
    if let Some(a) = member_id {
        require_member(c, board, a).map_err(hidden)?;
    }
    let defs = load_all(c, p)?;
    let sql = "SELECT i.milestone_id,COUNT(*)::bigint,\
        COALESCE(SUM(CASE WHEN s.category IN ('active','review') THEN 1 ELSE 0 END),0)::bigint,\
        COALESCE(SUM(CASE WHEN s.category='done' THEN 1 ELSE 0 END),0)::bigint \
        FROM @.items i JOIN @.statuses s ON s.id=i.status_id \
        WHERE i.kind='task' AND i.project_id=$1 GROUP BY i.milestone_id";
    let (mut by_ms, mut unassigned) = (HashMap::new(), MilestoneCounts::default());
    for r in &c.rows(sql, &[&p.to_string()])? {
        #[rustfmt::skip]
        let counts = MilestoneCounts { scope: u(r, 1)?, started: u(r, 2)?, completed: u(r, 3)? };
        if let Some(id) = col::<Option<&str>>(r, 0)? {
            by_ms.insert(id.parse::<MilestoneId>().map_err(invalid)?, counts);
        } else {
            unassigned = counts;
        }
    }
    let milestones = defs
        .into_iter()
        .map(|milestone| {
            let counts = by_ms.remove(&milestone.id).unwrap_or_default();
            MilestoneRow { milestone, counts }
        })
        .collect();
    #[rustfmt::skip]
    let value = MilestoneCatalog { milestones, unassigned };
    #[rustfmt::skip]
    return Ok(Snapshot { value, cursor: head(c, store)? });
}

pub(in crate::store) fn create_project_milestone(
    m: &mut Mutation<'_, '_>,
    (p, name): (ProjectId, MilestoneName),
) -> Result<ProjectMilestone> {
    let board = check_write(m, p, Some(name.as_str()))?;
    let pid = p.to_string();
    let sql = "SELECT COUNT(*)::bigint,COALESCE(MAX(position)+1,0)::bigint \
        FROM @.project_milestones WHERE project_id=$1";
    let row = m.c.row(sql, &[&pid])?;
    let (n, position) = (u(&row, 0)?, u(&row, 1)?);
    let limit = u64::try_from(limits::MAX_PROJECT_MILESTONES).map_err(invalid)?;
    if n >= limit {
        return Err(StoreError::Conflict(ConflictReason::MilestoneLimit {
            limit,
        }));
    }
    let fold = name.fold();
    check_unique(&mut m.c, &pid, &fold, None)?;
    #[rustfmt::skip]
    let ms = ProjectMilestone { id: MilestoneId::new(), project_id: p, name, position };
    let (mid, ipos) = (ms.id.to_string(), integer(position)?);
    let ins = "INSERT INTO @.project_milestones(id,project_id,name,name_fold,position) VALUES($1,$2,$3,$4,$5)";
    m.c.exec(ins, &[&mid, &pid, &ms.name.as_str(), &fold, &ipos])?;
    #[rustfmt::skip]
    let ev = EventBody::ProjectMilestoneCreated { project_id: p, milestone: ms.clone() };
    emit_in(m, (board, ItemId::Project(p)), ev, Some(p))?;
    Ok(ms)
}

pub(in crate::store) fn rename_project_milestone(
    m: &mut Mutation<'_, '_>,
    (p, id, name): (ProjectId, MilestoneId, MilestoneName),
) -> Result<ProjectMilestone> {
    let board = check_write(m, p, Some(name.as_str()))?;
    let (mid, pid) = (id.to_string(), p.to_string());
    let sql = "SELECT name,position FROM @.project_milestones WHERE id=$1 AND project_id=$2";
    let row =
        m.c.opt(sql, &[&mid, &pid])?
            .ok_or(StoreError::NotFound { what: "milestone" })?;
    let (cur, position) = (col::<String>(&row, 0)?, u(&row, 1)?);
    #[rustfmt::skip]
    let ms = ProjectMilestone { id, project_id: p, name, position };
    if cur == ms.name.as_str() {
        return Ok(ms);
    }
    let fold = ms.name.fold();
    check_unique(&mut m.c, &pid, &fold, Some(&mid))?;
    let upd = "UPDATE @.project_milestones SET name=$1,name_fold=$2 WHERE id=$3 AND project_id=$4";
    m.c.exec(upd, &[&ms.name.as_str(), &fold, &mid, &pid])?;
    #[rustfmt::skip]
    let ev = EventBody::ProjectMilestoneRenamed { project_id: p, milestone: ms.clone() };
    emit_in(m, (board, ItemId::Project(p)), ev, Some(p))?;
    Ok(ms)
}

pub(in crate::store) fn reorder_project_milestones(
    m: &mut Mutation<'_, '_>,
    (p, order, if_order): (ProjectId, Vec<MilestoneId>, Option<Vec<MilestoneId>>),
) -> Result<Vec<ProjectMilestone>> {
    let board = check_write(m, p, None)?;
    let existing = load_all(&mut m.c, p)?;
    let cur: Vec<MilestoneId> = existing.iter().map(|ms| ms.id).collect();
    if if_order.as_deref().is_some_and(|exp| exp != cur.as_slice()) {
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
    let offset = integer(existing.iter().map(|ms| ms.position).max().unwrap_or(0) + 1)?;
    let shift = "UPDATE @.project_milestones SET position=position+$1 WHERE project_id=$2";
    m.c.exec(shift, &[&offset, &pid])?;
    let mut by_id: HashMap<_, _> = existing.into_iter().map(|ms| (ms.id, ms)).collect();
    let (mut ids, mut pos_v, mut out) = (Vec::new(), Vec::new(), Vec::new());
    for (idx, id) in order.iter().enumerate() {
        let pos = u64::try_from(idx).map_err(invalid)?;
        ids.push(id.to_string());
        pos_v.push(integer(pos)?);
        if let Some(mut ms) = by_id.remove(id) {
            ms.position = pos;
            out.push(ms);
        }
    }
    let set = "UPDATE @.project_milestones m SET position=u.pos \
        FROM unnest($1::text[],$2::int8[]) AS u(id,pos) WHERE m.id=u.id AND m.project_id=$3";
    m.c.exec(set, &[&ids, &pos_v, &pid])?;
    #[rustfmt::skip]
    let ev = EventBody::ProjectMilestonesReordered { project_id: p, order };
    emit_in(m, (board, ItemId::Project(p)), ev, Some(p))?;
    Ok(out)
}

pub(in crate::store) fn set_task_milestone(
    m: &mut Mutation<'_, '_>,
    (task, project, milestone, pre): (TaskId, ProjectId, Option<MilestoneId>, Precondition),
) -> Result<ItemCard> {
    let tid = ItemId::Task(task);
    let mut detail = load(&mut m.c, tid, "item")?;
    member(m, detail.card.board_id, "item")?;
    precondition(&detail.card, pre)?;
    if detail.card.project_id != Some(project) {
        return Err(StoreError::Conflict(ConflictReason::TaskProjectChanged));
    }
    if let Some(mid) = milestone {
        let sql = "SELECT EXISTS(SELECT 1 FROM @.project_milestones WHERE id=$1 AND project_id=$2)";
        if !m.c.flag(sql, &[&mid.to_string(), &project.to_string()])? {
            return Err(StoreError::NotFound { what: "milestone" });
        }
    }
    let id_str = tid.to_string();
    let cur =
        m.c.opt("SELECT milestone_id FROM @.items WHERE id=$1", &[&id_str])?
            .and_then(|r| col::<Option<String>>(&r, 0).transpose())
            .transpose()?
            .map(|raw| raw.parse::<MilestoneId>().map_err(invalid))
            .transpose()?;
    if cur == milestone {
        return Ok(detail.card);
    }
    let before = detail.clone();
    m.c.exec(
        "UPDATE @.items SET milestone_id=$1 WHERE id=$2",
        &[&milestone.map(|id| id.to_string()), &id_str],
    )?;
    changed(m, &before, &mut detail, true)?;
    #[rustfmt::skip]
    let body = EventBody::ItemUpdated {
        item: detail.card.clone(), fields: vec!["milestone".into()],
        changes: Some(vec![ItemChange::MilestoneId { from: cur, to: milestone }]),
        dependency_recount_boards: Vec::new(),
    };
    emit(m, detail.card.board_id, tid, body)?;
    Ok(detail.card)
}

fn lookup_milestones(
    c: &mut Conn<'_, '_>,
    ids: &[String],
) -> Result<HashMap<String, MilestoneRef>> {
    let sql = "SELECT i.id,m.id,m.name FROM @.items i \
        JOIN @.project_milestones m ON m.id=i.milestone_id WHERE i.id=ANY($1)";
    let mut by_item = HashMap::new();
    for r in &c.rows(sql, &[&ids])? {
        let id = col::<&str>(r, 1)?.parse().map_err(invalid)?;
        let name = MilestoneName::parse(col::<&str>(r, 2)?).map_err(invalid)?;
        by_item.insert(col::<String>(r, 0)?, MilestoneRef { id, name });
    }
    Ok(by_item)
}

pub(super) fn project_milestones<'a>(
    c: &mut Conn<'_, '_>,
    cards: impl IntoIterator<Item = &'a mut ItemCard>,
) -> Result<()> {
    let mut targets = Vec::new();
    for card in cards {
        card.milestone = None;
        if card.kind == ItemKind::Task && card.project_id.is_some() {
            targets.push(card);
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = targets.iter().map(|c| c.id.to_string()).collect();
    let by_item = lookup_milestones(c, &ids)?;
    for card in &mut targets {
        card.milestone = by_item.get(&card.id.to_string()).cloned().map(Box::new);
    }
    Ok(())
}

pub(in crate::store) fn hydrate_written_milestones(
    c: &mut Conn<'_, '_>,
    value: &mut serde_json::Value,
) -> Result<()> {
    let serde_json::Value::Object(root) = value else {
        return Ok(());
    };
    let mut ids = Vec::new();
    let mut collect = |map: &mut serde_json::Map<String, serde_json::Value>| {
        if !map.contains_key("status_id") {
            return;
        }
        map.remove("milestone");
        if map.get("kind").and_then(serde_json::Value::as_str) == Some("task")
            && map
                .get("project_id")
                .and_then(serde_json::Value::as_str)
                .is_some()
            && let Some(id) = map.get("id").and_then(serde_json::Value::as_str)
        {
            ids.push(id.to_owned());
        }
    };
    collect(root);
    for key in ["item", "canonical"] {
        if let Some(serde_json::Value::Object(inner)) = root.get_mut(key) {
            collect(inner);
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    let by_item = lookup_milestones(c, &ids)?;
    let apply = |map: &mut serde_json::Map<String, serde_json::Value>| -> Result<()> {
        if map.contains_key("status_id")
            && let Some(id) = map.get("id").and_then(serde_json::Value::as_str)
            && let Some(ms) = by_item.get(id)
        {
            map.insert(
                "milestone".into(),
                serde_json::to_value(ms).map_err(json_error)?,
            );
        }
        Ok(())
    };
    apply(root)?;
    for key in ["item", "canonical"] {
        if let Some(serde_json::Value::Object(inner)) = root.get_mut(key) {
            apply(inner)?;
        }
    }
    Ok(())
}
