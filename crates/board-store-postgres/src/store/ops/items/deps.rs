//! Task dependencies, as in the SQLite store: one `task_deps` row per edge,
//! the counts of all and of open dependencies on the dependent's row and
//! card, and the `dependents` change of each dependency. A hosted reader
//! sees and counts the dependencies on its own boards only.

use std::collections::{BTreeMap, BTreeSet};

use board_core::{
    ActorRef, AgentId, BoardId, ClearedRelation, DependencyRef, DependencyTransfer, EventBody,
    EventKind, ItemBoard, ItemCard, ItemChange, ItemDetail, ItemId, ItemKind, ItemSnapshot,
    NotRepointed, RelatedItem, RepointReason, TaskId,
};
use board_store::StoreError;

use super::{emit_all, load, relations::related_item, snapshot};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, decode, invalid, unsigned},
    notify::Notice,
};

/// The task id of a dependency endpoint.
pub(super) fn task_id(id: ItemId) -> Result<TaskId> {
    match id {
        ItemId::Task(task) => Ok(task),
        ItemId::Project(_) => Err(StoreError::Internal(
            "task dependency references a project".into(),
        )),
    }
}

/// The dependencies of `task` and the open ones; with a `member`, those on
/// its boards only.
pub(in crate::store) fn counts(
    c: &mut Conn<'_, '_>,
    task: ItemId,
    member: Option<AgentId>,
) -> Result<(u64, u64)> {
    let row = c.row(
        "SELECT count(*),count(*) FILTER (WHERE s.category<>'done') FROM @.task_deps d \
         JOIN @.items i ON i.id=d.depends_on JOIN @.statuses s ON s.id=i.status_id \
         WHERE d.task=$1 AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM @.board_members b \
         WHERE b.board_id=i.board_id AND b.agent_id=$2))",
        &[&task.to_string(), &member.map(|m| m.to_string())],
    )?;
    Ok((unsigned(col(&row, 0)?)?, unsigned(col(&row, 1)?)?))
}

/// The dependency counts of `tasks` (with a `member`, those on its
/// boards), in one statement: a task without one has no entry.
pub(super) fn member_counts(
    c: &mut Conn<'_, '_>,
    tasks: &[ItemId],
    member: Option<AgentId>,
) -> Result<BTreeMap<ItemId, (u64, u64)>> {
    let ids: Vec<String> = tasks.iter().map(ToString::to_string).collect();
    let rows = c.rows(
        "SELECT d.task,count(*),count(*) FILTER (WHERE s.category<>'done') FROM @.task_deps d \
         JOIN @.items i ON i.id=d.depends_on JOIN @.statuses s ON s.id=i.status_id \
         WHERE d.task=ANY($1::text[]) AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM \
         @.board_members b WHERE b.board_id=i.board_id AND b.agent_id=$2)) GROUP BY d.task",
        &[&ids, &member.map(|m| m.to_string())],
    )?;
    rows.iter()
        .map(|row| {
            let task = col::<&str>(row, 0)?.parse().map_err(invalid)?;
            Ok((task, (unsigned(col(row, 1)?)?, unsigned(col(row, 2)?)?)))
        })
        .collect()
}

/// The counts of a card: none without dependencies.
pub(in crate::store) fn set_counts(card: &mut ItemCard, (count, open): (u64, u64)) {
    (card.dep_count, card.open_deps) = if count == 0 {
        (None, None)
    } else {
        (Some(count), Some(open))
    };
}

/// The tasks that `task` depends on (`forward`) or that depend on it, in
/// id order.
pub(super) fn edges(c: &mut Conn<'_, '_>, task: ItemId, forward: bool) -> Result<Vec<ItemId>> {
    let sql = if forward {
        "SELECT depends_on FROM @.task_deps WHERE task=$1 ORDER BY depends_on"
    } else {
        "SELECT task FROM @.task_deps WHERE depends_on=$1 ORDER BY task"
    };
    c.rows(sql, &[&task.to_string()])?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect()
}

/// A dependency, refused when it is not a task. A hosted caller that does
/// not hold its board sees a missing item.
fn dependency(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemDetail> {
    let item = load(&mut m.c, id, "item")?;
    if let Some(agent) = m.ctx.actor.id().filter(|_| m.admin_grants_only)
        && !m.ctx.actor.is_local_admin()
    {
        if !super::relations::Grants::new(agent).holds(&mut m.c, item.card.board_id)? {
            return Err(StoreError::NotFound { what: "item" });
        }
        let end = (item.card.board_id, id);
        if !m.checked_ends.contains(&end) {
            m.checked_ends.push(end);
        }
    }
    if item.card.kind != ItemKind::Task {
        return Err(invalid("dependencies must be tasks"));
    }
    Ok(item)
}

/// Checks every dependency endpoint of a write before the write makes any
/// change, and returns them in order. The unknown-item refusal of a hosted
/// caller comes before any lock or row change.
pub(super) fn preflight(
    m: &mut Mutation<'_, '_>,
    ids: impl IntoIterator<Item = ItemId>,
) -> Result<Vec<ItemDetail>> {
    ids.into_iter().map(|id| dependency(m, id)).collect()
}

/// Whether `task` is reachable from `dependency`.
pub(super) fn cycle(c: &mut Conn<'_, '_>, task: ItemId, dependency: ItemId) -> Result<bool> {
    c.flag(
        "WITH RECURSIVE reachable(id) AS (SELECT $1::text COLLATE \"C\" UNION \
         SELECT d.depends_on FROM @.task_deps d JOIN reachable r ON d.task=r.id) \
         SELECT EXISTS(SELECT 1 FROM reachable WHERE id=$2)",
        &[&dependency.to_string(), &task.to_string()],
    )
}

/// Whether `task` is in the closure of `dependency` among `tasks`. The
/// closure is read at the first call, and the next calls reuse it.
fn in_closure(
    c: &mut Conn<'_, '_>,
    closure: &mut Option<BTreeSet<ItemId>>,
    (dependency, tasks): (ItemId, &[ItemId]),
    task: ItemId,
) -> Result<bool> {
    if closure.is_none() {
        *closure = Some(reachable_from(c, dependency, tasks)?);
    }
    Ok(closure.as_ref().is_some_and(|set| set.contains(&task)))
}

/// The tasks of `tasks` that are reachable from `dependency`, itself
/// included, in one statement.
fn reachable_from(
    c: &mut Conn<'_, '_>,
    dependency: ItemId,
    tasks: &[ItemId],
) -> Result<BTreeSet<ItemId>> {
    if tasks.is_empty() {
        return Ok(BTreeSet::new());
    }
    let ids: Vec<String> = tasks.iter().map(ToString::to_string).collect();
    c.rows(
        "WITH RECURSIVE reachable(id) AS (SELECT $1::text COLLATE \"C\" UNION \
         SELECT d.depends_on FROM @.task_deps d JOIN reachable r ON d.task=r.id) \
         SELECT id FROM reachable WHERE id=ANY($2::text[])",
        &[&dependency.to_string(), &ids],
    )?
    .iter()
    .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
    .collect()
}

/// Refuses `additional` dependents past the bound of a dependency. The
/// bound counts the dependents on every board, so a hosted caller's refusal
/// names no count.
pub(super) fn capacity(
    m: &mut Mutation<'_, '_>,
    dependency: ItemId,
    additional: usize,
) -> Result<()> {
    let sql = "SELECT count(*) FROM @.task_deps WHERE depends_on=$1";
    let count = unsigned(col(&m.c.row(sql, &[&dependency.to_string()])?, 0)?)?;
    let limit = board_core::limits::MAX_DEPENDENTS;
    if count + u64::try_from(additional).map_err(invalid)?
        > u64::try_from(limit).map_err(invalid)?
    {
        if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
            return Err(invalid("dependency cannot take more dependents"));
        }
        return Err(invalid(format!("dependency already blocks {limit} tasks")));
    }
    Ok(())
}

/// Adds or removes one edge.
pub(super) fn link(
    c: &mut Conn<'_, '_>,
    task: ItemId,
    dependency: ItemId,
    add: bool,
) -> Result<()> {
    let sql = if add {
        "INSERT INTO @.task_deps(task,depends_on) VALUES($1,$2)"
    } else {
        "DELETE FROM @.task_deps WHERE task=$1 AND depends_on=$2"
    };
    c.exec(sql, &[&task.to_string(), &dependency.to_string()])
        .map(drop)
}

/// Writes the counts and stored copies of an item, as a new version with
/// `version`. No child row of the item is written.
fn write(m: &mut Mutation<'_, '_>, t: &mut ItemDetail, version: bool) -> Result<()> {
    if version {
        super::bump(m, t);
    }
    super::write_rows(&mut m.c, std::slice::from_ref(t))
}

type Changes = BTreeMap<ItemId, (Vec<ItemSnapshot>, Vec<ItemSnapshot>)>;

pub(super) struct Removed {
    dependents: BTreeMap<ItemId, Vec<ItemSnapshot>>,
    dependencies: Changes,
}

impl Removed {
    pub(super) fn collect(mutation: &mut Mutation<'_, '_>, ids: &[String]) -> Result<Self> {
        let mut dependents = BTreeMap::<ItemId, Vec<ItemSnapshot>>::new();
        let mut dependencies = Changes::new();
        let rows = mutation.c.rows(
            "SELECT task,depends_on,true FROM @.task_deps WHERE depends_on=ANY($1) AND NOT task=ANY($1) \
             UNION ALL SELECT depends_on,task,false FROM @.task_deps WHERE task=ANY($1) AND NOT depends_on=ANY($1)",
            &[&ids],
        )?;
        for row in rows {
            let kept: ItemId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
            let deleted = col::<&str>(&row, 1)?.parse().map_err(invalid)?;
            let item: ItemDetail = mutation.c.data("items", kept, "task")?;
            let removed = snapshot(&mut mutation.c, deleted, item.card.board_id)?;
            if col(&row, 2)? {
                let changes = dependents.entry(kept).or_default();
                if changes.is_empty() {
                    mutation.remember_blocker_boards(task_id(kept)?)?;
                }
                changes.push(removed);
            } else {
                dependencies.entry(kept).or_default().1.push(removed);
            }
        }
        Ok(Self {
            dependents,
            dependencies,
        })
    }

    pub(super) fn emit(self, mutation: &mut Mutation<'_, '_>) -> Result<()> {
        let mut batch = super::Batch::default();
        for (task, mut removed) in self.dependents {
            removed.sort_by_key(|item| (item.number, item.id));
            let item: ItemDetail = mutation.c.data("items", task, "task")?;
            let before = (
                item.card.dep_count.unwrap_or(0),
                item.card.open_deps.unwrap_or(0),
            );
            recount_into(
                mutation,
                &mut batch,
                (task, before),
                (Vec::new(), removed),
                Vec::new(),
            )?;
        }
        batch.flush(mutation)?;
        emit_dependents(mutation, self.dependencies)
    }
}

/// The `dependents` change of each dependency that `dependent` gained or
/// lost.
pub(super) fn dependents_changed(
    m: &mut Mutation<'_, '_>,
    dependent: ItemId,
    (added, removed): (&[ItemId], &[ItemId]),
) -> Result<()> {
    let mut changes = Changes::new();
    for (ids, add) in [(added, true), (removed, false)] {
        for dependency in ids {
            let board = load(&mut m.c, *dependency, "dependency task")?
                .card
                .board_id;
            let seen = snapshot(&mut m.c, dependent, board)?;
            let change = changes.entry(*dependency).or_default();
            (if add { &mut change.0 } else { &mut change.1 }).push(seen);
        }
    }
    emit_dependents(m, changes)
}

fn emit_dependents(m: &mut Mutation<'_, '_>, changes: Changes) -> Result<()> {
    let mut events = Vec::new();
    for (dependency, (mut added, mut removed)) in changes {
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let mut item = load(&mut m.c, dependency, "dependency task")?;
        let board: board_core::Board = m.c.data("boards", item.card.board_id, "board")?;
        let slug = board.slug.to_string();
        let key = |s: &ItemSnapshot| {
            let at = s
                .board
                .as_ref()
                .map_or_else(|| slug.clone(), |b| b.slug.to_string());
            (at, s.number, s.id)
        };
        added.sort_by_key(key);
        removed.sort_by_key(key);
        write(m, &mut item, true)?;
        #[rustfmt::skip]
        let body = EventBody::ItemUpdated {
            item: item.card.clone(), fields: vec!["dependents".to_owned()],
            changes: Some(vec![ItemChange::Dependents { added, removed }]), dependency_recount_boards: Vec::new(),
        };
        events.push((item.card.board_id, dependency, body));
    }
    emit_all(m, events)
}

/// A dependent with its new counts and edges, and its event: `None` when
/// neither changes. A hosted count-only change keeps the version, and its
/// event names `scope`.
fn recount(
    m: &mut Mutation<'_, '_>,
    mut item: ItemDetail,
    (before, counts): ((u64, u64), (u64, u64)),
    (added, removed): (Vec<ItemSnapshot>, Vec<ItemSnapshot>),
    scope: Vec<BoardId>,
) -> Option<(ItemDetail, EventBody)> {
    let edges = !added.is_empty() || !removed.is_empty();
    if before == counts && !edges {
        return None;
    }
    // The notice of the recount reads the item as it was before it.
    m.expect_notice(
        (item.card.id, EventKind::ItemUpdated),
        Notice::before(&item),
    );
    set_counts(&mut item.card, counts);
    let mut fields = Vec::new();
    if before.1 != counts.1 {
        fields.push("open_deps".to_owned());
    }
    if before.0 != counts.0 {
        fields.push("dep_count".to_owned());
    }
    let mut changes = Vec::new();
    if edges {
        fields.push("dependencies".to_owned());
        changes.push(ItemChange::Dependencies { added, removed });
    }
    let count_only = m.admin_grants_only && !edges;
    if !count_only {
        super::bump(m, &mut item);
    }
    #[rustfmt::skip]
    let body = EventBody::ItemUpdated {
        item: item.card.clone(), fields, changes: Some(changes),
        dependency_recount_boards: if count_only { scope } else { Vec::new() },
    };
    Some((item, body))
}

/// Queues the new counts and edges of a dependent with its event (`before`:
/// the counts before the write), flushing every `CHUNK` rows.
fn recount_into(
    m: &mut Mutation<'_, '_>,
    batch: &mut super::Batch,
    (task, before): (ItemId, (u64, u64)),
    edges: (Vec<ItemSnapshot>, Vec<ItemSnapshot>),
    scope: Vec<BoardId>,
) -> Result<()> {
    let item = load(&mut m.c, task, "item")?;
    let counts = counts(&mut m.c, task, None)?;
    if let Some((item, body)) = recount(m, item, (before, counts), edges, scope) {
        batch.events.push((item.card.board_id, task, body));
        batch.rows.push(item);
        if batch.rows.len() >= super::CHUNK {
            batch.flush(m)?;
        }
    }
    Ok(())
}

/// Recounts the dependents of each source, in chunks: one statement reads
/// a chunk, one counts its dependencies and one writes it, and its events
/// go in batches. A cleared duplicate relation adds the boards of its
/// canonical and its transfers to the boards of a hosted recount.
pub(super) fn refresh(
    m: &mut Mutation<'_, '_>,
    boards: &[BoardId],
    sources: &[(ItemId, Option<&ClearedRelation>)],
) -> Result<()> {
    let mut dependents = BTreeMap::<ItemId, Vec<BoardId>>::new();
    let ids: Vec<String> = sources.iter().map(|(id, _)| id.to_string()).collect();
    let cleared: BTreeMap<ItemId, Option<&ClearedRelation>> = sources.iter().copied().collect();
    let rows = m.c.rows(
        "SELECT task,depends_on FROM @.task_deps WHERE depends_on=ANY($1::text[]) ORDER BY task",
        &[&ids],
    )?;
    for row in rows {
        let task: ItemId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        let source: ItemId = col::<&str>(&row, 1)?.parse().map_err(invalid)?;
        let scope = dependents.entry(task).or_default();
        if let Some(Some(cleared)) = cleared.get(&source) {
            scope.push(cleared.canonical.board_id);
            let transfers = cleared.repointed.iter();
            scope.extend(transfers.flat_map(|t| [t.dependent.board_id, t.to.board_id]));
        }
    }
    let dependents: Vec<_> = dependents.into_iter().collect();
    for chunk in dependents.chunks(super::CHUNK) {
        let ids: Vec<ItemId> = chunk.iter().map(|(task, _)| *task).collect();
        let counts = member_counts(&mut m.c, &ids, None)?;
        let mut batch = super::Batch::default();
        for ((task, scope), item) in chunk.iter().zip(super::load_many(&mut m.c, &ids)?) {
            let mut scope = scope.clone();
            let scope = if scope.is_empty() {
                boards.to_vec()
            } else {
                scope.extend_from_slice(boards);
                scope.sort_unstable();
                scope.dedup();
                scope
            };
            let card = &item.card;
            let before = (card.dep_count.unwrap_or(0), card.open_deps.unwrap_or(0));
            let after = counts.get(task).copied().unwrap_or_default();
            let edges = (Vec::new(), Vec::new());
            let Some((item, body)) = recount(m, item, (before, after), edges, scope) else {
                continue;
            };
            batch.events.push((item.card.board_id, *task, body));
            batch.rows.push(item);
        }
        batch.flush(m)?;
    }
    Ok(())
}

/// The dependencies and dependents of a task. A hosted `member` sees, and
/// counts, those on its boards only.
pub(super) fn read(
    c: &mut Conn<'_, '_>,
    detail: &mut ItemDetail,
    member: Option<AgentId>,
) -> Result<()> {
    let id = detail.card.id;
    for (forward, other, by) in [
        (true, "d.depends_on", "d.task"),
        (false, "d.task", "d.depends_on"),
    ] {
        let mut refs = Vec::new();
        if id.kind() == ItemKind::Task {
            let sql = format!(
                "SELECT i.card,s.category,b.slug FROM @.task_deps d JOIN @.items i ON i.id={other} \
                 JOIN @.statuses s ON s.id=i.status_id JOIN @.boards b ON b.id=i.board_id \
                 WHERE {by}=$1 AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM @.board_members m \
                 WHERE m.board_id=i.board_id AND m.agent_id=$2)) ORDER BY b.slug,i.number,i.id"
            );
            for row in c.rows(&sql, &[&id.to_string(), &member.map(|m| m.to_string())])? {
                let card: ItemCard = decode(col(&row, 0)?)?;
                let board = (card.board_id != detail.card.board_id)
                    .then(|| -> Result<ItemBoard> {
                        let slug = col::<&str>(&row, 2)?.parse().map_err(invalid)?;
                        Ok(ItemBoard {
                            id: card.board_id,
                            slug,
                        })
                    })
                    .transpose()?;
                #[rustfmt::skip]
                refs.push(DependencyRef {
                    id: task_id(card.id)?, number: card.number, title: card.title, status_id: card.status_id,
                    done: col::<&str>(&row, 1)? == "done", board,
                });
            }
        }
        if forward {
            detail.dependencies = refs;
        } else {
            detail.dependents = refs;
        }
    }
    if member.is_some() {
        let deps = &detail.dependencies;
        let open = deps.iter().filter(|d| !d.done).count();
        let count = (u64::try_from(deps.len()), u64::try_from(open));
        set_counts(
            &mut detail.card,
            (count.0.map_err(invalid)?, count.1.map_err(invalid)?),
        );
    }
    Ok(())
}

/// What a mark with `repoint_deps` does with each dependent of the
/// duplicate: a transfer (`true`) or the removal of an edge that the
/// canonical already has, and the dependents that it leaves.
#[derive(Default)]
pub(super) struct Plan {
    actions: Vec<(ItemId, bool)>,
    pub(super) skipped: Vec<NotRepointed>,
}

impl Plan {
    pub(super) fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
    pub(super) fn transfers(&self) -> usize {
        self.actions
            .iter()
            .filter(|(_, transfer)| *transfer)
            .count()
    }

    /// Records the boards of the blockers that each dependent of the plan
    /// has before the repoint removes its edge: a notice that the removal
    /// clears reads them.
    pub(super) fn remember_blockers(&self, m: &mut Mutation<'_, '_>) -> Result<()> {
        for (dependent, _) in &self.actions {
            m.remember_blocker_boards(task_id(*dependent)?)?;
        }
        Ok(())
    }
}

/// Plans the repoint of `dependents` to `canonical`: a dependent outside
/// the actor's boards or that would close a cycle is not moved.
pub(super) fn plan(
    m: &mut Mutation<'_, '_>,
    canonical: ItemId,
    dependents: &[ItemId],
) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut closure = None;
    for dependent in dependents {
        let board = load(&mut m.c, *dependent, "dependent task")?.card.board_id;
        let held = match &m.ctx.actor {
            ActorRef::LocalAdmin => true,
            actor => {
                let agent = actor.id().ok_or(StoreError::Unauthorized)?;
                super::relations::Grants::new(agent).holds(&mut m.c, board)?
            }
        };
        let has = "SELECT EXISTS(SELECT 1 FROM @.task_deps WHERE task=$1 AND depends_on=$2)";
        let reason = if !held {
            Some(RepointReason::NotAMember)
        } else if m
            .c
            .flag(has, &[&dependent.to_string(), &canonical.to_string()])?
        {
            plan.actions.push((*dependent, false));
            None
        } else if in_closure(&mut m.c, &mut closure, (canonical, dependents), *dependent)? {
            Some(RepointReason::Cycle)
        } else {
            plan.actions.push((*dependent, true));
            None
        };
        if let Some(reason) = reason {
            let item = related_item(&mut m.c, *dependent)?;
            plan.skipped.push(NotRepointed { item, reason });
        }
    }
    plan.skipped.sort_by_key(|n| (n.item.number, n.item.id));
    Ok(plan)
}

/// The edges that a repoint changed, before its events.
pub(super) struct Applied {
    before: BTreeMap<ItemId, (u64, u64)>,
    edges: Changes,
    dependents: Changes,
    pub(super) repointed: Vec<RelatedItem>,
    pub(super) transfers: Vec<DependencyTransfer>,
}

/// Moves the edges of the plan from `duplicate` to `canonical`.
pub(super) fn apply(
    c: &mut Conn<'_, '_>,
    (duplicate, canonical): (ItemId, ItemId),
    dependents: &[ItemId],
    plan: &Plan,
) -> Result<Applied> {
    let mut before = BTreeMap::new();
    for dependent in dependents {
        before.insert(*dependent, counts(c, *dependent, None)?);
    }
    let (mut edges, mut changed) = (Changes::new(), Changes::new());
    let (mut repointed, mut transfers) = (Vec::new(), Vec::new());
    let duplicate_board = load(c, duplicate, "duplicate task")?.card.board_id;
    let canonical_board = load(c, canonical, "canonical task")?.card.board_id;
    for &(dependent, transfer) in &plan.actions {
        let board = load(c, dependent, "dependent task")?.card.board_id;
        let (old, new) = (
            snapshot(c, duplicate, board)?,
            snapshot(c, canonical, board)?,
        );
        let seen = snapshot(c, dependent, duplicate_board)?;
        changed.entry(duplicate).or_default().1.push(seen);
        link(c, dependent, duplicate, false)?;
        edges.entry(dependent).or_default().1.push(old);
        if transfer {
            link(c, dependent, canonical, true)?;
            edges.entry(dependent).or_default().0.push(new);
            let seen = snapshot(c, dependent, canonical_board)?;
            changed.entry(canonical).or_default().0.push(seen);
            let item = related_item(c, dependent)?;
            repointed.push(item.clone());
            let to = related_item(c, canonical)?;
            transfers.push(DependencyTransfer {
                dependent: item,
                to,
            });
        }
    }
    repointed.sort_by_key(|item| (item.number, item.id));
    transfers.sort_by_key(|t| (t.dependent.number, t.dependent.id));
    #[rustfmt::skip]
    return Ok(Applied { before, edges, dependents: changed, repointed, transfers });
}

/// The events of a repoint: each dependent's new edges and counts, then
/// the `dependents` changes of the duplicate and the canonical.
pub(super) fn emit_repoint(
    m: &mut Mutation<'_, '_>,
    mut applied: Applied,
    scope: &[BoardId],
) -> Result<()> {
    let mut batch = super::Batch::default();
    for (task, before) in applied.before {
        let edges = applied.edges.remove(&task).unwrap_or_default();
        recount_into(m, &mut batch, (task, before), edges, scope.to_vec())?;
    }
    batch.flush(m)?;
    emit_dependents(m, applied.dependents)
}
