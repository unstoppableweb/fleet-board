//! Task relations and duplicates, as in the SQLite store: one
//! `item_relations` row per relation (`a < b` for `related`), with the
//! `relations_changed` events of the endpoints. A hosted caller needs a
//! grant on the board of every item that a write changes.

use std::collections::{BTreeMap, BTreeSet};

use board_core::{
    AgentId, AgentRef, BoardId, ClearedRelation, ConflictReason, DependencyTransfer, DuplicateOf,
    EventBody, EventKind, HandOffReason, ItemChange, ItemDetail, ItemId, ItemKind, ItemRelations,
    MoveReason, NotSubscribedRelation, RelatedItem, Relation, RelationChangeReason as Why,
    RelationKind, RelationRecord, RelationRecordKind, RelationSubscriberReason, Status,
    StatusCategory, StatusRole, SubscriptionRef, input::MarkDuplicate, input::Position,
};
use board_store::{MarkDuplicateResult, StoreError};
use serde::{Deserialize, Serialize};

use super::{
    cards, changed, comments::subscriber_changes, deps, emit, emit_all, is_open, load, member,
    move_policy, precondition, relocate, status_change, subscribers,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, decode, encode, invalid},
    notify::Notice,
    ops::{save_status, statuses},
};

/// The bound on relations of one kind per task.
pub(super) const LIMIT: usize = 64;

/// The dependency transfers that a duplicate relation keeps.
#[derive(Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    repointed: Vec<DependencyTransfer>,
}

fn too_many() -> StoreError {
    StoreError::Conflict(ConflictReason::TooManyRelations { limit: 64 })
}

pub(super) fn cleanup_for_delete(
    mutation: &mut Mutation<'_, '_>,
    deleting: ItemId,
    deleted: &BTreeSet<ItemId>,
) -> Result<()> {
    let rows = mutation.c.rows(
        "DELETE FROM @.item_relations WHERE (kind IN ('duplicates','related') AND a=$1) \
         OR b=$1 RETURNING kind,a,b",
        &[&deleting.to_string()],
    )?;
    let mut edges = rows
        .iter()
        .map(|row| {
            Ok((
                col::<&str>(row, 0)?,
                col::<&str>(row, 1)?.parse::<ItemId>().map_err(invalid)?,
                col::<&str>(row, 2)?.parse::<ItemId>().map_err(invalid)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    edges.sort_unstable();
    let mut events = Vec::new();
    for (kind, left, right) in edges {
        let survivor = if left == deleting { right } else { left };
        if deleted.contains(&survivor) {
            continue;
        }
        let relation_kind = match kind {
            "duplicates" if right == deleting => {
                let mut duplicate = load(&mut mutation.c, survivor, "duplicate task")?;
                let before = duplicate.clone();
                duplicate.card.duplicate_of = None;
                changed(mutation, &before, &mut duplicate, false)?;
                RelationKind::Duplicates
            }
            "duplicates" => RelationKind::DuplicatedBy,
            "related" => RelationKind::Related,
            _ => return Err(invalid("unknown stored relation kind")),
        };
        let removed = relation(related_item(&mut mutation.c, deleting)?, relation_kind);
        events.push(relation_event(
            &mut mutation.c,
            survivor,
            (Vec::new(), vec![removed]),
            Why::Deleted,
            (true, relation_kind == RelationKind::Duplicates),
        )?);
    }
    emit_all(mutation, events)
}

fn id(row: &postgres::Row) -> Result<ItemId> {
    col::<&str>(row, 0)?.parse().map_err(invalid)
}

/// The tasks of `ids` (a statement that selects `o` from `$1`), by number.
fn linked(c: &mut Conn<'_, '_>, ids: &str, item: ItemId) -> Result<Vec<RelatedItem>> {
    let sql = format!(
        "SELECT i.card,s.category FROM ({ids}) x JOIN @.items i ON i.id=x.o \
         JOIN @.statuses s ON s.id=i.status_id ORDER BY i.number,i.id LIMIT 65"
    );
    let found = cards(&c.rows(&sql, &[&item.to_string()])?)?;
    let internal = |text: &str| StoreError::Internal(text.into());
    if found.len() > LIMIT {
        return Err(internal("relation fan-out exceeds its limit"));
    }
    found
        .into_iter()
        .map(|card| {
            if card.kind != ItemKind::Task {
                return Err(internal("item relation references a project"));
            }
            #[rustfmt::skip]
            return Ok(RelatedItem {
                id: card.id, board_id: card.board_id, number: card.number, title: card.title,
                status_category: card.status_category,
            });
        })
        .collect()
}

pub(in crate::store) fn related_item(c: &mut Conn<'_, '_>, item: ItemId) -> Result<RelatedItem> {
    linked(c, "SELECT $1::text AS o", item)?
        .pop()
        .ok_or(StoreError::NotFound {
            what: "related item",
        })
}

const DUPLICATES: &str = "SELECT a AS o FROM @.item_relations WHERE kind='duplicates' AND b=$1";
const RELATED: &str = "SELECT b AS o FROM @.item_relations WHERE kind='related' AND a=$1 \
    UNION ALL SELECT a FROM @.item_relations WHERE kind='related' AND b=$1";

/// The relations of an item. A hosted reader sees the tasks of its boards
/// only, and a card names a canonical on one of its boards only.
pub(super) fn relations(
    c: &mut Conn<'_, '_>,
    detail: &mut ItemDetail,
    member: Option<AgentId>,
) -> Result<()> {
    let item = detail.card.id;
    let mut out = ItemRelations::default();
    if item.kind() == ItemKind::Task {
        if let Some((canonical, _)) = canonical_of(c, item)? {
            out.duplicate_of = Some(related_item(c, canonical)?);
        }
        out.duplicates = linked(c, DUPLICATES, item)?;
        out.related = linked(c, RELATED, item)?;
    }
    if let Some(member) = member {
        let mut grants = Grants::new(member);
        let mut keep = |items: Vec<RelatedItem>| -> Result<Vec<RelatedItem>> {
            let mut kept = Vec::new();
            for item in items {
                if grants.holds(c, item.board_id)? {
                    kept.push(item);
                }
            }
            Ok(kept)
        };
        out.related = keep(out.related)?;
        out.duplicates = keep(out.duplicates)?;
        out.duplicate_of = keep(out.duplicate_of.into_iter().collect())?.pop();
        detail.card.duplicate_of = detail
            .card
            .duplicate_of
            .filter(|_| out.duplicate_of.is_some());
    }
    detail.relations = out;
    Ok(())
}

/// The boards that a member holds, read once each.
pub(super) struct Grants {
    member: AgentId,
    seen: BTreeMap<BoardId, bool>,
}

impl Grants {
    pub(super) const fn new(member: AgentId) -> Self {
        Self {
            member,
            seen: BTreeMap::new(),
        }
    }
    /// Reads the grants of the boards that it has not seen, in one statement.
    pub(super) fn load(&mut self, c: &mut Conn<'_, '_>, boards: &[BoardId]) -> Result<()> {
        let unseen: BTreeSet<_> = boards
            .iter()
            .filter(|b| !self.seen.contains_key(b))
            .collect();
        if unseen.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = unseen.iter().map(ToString::to_string).collect();
        let held: BTreeSet<String> = c
            .rows(
                "SELECT board_id FROM @.board_members WHERE agent_id=$1 AND board_id=ANY($2::text[])",
                &[&self.member.to_string(), &ids],
            )?
            .iter()
            .map(|row| col(row, 0))
            .collect::<Result<_>>()?;
        for (board, id) in unseen.into_iter().zip(&ids) {
            self.seen.insert(*board, held.contains(id));
        }
        Ok(())
    }

    /// Whether the member holds each of `boards`, and there is one.
    pub(super) fn all(&mut self, c: &mut Conn<'_, '_>, boards: &[BoardId]) -> Result<bool> {
        self.load(c, boards)?;
        Ok(!boards.is_empty() && boards.iter().all(|b| self.seen.get(b) == Some(&true)))
    }

    pub(super) fn holds(&mut self, c: &mut Conn<'_, '_>, board: BoardId) -> Result<bool> {
        self.all(c, &[board])
    }
}

/// A conflict that names `item`. A hosted caller outside the item's board
/// sees a missing item.
pub(super) fn conflict(
    m: &mut Mutation<'_, '_>,
    item: ItemId,
    reason: ConflictReason,
) -> Result<StoreError> {
    if let Some(agent) = m.ctx.actor.id().filter(|_| m.admin_grants_only)
        && !m.ctx.actor.is_local_admin()
    {
        let board = load(&mut m.c, item, "item")?.card.board_id;
        if !Grants::new(agent).holds(&mut m.c, board)? {
            return Ok(StoreError::NotFound { what: "item" });
        }
    }
    Ok(StoreError::Conflict(reason))
}

/// A hosted card names a canonical on a board of the member only, and
/// counts the dependencies on its boards only: one statement reads the
/// counts of all the cards.
pub(super) fn redact<'a>(
    c: &mut Conn<'_, '_>,
    cards: impl IntoIterator<Item = &'a mut board_core::ItemCard>,
    member: AgentId,
) -> Result<()> {
    let mut cards: Vec<_> = cards.into_iter().collect();
    let linked: Vec<_> = cards
        .iter()
        .filter(|c| c.dep_count.is_some())
        .map(|c| c.id)
        .collect();
    let counts = if linked.is_empty() {
        BTreeMap::new()
    } else {
        super::deps::member_counts(c, &linked, Some(member))?
    };
    let mut grants = Grants::new(member);
    for card in &mut cards {
        if let Some(of) = card.duplicate_of
            && !grants.holds(c, of.board_id)?
        {
            card.duplicate_of = None;
        }
        if card.dep_count.is_some() {
            let found = counts.get(&card.id).copied().unwrap_or_default();
            super::deps::set_counts(card, found);
        }
    }
    Ok(())
}

fn canonical_of(c: &mut Conn<'_, '_>, item: ItemId) -> Result<Option<(ItemId, Record)>> {
    c.opt(
        "SELECT b,data FROM @.item_relations WHERE kind='duplicates' AND a=$1",
        &[&item.to_string()],
    )?
    .map(|row| Ok((id(&row)?, decode(col(&row, 1)?)?)))
    .transpose()
}

fn duplicates_of(c: &mut Conn<'_, '_>, canonical: ItemId) -> Result<Vec<ItemId>> {
    c.rows(
        &format!("{DUPLICATES} ORDER BY a"),
        &[&canonical.to_string()],
    )?
    .iter()
    .map(id)
    .collect()
}

const fn relation(item: RelatedItem, kind: RelationKind) -> Relation {
    Relation { kind, item }
}

const fn pointer(item: &RelatedItem) -> DuplicateOf {
    DuplicateOf {
        id: item.id,
        board_id: item.board_id,
        number: item.number,
    }
}

fn relation_event(
    c: &mut Conn<'_, '_>,
    item: ItemId,
    (added, removed): (Vec<Relation>, Vec<Relation>),
    reason: Why,
    (derived, card): (bool, bool),
) -> Result<(BoardId, ItemId, EventBody)> {
    let detail = load(c, item, "item")?;
    #[rustfmt::skip]
    let body = EventBody::RelationsChanged {
        item_id: item, item: card.then(|| detail.card.clone()), added, removed, reason, derived,
    };
    Ok((detail.card.board_id, item, body))
}

fn changed_relations(
    m: &mut Mutation<'_, '_>,
    item: ItemId,
    changes: (Vec<Relation>, Vec<Relation>),
    reason: Why,
    flags: (bool, bool),
) -> Result<()> {
    let (board, id, body) = relation_event(&mut m.c, item, changes, reason, flags)?;
    emit(m, board, id, body)
}

/// Clears the duplicate relation of a task that leaves the done category.
pub(super) fn clear_duplicate(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
) -> Result<Option<ClearedRelation>> {
    let Some((canonical, record)) = canonical_of(&mut m.c, t.card.id)? else {
        return Ok(None);
    };
    let canonical_item = related_item(&mut m.c, canonical)?;
    let own = related_item(&mut m.c, t.card.id)?;
    m.c.exec(
        "DELETE FROM @.item_relations WHERE kind='duplicates' AND a=$1",
        &[&t.card.id.to_string()],
    )?;
    t.card.duplicate_of = None;
    let removed = (Vec::new(), vec![relation(own, RelationKind::DuplicatedBy)]);
    changed_relations(m, canonical, removed, Why::Reopened, (true, false))?;
    #[rustfmt::skip]
    return Ok(Some(ClearedRelation { canonical: canonical_item, repointed: record.repointed }));
}

/// The changes of a transition, with the relation that it cleared.
pub(super) fn transition_changes(
    changes: Option<Vec<ItemChange>>,
    cleared: Option<&ClearedRelation>,
) -> Option<Vec<ItemChange>> {
    let mut changes = changes.unwrap_or_default();
    if let Some(cleared) = cleared {
        let removed = vec![relation(
            cleared.canonical.clone(),
            RelationKind::Duplicates,
        )];
        let repointed = cleared.repointed.iter().map(|t| t.dependent.clone());
        #[rustfmt::skip]
        changes.push(ItemChange::Relations { added: Vec::new(), removed, repointed: repointed.collect() });
    }
    (!changes.is_empty()).then_some(changes)
}

fn endpoint(m: &mut Mutation<'_, '_>, item: ItemId) -> Result<()> {
    let t = load(&mut m.c, item, "item")?;
    if t.card.kind != ItemKind::Task {
        return Err(invalid("task relations require task items"));
    }
    member(m, t.card.board_id, "item")
}

/// Whether two tasks are related, and their stored record.
fn related(m: &mut Mutation<'_, '_>, a: ItemId, b: ItemId) -> Result<(bool, RelationRecord)> {
    if a == b {
        return Err(invalid("tasks cannot relate to themselves"));
    }
    endpoint(m, a)?;
    endpoint(m, b)?;
    let (a, b) = if b < a { (b, a) } else { (a, b) };
    let found = m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_relations WHERE kind='related' AND a=$1 AND b=$2)",
        &[&a.to_string(), &b.to_string()],
    )?;
    let kind = RelationRecordKind::Related;
    Ok((found, RelationRecord { kind, a, b }))
}

#[rustfmt::skip]
fn relate_events(m: &mut Mutation<'_, '_>, a: ItemId, b: ItemId, add: bool) -> Result<()> {
    let (item_a, item_b) = (related_item(&mut m.c, a)?, related_item(&mut m.c, b)?);
    let reason = if add { Why::Related } else { Why::Unrelated };
    for (item, other) in [(a, item_b), (b, item_a)] {
        let one = vec![relation(other, RelationKind::Related)];
        let change = if add { (one, Vec::new()) } else { (Vec::new(), one) };
        changed_relations(m, item, change, reason, (false, false))?;
    }
    Ok(())
}

#[rustfmt::skip]
pub(in crate::store) fn relate_items(m: &mut Mutation<'_, '_>, (a, b): (ItemId, ItemId)) -> Result<RelationRecord> {
    let (found, record) = related(m, a, b)?;
    if found {
        return Ok(record);
    }
    let count = "SELECT (SELECT count(*) FROM @.item_relations WHERE kind='related' AND a=$1)\
        +(SELECT count(*) FROM @.item_relations WHERE kind='related' AND b=$1)";
    for item in [a, b] {
        if col::<i64>(&m.c.row(count, &[&item.to_string()])?, 0)? >= 64 {
            return Err(too_many());
        }
    }
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    m.c.exec(
        "INSERT INTO @.item_relations(kind,a,b,data,created_by,created_at) VALUES('related',$1,$2,'{}',$3,$4)",
        &[&record.a.to_string(), &record.b.to_string(), &actor.to_string(), &m.ctx.now.0],
    )?;
    relate_events(m, a, b, true)?;
    Ok(record)
}

/// Removes a relation; the result is empty, as in the SQLite store.
pub(in crate::store) fn unrelate_items(
    m: &mut Mutation<'_, '_>,
    (a, b): (ItemId, ItemId),
) -> Result<Option<RelationRecord>> {
    let (found, record) = related(m, a, b)?;
    if found {
        m.c.exec(
            "DELETE FROM @.item_relations WHERE kind='related' AND a=$1 AND b=$2",
            &[&record.a.to_string(), &record.b.to_string()],
        )?;
        relate_events(m, a, b, false)?;
    }
    Ok(None)
}

/// The Duplicate role status of a board: the existing one, a done status
/// named "Duplicate" (when the board keeps another plain status), or a
/// new one.
pub(super) fn duplicate_status(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<Status> {
    let all = statuses(&mut m.c, board, ItemKind::Task)?;
    if let Some(found) = all.iter().find(|s| s.role == Some(StatusRole::Duplicate)) {
        return Ok(found.clone());
    }
    let taken = |name: &str| {
        all.iter()
            .any(|s| s.name.as_str().eq_ignore_ascii_case(name))
    };
    let adopted = all.iter().find(|s| {
        s.category == StatusCategory::Done
            && s.name.as_str().eq_ignore_ascii_case("Duplicate")
            && all.iter().any(|o| o.id != s.id && o.role.is_none())
    });
    let (status, body): (Status, fn(Status) -> EventBody) = if let Some(found) = adopted {
        let mut status = found.clone();
        status.role = Some(StatusRole::Duplicate);
        (status, |status| EventBody::StatusUpdated { status })
    } else {
        let name = (1..=all.len() + 1)
            .map(|n| match n {
                1 => "Duplicate".to_owned(),
                2 => "Duplicate (closed)".to_owned(),
                n => format!("Duplicate (closed) {}", n - 1),
            })
            .find(|name| !taken(name))
            .unwrap_or_default();
        #[rustfmt::skip]
        let status = Status {
            id: board_core::StatusId::new(), board_id: board, kind: ItemKind::Task,
            role: Some(StatusRole::Duplicate), name: board_core::StatusName::parse(&name).map_err(invalid)?,
            category: StatusCategory::Done, position: u32::try_from(all.len()).map_err(invalid)?, color: None,
        };
        (status, |status| EventBody::StatusCreated { status })
    };
    save_status(&mut m.c, &status)?;
    m.emit(Some(board), body(status.clone()))?;
    Ok(status)
}

/// Copies the former owner and the subscribers of a duplicate to its
/// canonical: an active member of the canonical's board, up to 64.
#[rustfmt::skip]
fn copy_subscribers(
    m: &mut Mutation<'_, '_>, duplicate: &ItemDetail, canonical: &mut ItemDetail, former_owner: Option<&AgentRef>,
) -> Result<(Vec<AgentRef>, Vec<NotSubscribedRelation>)> {
    let level = board_core::SubscriptionLevel::Status;
    let mut candidates: Vec<_> = former_owner.map(|o| (o.clone(), level)).into_iter().collect();
    candidates.extend(duplicate.subscribers.iter().map(|s| (s.agent.clone(), s.level)));
    let mut seen = BTreeSet::new();
    candidates.retain(|(agent, _)| seen.insert(agent.id));
    let (before, owner) = (canonical.clone(), canonical.card.owner.as_ref().map(|o| o.id));
    let (mut subscribed, mut skipped) = (Vec::new(), Vec::new());
    for (agent, level) in candidates {
        if Some(agent.id) == owner || canonical.card.subscriber_ids.contains(&agent.id) {
            continue;
        }
        let row = m.c.row(
            "SELECT EXISTS(SELECT 1 FROM @.agents WHERE id=$1 AND state='active' AND (expires_at IS NULL \
             OR expires_at>$3)),EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$2 AND agent_id=$1)",
            &[&agent.id.to_string(), &canonical.card.board_id.to_string(), &m.now_at_write.0],
        )?;
        let reason = if !col::<bool>(&row, 0)? {
            Some(RelationSubscriberReason::Inactive)
        } else if !col::<bool>(&row, 1)? {
            Some(RelationSubscriberReason::NotAMember)
        } else {
            (canonical.subscribers.len() >= LIMIT).then_some(RelationSubscriberReason::Limit)
        };
        if let Some(reason) = reason {
            skipped.push(NotSubscribedRelation { agent, reason });
            continue;
        }
        canonical.card.subscriber_ids.push(agent.id);
        canonical.subscribers.push(SubscriptionRef { agent: agent.clone(), level });
        subscribed.push(agent);
    }
    if !subscribed.is_empty() {
        canonical.card.subscriber_ids.sort_unstable();
        canonical.subscribers.sort_by_key(|s| s.agent.id);
        canonical.card.subscriber_count = u64::try_from(canonical.card.subscriber_ids.len()).map_err(invalid)?;
        let changes = subscriber_changes(&mut m.c, &before, canonical)?;
        changed(m, &before, canonical, false)?;
        let (board, id, card) = (canonical.card.board_id, canonical.card.id, &canonical.card);
        let updated = EventBody::ItemUpdated {
            item: card.clone(), fields: vec!["subscribers".into()], changes: Some(changes),
            dependency_recount_boards: Vec::new(),
        };
        // Both events read the canonical as it was before the copy.
        m.expect_notice((id, EventKind::ItemUpdated), Notice::before(&before));
        emit(m, board, id, updated)?;
        let body = EventBody::SubscribersChanged { item: card.clone(), added: subscribed.clone(), removed: Vec::new() };
        m.expect_notice((id, EventKind::SubscribersChanged), Notice::before(&before));
        emit(m, board, id, body)?;
    }
    Ok((subscribed, skipped))
}

/// The actor's grant on a board; the local administrator acting as itself
/// needs none.
fn member_or_admin(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<()> {
    if matches!(m.ctx.actor, board_core::ActorRef::LocalAdmin) {
        return m
            .c
            .data::<board_core::Board>("boards", board, "board")
            .map(|_| ());
    }
    member(m, board, "item")
}

#[expect(
    clippy::too_many_lines,
    reason = "one transaction, as in the SQLite store"
)]
pub(in crate::store) fn mark_duplicate(
    m: &mut Mutation<'_, '_>,
    (id, of, options): (ItemId, ItemId, MarkDuplicate),
) -> Result<MarkDuplicateResult> {
    if id == of {
        return Err(invalid("a task cannot duplicate itself"));
    }
    let (mut duplicate, mut canonical) = (load(&mut m.c, id, "item")?, load(&mut m.c, of, "item")?);
    if duplicate.card.kind != ItemKind::Task || canonical.card.kind != ItemKind::Task {
        return Err(invalid("duplicate relations require task items"));
    }
    duplicate.subscribers = subscribers(&mut m.c, id)?;
    canonical.subscribers = subscribers(&mut m.c, of)?;
    member_or_admin(m, duplicate.card.board_id)?;
    member_or_admin(m, canonical.card.board_id)?;
    precondition(&duplicate.card, options.precondition)?;
    move_policy(m, &duplicate.card, false)?;
    if let Some((chained, _)) = canonical_of(&mut m.c, of)? {
        let reason = ConflictReason::DuplicateChain { canonical: chained };
        return Err(conflict(m, chained, reason)?);
    }
    let old = canonical_of(&mut m.c, id)?;
    let old_id = old.as_ref().map(|(old, _)| *old);
    let children = duplicates_of(&mut m.c, id)?;
    // The mark rewrites each child duplicate: a hosted caller needs a
    // grant on the board of every child.
    if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
        for child in &children {
            let board = load(&mut m.c, *child, "item")?.card.board_id;
            member(m, board, "item")?;
        }
    }
    let mut resulting: BTreeSet<ItemId> = duplicates_of(&mut m.c, of)?.into_iter().collect();
    resulting.extend(children.iter().copied().chain([id]));
    if resulting.len() > LIMIT {
        return Err(too_many());
    }
    // With `repoint_deps`, the dependents of the duplicate depend on the
    // canonical. The bound counts all of them, as in the SQLite store.
    let dependents = if options.repoint_deps {
        deps::edges(&mut m.c, id, false)?
    } else {
        Vec::new()
    };
    if dependents.len() > LIMIT {
        return Err(too_many());
    }
    let plan = if options.repoint_deps {
        deps::plan(m, of, &dependents)?
    } else {
        deps::Plan::default()
    };
    if options.repoint_deps {
        deps::capacity(m, of, plan.transfers())?;
    }
    let all = statuses(&mut m.c, duplicate.card.board_id, ItemKind::Task)?;
    let role = all.iter().find(|s| s.role == Some(StatusRole::Duplicate));
    let already = old_id == Some(of);
    let old_waits = super::waits::active_for_item(&mut m.c, id)?;
    if already
        && role.is_some_and(|s| s.id == duplicate.card.status_id)
        && duplicate.card.owner.is_none()
        && duplicate.card.waiting_on.is_none()
        && old_waits.is_empty()
        && children.is_empty()
        && plan.is_empty()
    {
        #[rustfmt::skip]
        return Ok(MarkDuplicateResult {
            item: duplicate.card, canonical: canonical.card, repointed: Vec::new(),
            not_repointed: plan.skipped, subscribed: Vec::new(), not_subscribed: Vec::new(),
        });
    }
    let target = duplicate_status(m, duplicate.card.board_id)?;
    let before = duplicate.clone();
    let old_card = &before.card;
    let old_ref = old_id.map(|old| related_item(&mut m.c, old)).transpose()?;
    let new_ref = related_item(&mut m.c, of)?;
    let repointing = options.repoint_deps && !dependents.is_empty();
    if repointing {
        plan.remember_blockers(m)?;
    }
    let applied = repointing
        .then(|| deps::apply(&mut m.c, (id, of), &dependents, &plan))
        .transpose()?;
    let (repointed, transfers) = applied.as_ref().map_or_else(Default::default, |a| {
        (a.repointed.clone(), a.transfers.clone())
    });
    let mut child_refs = Vec::new();
    let mut child_events = Vec::new();
    for child in &children {
        let previous = related_item(&mut m.c, id)?;
        let mut t = load(&mut m.c, *child, "duplicate task")?;
        let prior = t.clone();
        t.card.duplicate_of = Some(pointer(&new_ref));
        m.c.exec(
            "UPDATE @.item_relations SET b=$1 WHERE kind='duplicates' AND a=$2",
            &[&of.to_string(), &child.to_string()],
        )?;
        changed(m, &prior, &mut t, false)?;
        let child_ref = related_item(&mut m.c, *child)?;
        child_refs.push(child_ref.clone());
        let to = vec![relation(new_ref.clone(), RelationKind::Duplicates)];
        let moved = (to, vec![relation(previous, RelationKind::Duplicates)]);
        child_events.push(relation_event(
            &mut m.c,
            *child,
            moved,
            Why::Repointed,
            (true, true),
        )?);
        let by = relation(child_ref, RelationKind::DuplicatedBy);
        let left = (Vec::new(), vec![by.clone()]);
        child_events.push(relation_event(
            &mut m.c,
            id,
            left,
            Why::Repointed,
            (true, false),
        )?);
        child_events.push(relation_event(
            &mut m.c,
            of,
            (vec![by], Vec::new()),
            Why::Repointed,
            (true, false),
        )?);
    }
    emit_all(m, child_events)?;
    if old_id != Some(of) {
        m.c.exec(
            "DELETE FROM @.item_relations WHERE kind='duplicates' AND a=$1",
            &[&id.to_string()],
        )?;
    }
    let mut record = old.map(|(_, record)| record).unwrap_or_default();
    for transfer in &transfers {
        let kept = &mut record.repointed;
        kept.retain(|old| old.dependent.id != transfer.dependent.id);
        kept.push(transfer.clone());
    }
    let excess = record.repointed.len().saturating_sub(LIMIT);
    record.repointed.drain(..excess);
    let record = encode(&record)?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    m.c.exec(
        "INSERT INTO @.item_relations(kind,a,b,data,created_by,created_at) \
         VALUES('duplicates',$1,$2,$3,$4,$5) ON CONFLICT(kind,a,b) DO UPDATE SET data=excluded.data",
        &[&id.to_string(), &of.to_string(), &record, &actor.to_string(), &m.ctx.now.0],
    )?;
    if duplicate.card.status_id != target.id {
        relocate(m, &mut duplicate, &target, Position::Bottom)?;
    }
    let old_owner = duplicate.card.owner.take();
    (duplicate.card.claimed_at, duplicate.card.owner_active_at) = (None, None);
    for wait in &old_waits {
        super::waits::mark_ended(
            &mut m.c,
            wait,
            "cleared",
            m.ctx.now,
            m.ctx.actor.id(),
            None,
            board_core::WaitClearKind::Duplicate,
            None,
        )?;
    }
    super::waits::sync_projection(&mut m.c, &mut duplicate)?;
    let card = &mut duplicate.card;
    card.duplicate_of = Some(pointer(&new_ref));
    card.subscriber_count = u64::try_from(card.subscriber_ids.len()).map_err(invalid)?;
    if old_card != &duplicate.card {
        changed(m, &before, &mut duplicate, false)?;
    }
    if duplicate.card.parent_id.map(ItemId::from) == Some(of) {
        // The relocation moved the counters of this parent.
        canonical = load(&mut m.c, of, "item")?;
        canonical.subscribers = subscribers(&mut m.c, of)?;
    }
    let (subscribed, not_subscribed) =
        copy_subscribers(m, &duplicate, &mut canonical, old_owner.as_ref())?;
    let mut changes =
        status_change(&mut m.c, old_card.status_id, duplicate.card.status_id)?.unwrap_or_default();
    if let Some(owner) = &old_owner {
        let from = Some(owner.clone());
        changes.push(ItemChange::Owner { from, to: None });
    }
    let moved = !transfers.is_empty() || !child_refs.is_empty();
    if old_ref.as_ref().is_none_or(|old| old.id != new_ref.id) || moved {
        let mut removed: Vec<_> = old_ref
            .filter(|old| old.id != new_ref.id)
            .map(|old| relation(old, RelationKind::Duplicates))
            .into_iter()
            .collect();
        removed.extend(
            child_refs
                .into_iter()
                .map(|c| relation(c, RelationKind::DuplicatedBy)),
        );
        let added = if already {
            Vec::new()
        } else {
            vec![relation(new_ref, RelationKind::Duplicates)]
        };
        changes.push(ItemChange::Relations {
            added,
            removed,
            repointed: repointed.clone(),
        });
    }
    for wait in &old_waits {
        let mut from = wait.to_snapshot();
        if old_waits.len() > 1 {
            from.question = board_core::wait_question_preview(&from.question).0;
            from.questions = None;
        }
        #[rustfmt::skip]
        changes.push(ItemChange::WaitingOn {
            from: Some(from), to: None, comment: None, answers: None,
            reactivated: false, target_expired: false,
            clear_kind: Some(board_core::WaitClearKind::Duplicate), forced: false, reason: None,
        });
    }
    let (item, from_status) = (duplicate.card.clone(), old_card.status_id);
    let (changes, message) = ((!changes.is_empty()).then_some(changes), options.message);
    #[rustfmt::skip]
    let body = match old_owner {
        Some(previous_owner) => EventBody::ItemReleased {
            item, from_status, changes, previous_owner, message, reason: Some(HandOffReason::MarkedDuplicate),
            detail: None, cleared_relation: None,
        },
        None => EventBody::ItemMoved {
            item, from_status, changes, reason: MoveReason::MarkedDuplicate, message, cleared_relation: None,
        },
    };
    let scope = body.board_scope(Some(duplicate.card.board_id));
    emit(m, duplicate.card.board_id, id, body)?;
    if let Some(old) = old_id.filter(|old| *old != of) {
        let by = relation(related_item(&mut m.c, id)?, RelationKind::DuplicatedBy);
        changed_relations(m, old, (Vec::new(), vec![by]), Why::Replaced, (true, false))?;
    }
    if !already {
        let by = relation(related_item(&mut m.c, id)?, RelationKind::DuplicatedBy);
        changed_relations(m, of, (vec![by], Vec::new()), Why::Marked, (false, false))?;
    }
    if let Some(applied) = applied {
        deps::emit_repoint(m, applied, &scope)?;
    } else if !options.repoint_deps
        && is_open(&mut m.c, old_card.status_id)?
        && !is_open(&mut m.c, duplicate.card.status_id)?
    {
        deps::refresh(m, &scope, &[(id, None)])?;
    }
    #[rustfmt::skip]
    return Ok(MarkDuplicateResult {
        item: load(&mut m.c, id, "item")?.card, canonical: load(&mut m.c, of, "item")?.card,
        repointed, not_repointed: plan.skipped, subscribed, not_subscribed,
    });
}
