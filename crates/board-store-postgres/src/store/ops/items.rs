//! PostgreSQL item operations, as in the SQLite store: the stored rows,
//! their events and the helpers that reads, writes, moves and ownership
//! changes share. The inbox notices of an item event follow it in the same
//! transaction (see `notify`).

mod attachments;
mod board_move;
mod comment_edits;
mod comments;
mod delete;
mod deps;
mod find;
mod groups;
mod history;
mod item_redaction;
mod milestones;
mod owners;
mod query;
mod read;
mod relations;
mod stats;
mod threads;
mod waits;
mod write;

pub(in crate::store) use attachments::{
    add as add_attachment, admission as attachment_admission, blob as attachment_blob,
    checked as checked_erasures, checked_with_generation as checked_erasures_with_generation,
    delete as delete_attachment, finish as finish_erasures, get as get_attachment,
    hydrate_comment_events, list as list_attachments, parent_deleted as attachment_parent_deleted,
    pending as pending_erasures, record_orphan as record_orphan_erasure,
    recorded as recorded_erasures, referenced as referenced_keys, sources as erasure_sources,
    total_bytes as attachment_total,
};
pub(in crate::store) use board_move::move_item_board;
pub(in crate::store) use delete::{delete_board, delete_item};
pub(in crate::store) use deps::counts as dependency_counts;
pub(in crate::store) use find::find_items;
pub(in crate::store) use groups::{facet_counts, query_groups};
pub(in crate::store) use query::query_items;
pub(in crate::store) use relations::{mark_duplicate, relate_items, related_item, unrelate_items};
pub(in crate::store) use stats::stats;
pub(in crate::store) use waits::{
    WaitMode, answer_wait, check_replay, clear_waiting, mark_expired_waits, reactivate_wait,
    set_waiting, wait_read,
};
pub(in crate::store) use write::remove_label;

pub(in crate::store) use comment_edits::{
    comment_revisions, delete_comment, edit_comment, hydrate_reactions, list_reactions,
    purge_comment_revisions, react, reaction_recipient,
};
pub(in crate::store) use comments::{
    add_comment, change_subscribers, comment, comments, set_subscription_level,
};
#[cfg(feature = "pg-tests")]
pub(in crate::store) use history::{Finish, scanned, visible};
pub(in crate::store) use history::{
    Progress, Scan, Scans, activity, activity_hosted, history, mentions_of,
};
pub(in crate::store) use milestones::{
    create_project_milestone, delete_project_milestone, list_project_milestones,
    rename_project_milestone, reorder_project_milestones, set_task_milestone,
};
pub(in crate::store) use owners::{
    claim_item, claim_next_task, heartbeat_item, move_item, release_item, set_owner,
};
pub(in crate::store) use threads::{reopen_thread, resolve_thread, thread};

pub(in crate::store) use read::{
    board_view, description_revision, item_snapshot, list_items, member_board_view, member_item,
    member_list, resolve_item, resolve_items,
};
pub(in crate::store) use write::{
    create_item, purge_description_revisions, replay_item_key, update_item,
};

use std::sync::Arc;

use board_core::{
    AgentId, AgentRef, Board, BoardId, ConflictReason, EventBody, Fingerprint, ItemBoard, ItemCard,
    ItemChange, ItemDetail, ItemId, ItemSnapshot, MovePolicy, ProjectId, Rank, Status,
    StatusCategory, StatusId, StatusRole, SubscriptionLevel,
    input::{Position, Precondition},
};
use board_store::StoreError;
use postgres::types::ToSql;

use super::{Conn, Mutation, Result};
use crate::store::db::{col, decode, encode, enum_text, integer, invalid, item_json, json_error};

type Bound = Vec<Box<dyn ToSql + Sync + Send>>;

/// A statement built from clauses that bind one value each (`?`).
#[derive(Default)]
struct Query {
    sql: String,
    params: Bound,
}

impl Query {
    fn new(sql: &str) -> Self {
        Self {
            sql: sql.to_owned(),
            params: Vec::new(),
        }
    }
    fn push(&mut self, clause: &str) {
        self.sql.push_str(clause);
    }
    fn bind(&mut self, clause: &str, value: impl ToSql + Sync + Send + 'static) {
        self.params.push(Box::new(value));
        let at = format!("${}", self.params.len());
        self.sql.push_str(&clause.replacen('?', &at, 1));
    }
    fn rows(&self, c: &mut Conn<'_, '_>) -> Result<Vec<postgres::Row>> {
        let params: Vec<&(dyn ToSql + Sync)> = self.params.iter().map(|p| &**p as _).collect();
        c.rows(&self.sql, &params)
    }
}

/// Cards from rows of `card` and the status category.
fn cards(rows: &[postgres::Row]) -> Result<Vec<ItemCard>> {
    rows.iter()
        .map(|row| {
            let mut card: ItemCard = decode(col(row, 0)?)?;
            let category = serde_json::Value::String(col(row, 1)?);
            card.status_category = Some(serde_json::from_value(category).map_err(json_error)?);
            Ok(card)
        })
        .collect()
}

fn status(c: &mut Conn<'_, '_>, id: StatusId) -> Result<Status> {
    c.data("statuses", id, "status")
}

fn is_open(c: &mut Conn<'_, '_>, id: StatusId) -> Result<bool> {
    Ok(status(c, id)?.category != StatusCategory::Done)
}

fn project(c: &mut Conn<'_, '_>, card: &mut ItemCard) -> Result<()> {
    card.status_category = Some(status(c, card.status_id)?.category);
    Ok(())
}

/// The stored detail of `id` with its status category.
fn load(c: &mut Conn<'_, '_>, id: ItemId, what: &'static str) -> Result<ItemDetail> {
    let mut detail: ItemDetail = c.data("items", id, what)?;
    project(c, &mut detail.card)?;
    Ok(detail)
}

/// The item's subscriptions, in agent order.
fn subscribers(c: &mut Conn<'_, '_>, item: ItemId) -> Result<Vec<board_core::SubscriptionRef>> {
    c.rows(
        "SELECT a.data,s.level FROM @.item_subscribers s JOIN @.agents a ON a.id=s.agent \
         WHERE s.item=$1 ORDER BY s.agent",
        &[&item.to_string()],
    )?
    .iter()
    .map(|row| {
        let agent: board_core::Agent = decode(col(row, 0)?)?;
        Ok(board_core::SubscriptionRef {
            agent: AgentRef::from(&agent),
            level: serde_json::from_value(serde_json::Value::String(col(row, 1)?))
                .map_err(crate::store::db::json_error)?,
        })
    })
    .collect()
}

// The child tables of an item: `table(item_column,columns) SELECT ...`,
// with the item id as `$1` and one array per column.
const LABELS: &str = "item_labels(item_id,label_id) SELECT $1,unnest($2::text[])";
const PULL_REQUESTS: &str = "item_pull_requests(item,owner,repo,number) \
    SELECT $1,* FROM unnest($2::text[],$3::text[],$4::int8[])";
const LINKS: &str = "item_links(item_id,position,data,kind,target) SELECT $1,o-1,d,k,t \
    FROM unnest($2::text[],$3::text[],$4::text[]) WITH ORDINALITY AS u(d,k,t,o)";
const FIELDS: &str = "item_fields(item,key,value) SELECT $1,* FROM unnest($2::text[],$3::text[])";

/// Replaces an item's rows of one child table (see [`LABELS`]).
fn replace<T: Default + PartialEq>(
    c: &mut Conn<'_, '_>,
    spec: &str,
    (old, new): (Option<&T>, &T),
    params: crate::store::db::Params<'_>,
) -> Result<()> {
    let empty = T::default();
    let old = old.unwrap_or(&empty);
    if old == new {
        return Ok(());
    }
    let (name, columns) = spec.split_once('(').unwrap_or((spec, ""));
    let item = columns.split(',').next().unwrap_or_default();
    if old != &empty {
        c.exec(
            &format!("DELETE FROM @.{name} WHERE {item}=$1"),
            &params[..1],
        )?;
    }
    if new != &empty {
        c.exec(&format!("INSERT INTO @.{spec}"), params)?;
    }
    Ok(())
}

/// The stored card and detail of an item: without its status category,
/// mentions, dependencies and relations, which other rows hold.
fn stored(t: &ItemDetail) -> Result<(String, String)> {
    let mut stored = t.clone();
    stored.card.status_category = None;
    stored.card.milestone = None;
    stored.mentions.clear();
    stored.dependencies.clear();
    stored.dependents.clear();
    stored.active_waits.clear();
    stored.relations = board_core::ItemRelations::default();
    Ok((encode(&stored.card)?, encode(&stored)?))
}

/// The subscriber ids of an item and the level of each, in id order.
fn subscriber_rows(t: &ItemDetail) -> Result<(Vec<String>, Vec<String>)> {
    let level = |agent: &AgentId| {
        let found = t.subscribers.iter().find(|s| s.agent.id == *agent);
        enum_text(&found.map_or_else(SubscriptionLevel::default, |s| s.level))
    };
    let ids = &t.card.subscriber_ids;
    let levels = ids.iter().map(level).collect::<Result<Vec<_>>>()?;
    Ok((ids.iter().map(ToString::to_string).collect(), levels))
}

/// Writes the version, comment count, times and stored copies of an item
/// in one statement, for a write that changes no other column. No child
/// row of the item is read or written.
fn write_row(c: &mut Conn<'_, '_>, t: &ItemDetail) -> Result<()> {
    let (card, data) = stored(t)?;
    let k = &t.card;
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &k.id.to_string(), &integer(k.version)?, &integer(k.comment_count)?, &k.updated_at.0,
        &k.owner_liveness_at().map(|at| at.0), &card, &data,
    ];
    c.exec(
        "UPDATE @.items SET version=$2,comment_count=$3,updated_at=$4,owner_active_at=$5,\
         card=$6,data=$7 WHERE id=$1",
        params,
    )?;
    Ok(())
}

/// Writes the subscriber rows of an item: a removed row goes, a new row
/// comes and a changed level is set. The other rows are not written.
fn write_subscribers(c: &mut Conn<'_, '_>, old: Option<&ItemDetail>, t: &ItemDetail) -> Result<()> {
    let id = t.card.id.to_string();
    let (prior, previous_levels) = old.map(subscriber_rows).transpose()?.unwrap_or_default();
    let (agents, levels) = subscriber_rows(t)?;
    if agents == prior && levels == previous_levels {
        return Ok(());
    }
    if prior.iter().any(|agent| !agents.contains(agent)) {
        c.exec(
            "DELETE FROM @.item_subscribers WHERE item=$1 AND agent<>ALL($2::text[])",
            &[&id, &agents],
        )?;
    }
    let previous = prior.iter().zip(&previous_levels);
    let mut current = agents.iter().zip(&levels);
    if current.all(|row| previous.clone().any(|old| old == row)) {
        return Ok(());
    }
    c.exec(
        "INSERT INTO @.item_subscribers AS s(item,agent,level) SELECT $1,* \
         FROM unnest($2::text[],$3::text[]) ON CONFLICT(item,agent) \
         DO UPDATE SET level=excluded.level WHERE s.level<>excluded.level",
        &[&id, &agents, &levels],
    )?;
    Ok(())
}

/// Writes an item row and its label, pull request, subscriber, link and
/// field rows. Mentions, dependencies and relations stay in their tables.
fn save(
    c: &mut Conn<'_, '_>,
    old: Option<&ItemDetail>,
    t: &ItemDetail,
    fingerprint: Option<&Fingerprint>,
) -> Result<()> {
    let k = &t.card;
    board_core::field::validate_fields(&k.fields).map_err(invalid)?;
    let (card, data) = stored(t)?;
    let id = k.id.to_string();
    let title_fold = k.title.as_str().to_lowercase();
    let opt = |v: Option<u64>| v.map(integer).transpose();
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &id, &k.board_id.to_string(), &enum_text(&k.kind)?, &k.status_id.to_string(), &integer(k.number)?,
        &k.key.as_ref().map(board_core::ItemKey::as_str), &fingerprint.map(ToString::to_string), &k.title.as_str(),
        &t.description.as_str(), &k.owner.as_ref().map(|o| o.id.to_string()), &k.waiting_on.as_ref().map(|a| a.id.to_string()),
        &k.waiting_by.as_ref().map(|a| a.id.to_string()), &k.waiting_question.as_deref(), &k.waiting_since.map(|at| at.0),
        &k.priority.level(), &k.estimate.map(|e| i64::from(e.points())), &k.due.map(|d| d.to_string()), &k.rank.as_str(),
        &k.project_id.map(|v| v.to_string()), &k.parent_id.map(|v| v.to_string()), &integer(k.version)?,
        &integer(k.comment_count)?, &integer(k.attachment_count)?, &opt(k.child_count)?, &opt(k.open_child_count)?,
        &integer(k.open_deps.unwrap_or(0))?, &integer(k.dep_count.unwrap_or(0))?, &opt(k.task_count)?,
        &opt(k.open_task_count)?, &k.created_by.id.to_string(), &k.created_by.name.as_str(), &k.created_at.0,
        &k.updated_at.0, &k.status_changed_at.0, &k.claimed_at.map(|v| v.0), &k.owner_liveness_at().map(|v| v.0),
        &k.completed_at.map(|v| v.0), &card, &data, &title_fold, &k.owner_assigned_at.map(|v| v.0),
    ];
    c.exec(
        "INSERT INTO @.items(id,board_id,kind,status_id,number,key,key_fingerprint,title,description,owner,\
         waiting_on,waiting_by,waiting_question,waiting_since,priority,estimate,due,rank,project_id,parent_id,\
         version,comment_count,attachment_count,child_count,open_child_count,open_deps,dep_count,task_count,\
         open_task_count,created_by,created_by_name,created_at,updated_at,status_changed_at,claimed_at,\
         owner_active_at,completed_at,card,data,title_fold,owner_assigned_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,\
         $13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,$32,$33,$34,$35,$36,\
         $37,$38,$39,$40,$41) \
         ON CONFLICT(id) DO UPDATE SET status_id=excluded.status_id,title=excluded.title,\
         description=excluded.description,owner=excluded.owner,waiting_on=excluded.waiting_on,\
         waiting_by=excluded.waiting_by,waiting_question=excluded.waiting_question,\
         waiting_since=excluded.waiting_since,priority=excluded.priority,estimate=excluded.estimate,\
         due=excluded.due,rank=excluded.rank,project_id=excluded.project_id,parent_id=excluded.parent_id,\
         version=excluded.version,comment_count=excluded.comment_count,\
         attachment_count=excluded.attachment_count,child_count=excluded.child_count,\
         open_child_count=excluded.open_child_count,open_deps=excluded.open_deps,dep_count=excluded.dep_count,\
         task_count=excluded.task_count,open_task_count=excluded.open_task_count,updated_at=excluded.updated_at,\
         status_changed_at=excluded.status_changed_at,claimed_at=excluded.claimed_at,\
         owner_active_at=excluded.owner_active_at,completed_at=excluded.completed_at,card=excluded.card,\
         data=excluded.data,title_fold=excluded.title_fold,owner_assigned_at=excluded.owner_assigned_at",
        params,
    )?;
    let texts = |values: &mut dyn Iterator<Item = String>| values.collect::<Vec<_>>();
    let labels = texts(&mut k.labels.iter().map(ToString::to_string));
    let previous = old.map(|item| &item.card);
    let rows = (previous.map(|card| &card.labels), &k.labels);
    replace(c, LABELS, rows, &[&id, &labels])?;
    let prs = &k.pull_requests;
    let owners = texts(&mut prs.iter().map(|r| r.owner().to_owned()));
    let repos = texts(&mut prs.iter().map(|r| r.repo().to_owned()));
    let numbers: Vec<i64> = prs.iter().map(|r| i64::from(r.number())).collect();
    let rows = (previous.map(|card| &card.pull_requests), prs);
    replace(c, PULL_REQUESTS, rows, &[&id, &owners, &repos, &numbers])?;
    write_subscribers(c, old, t)?;
    let links = t.links.iter().map(encode).collect::<Result<Vec<_>>>()?;
    let kinds = texts(&mut t.links.iter().map(|l| l.kind.as_str().to_owned()));
    let targets = texts(&mut t.links.iter().map(|l| l.target.as_str().to_owned()));
    let rows = (old.map(|item| &item.links), &t.links);
    replace(c, LINKS, rows, &[&id, &links, &kinds, &targets])?;
    let keys = texts(&mut k.fields.keys().map(|v| v.as_str().to_owned()));
    let values = texts(&mut k.fields.values().map(|v| v.as_str().to_owned()));
    let rows = (previous.map(|card| &card.fields), &k.fields);
    replace(c, FIELDS, rows, &[&id, &keys, &values])?;
    Ok(())
}

pub(super) fn precondition(item: &ItemCard, pre: Precondition) -> Result<()> {
    if pre.if_version.is_some_and(|v| v != item.version) {
        return Err(StoreError::Conflict(ConflictReason::VersionMismatch {
            current_version: item.version,
        }));
    }
    if pre.if_status.is_some_and(|v| v != item.status_id) {
        return Err(StoreError::Conflict(ConflictReason::StatusMismatch {
            current_status: item.status_id,
        }));
    }
    if let Some(expected) = pre.if_owner
        && item.owner.as_ref().map(|owner| owner.id) != expected
    {
        return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: item.owner.clone(),
        }));
    }
    Ok(())
}

/// The actor's membership of the item's board. A hosted outsider sees no
/// board (the write's error mapping then hides the item).
fn member(m: &mut Mutation<'_, '_>, board: BoardId, what: &'static str) -> Result<()> {
    super::member(m, board).map_err(|error| match error {
        StoreError::NotFound { .. } | StoreError::Conflict(ConflictReason::NotAMember { .. })
            if m.admin_grants_only && !m.ctx.actor.is_local_admin() =>
        {
            StoreError::NotFound { what }
        }
        error => error,
    })
}

/// Under the owner move policy only the owner, a board admin or the local
/// administrator moves an owned item. An unowned item is open to a claim
/// when `unowned_claim` is set.
fn move_policy(m: &mut Mutation<'_, '_>, item: &ItemCard, unowned_claim: bool) -> Result<()> {
    let board: Board = m.c.data("boards", item.board_id, "board")?;
    let owner = item.owner.as_ref().map(|o| o.id);
    if board.move_policy != MovePolicy::Owner
        || (unowned_claim && owner.is_none())
        || m.ctx.actor.is_local_admin()
        || owner.is_some_and(|o| Some(o) == m.ctx.actor.id())
        || uses_board_admin(m, item.board_id)?
    {
        return Ok(());
    }
    Err(StoreError::Conflict(ConflictReason::OwnerOnly {
        owner: item.owner.clone(),
    }))
}

/// Whether the actor is an admin of `board`. A hosted keyed result keeps
/// that admin grant in its proof.
fn uses_board_admin(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<bool> {
    let Some(agent) = m.ctx.actor.id() else {
        return Ok(false);
    };
    let admin = m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2 \
         AND role='admin')",
        &[&board.to_string(), &agent.to_string()],
    )?;
    if admin && m.admin_grants_only && !m.checked_boards.contains(&(board, true)) {
        m.checked_boards.push((board, true));
    }
    Ok(admin)
}

/// An active agent, refused when it is not.
fn active_agent(c: &mut Conn<'_, '_>, id: AgentId) -> Result<AgentRef> {
    let agent: board_core::Agent = c.data("agents", id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Err(invalid(
            "owners, subscribers and waited-on agents must be active",
        ));
    }
    Ok(AgentRef::from(&agent))
}

/// The status `id` of the board and kind, or the first of `fallback`.
fn target(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    kind: board_core::ItemKind,
    id: Option<StatusId>,
    fallback: StatusCategory,
) -> Result<Status> {
    let statuses = super::statuses(c, board, kind)?;
    if let Some(id) = id {
        return statuses
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| invalid("status must belong to the board"));
    }
    statuses
        .into_iter()
        .find(|s| s.category == fallback)
        .ok_or_else(|| {
            invalid(format!(
                "board has no {} status; specify to_status",
                fallback.as_str()
            ))
        })
}

/// Whether the task duplicates another one.
fn is_duplicate(c: &mut Conn<'_, '_>, item: ItemId) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_relations WHERE kind='duplicates' AND a=$1)",
        &[&item.to_string()],
    )
}

/// A task enters a Duplicate status only through `mark_duplicate`.
fn guard_duplicate(c: &mut Conn<'_, '_>, item: &ItemCard, to: &Status) -> Result<()> {
    if item.kind == board_core::ItemKind::Task
        && to.role == Some(StatusRole::Duplicate)
        && to.id != item.status_id
        && !is_duplicate(c, item.id)?
    {
        return Err(StoreError::Conflict(
            ConflictReason::MarkDuplicateRequired { status: to.id },
        ));
    }
    Ok(())
}

/// The status change of a transition, or `None` within one status.
fn status_change(
    c: &mut Conn<'_, '_>,
    from: StatusId,
    to: StatusId,
) -> Result<Option<Vec<ItemChange>>> {
    if from == to {
        return Ok(None);
    }
    let mut snapshot = |id| {
        status(c, id).map(|s| board_core::StatusSnapshot {
            id: s.id,
            name: s.name,
            category: s.category,
        })
    };
    let from = snapshot(from)?;
    Ok(Some(vec![ItemChange::Status {
        from,
        to: snapshot(to)?,
    }]))
}

/// A snapshot of `id`, with its board when that is not `board`.
fn snapshot(c: &mut Conn<'_, '_>, id: ItemId, board: BoardId) -> Result<ItemSnapshot> {
    let item: ItemDetail = c.data("items", id, "item")?;
    let board = if item.card.board_id == board {
        None
    } else {
        let board: Board = c.data("boards", item.card.board_id, "board")?;
        Some(ItemBoard {
            id: board.id,
            slug: board.slug,
        })
    };
    let (number, title) = (item.card.number, item.card.title);
    Ok(ItemSnapshot {
        id,
        number,
        title,
        board,
    })
}

fn label_snapshot(
    c: &mut Conn<'_, '_>,
    id: board_core::LabelId,
) -> Result<board_core::LabelSnapshot> {
    let label: board_core::Label = c.data("labels", id, "label")?;
    let (name, color) = (label.name, label.color);
    Ok(board_core::LabelSnapshot { id, name, color })
}

/// Appends an item event in this transaction (see [`emit_all`]).
fn emit(m: &mut Mutation<'_, '_>, board: BoardId, item: ItemId, body: EventBody) -> Result<()> {
    emit_all(m, vec![(board, item, body)])
}

/// Appends one item event whose project column is `project`.
fn emit_in(
    m: &mut Mutation<'_, '_>,
    (board, item): (BoardId, ItemId),
    body: EventBody,
    project: Option<ProjectId>,
) -> Result<()> {
    let project = project.map(|p| p.to_string());
    emit_chunk(m, vec![(board, item, body)], (true, project.as_deref()))
}

/// Appends item events in order, in statements of [`CHUNK`] rows. Each row names its
/// item and project when it is written: the runtime role only appends
/// events. The next seq and the actor's parent are read under the
/// workspace write lock.
fn emit_all(m: &mut Mutation<'_, '_>, events: Vec<(BoardId, ItemId, EventBody)>) -> Result<()> {
    let mut events = events.into_iter().peekable();
    while events.peek().is_some() {
        emit_chunk(m, events.by_ref().take(CHUNK).collect(), (false, None))?;
    }
    Ok(())
}

/// With `(true, project)`, every row names that project.
fn emit_chunk(
    m: &mut Mutation<'_, '_>,
    events: Vec<(BoardId, ItemId, EventBody)>,
    project: (bool, Option<&str>),
) -> Result<()> {
    let events = insert_events(m, events, project)?;
    let mut scopes = Vec::with_capacity(events.len());
    for event in events {
        scopes.push((integer(event.seq.0)?, event.board_scope()));
        // The event is in the log before its notices read the write's state,
        // as in the SQLite store.
        record_mentions(m, &event)?;
        crate::store::notify::notify(m, &event)?;
        m.events.push(Arc::new(event));
    }
    crate::store::db::insert_event_scopes(&mut m.c, scopes)
}

fn insert_events(
    m: &mut Mutation<'_, '_>,
    events: Vec<(BoardId, impl Into<Option<ItemId>>, EventBody)>,
    project: (bool, Option<&str>),
) -> Result<Vec<board_core::Event>> {
    let (actor, surface, client_session) = (
        m.ctx.actor.id(),
        m.ctx.stored_surface(),
        m.ctx.stored_client_session(),
    );
    let via = m.ctx.actor.is_on_behalf_of();
    let via = via.then_some(board_core::EventVia::LocalAdmin);
    let (mut tags, mut boards, mut items, mut froms, mut kinds, mut datas, mut rows) =
        (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    for (board, item, body) in events {
        let item = item.into();
        #[rustfmt::skip]
        let from_project = match &body {
            EventBody::ItemUpdated { changes: Some(changes), .. } => changes.iter().find_map(|change| {
                let ItemChange::ProjectId { from: Some(from), .. } = change else { return None };
                Some(from.id.to_string())
            }),
            _ => None,
        };
        let mut json = serde_json::to_value(body).map_err(json_error)?;
        board_core::strip_agent_presence(&mut json);
        let body: EventBody = serde_json::from_value(json.clone()).map_err(json_error)?;
        let tag = board_core::EventTag(rand::random());
        tags.push(i64::from(tag.0));
        boards.push(board.to_string());
        items.push(item.map(|id| id.to_string()));
        froms.push(from_project);
        kinds.push(body.kind().as_str().to_owned());
        datas.push(encode(&json["data"])?);
        rows.push((tag, board, item, body));
    }
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &m.ctx.now.0, &actor.map(|a| a.to_string()), &m.ctx.actor.name(),
        &via.as_ref().map(enum_text).transpose()?, &surface.map(board_core::Surface::as_str),
        &client_session, &tags, &boards, &items, &froms, &kinds, &datas, &project.0, &project.1,
    ];
    let inserted = m.c.rows(
        "INSERT INTO @.events(seq,tag,at,board_id,item_id,project_id,from_project_id,actor,actor_name,\
         actor_parent,via,surface,client_session,kind,data) SELECT n.seq+u.o,u.t,$1,u.b,u.i,CASE WHEN $13 THEN $14::text \
         ELSE (SELECT project_id FROM @.items WHERE id=u.i) END,u.f,$2,$3,(SELECT parent FROM @.agents WHERE id=$2),\
         $4,$5,$6,u.k,u.d FROM (SELECT COALESCE(MAX(seq),0) AS seq FROM @.events) n, \
         unnest($7::int8[],$8::text[],$9::text[],$10::text[],$11::text[],$12::text[]) \
         WITH ORDINALITY AS u(t,b,i,f,k,d,o) RETURNING seq,actor_parent",
        params,
    )?;
    let mut seqs = inserted
        .iter()
        .map(|row| Ok((col::<i64>(row, 0)?, col(row, 1)?)))
        .collect::<Result<Vec<(i64, Option<String>)>>>()?;
    seqs.sort_unstable();
    let mut events = Vec::with_capacity(seqs.len());
    for ((seq, actor_parent), (tag, board, item, body)) in seqs.into_iter().zip(rows) {
        events.push(board_core::Event {
            seq: board_core::Seq(crate::store::db::unsigned(seq)?),
            tag,
            at: m.ctx.now,
            actor,
            actor_name: m.ctx.actor.name().to_owned(),
            actor_parent: actor_parent
                .map(|p| p.parse().map_err(invalid))
                .transpose()?,
            via,
            board: Some(board),
            item,
            body,
            surface,
            client_session: client_session.map(str::to_owned),
            redacted: false,
        });
    }
    Ok(events)
}

fn member_count(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<usize> {
    let row = m.c.row(
        "SELECT count(*) FROM @.board_members WHERE board_id=$1",
        &[&board.to_string()],
    )?;
    usize::try_from(col::<i64>(&row, 0)?).map_err(invalid)
}

fn join_subscribers(m: &mut Mutation<'_, '_>, board: BoardId, agents: Vec<AgentRef>) -> Result<()> {
    if agents.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = agents.iter().map(|agent| agent.id.to_string()).collect();
    m.c.exec(
        "INSERT INTO @.board_members(board_id,agent_id,joined_at,role) \
         SELECT $1,unnest($2::text[]),$3,'member'",
        &[&board.to_string(), &ids, &m.ctx.now.0],
    )?;
    let recipients = agents.iter().map(|agent| agent.id).collect();
    let joins = agents
        .into_iter()
        .map(|agent| {
            (
                board,
                None,
                EventBody::MemberJoined {
                    board_id: board,
                    agent,
                    auto: true,
                    admin: false,
                    role: None,
                },
            )
        })
        .collect();
    let events = insert_events(m, joins, (true, None))?;
    let scopes = events
        .iter()
        .map(|event| Ok((integer(event.seq.0)?, event.board_scope())))
        .collect::<Result<_>>()?;
    crate::store::db::insert_event_scopes(&mut m.c, scopes)?;
    let board: Board = m.c.data("boards", board, "board")?;
    crate::store::notify::notify_on_board(m, &board.summary(), &events, &recipients)?;
    m.events.extend(events.into_iter().map(Arc::new));
    Ok(())
}

/// Records an event that changes mentions: the activity filter and the
/// rate limits of the `mentioned` notices read it. The row holds the
/// time of the event (`ctx.now`), not the write time (`now_at_write`):
/// the rate windows of the notices compare against `ctx.now` too, as in
/// the SQLite store.
fn record_mentions(m: &mut Mutation<'_, '_>, event: &board_core::Event) -> Result<()> {
    let (EventBody::ItemCreated {
        changes: Some(changes),
        ..
    }
    | EventBody::ItemUpdated {
        changes: Some(changes),
        ..
    }
    | EventBody::CommentAdded {
        changes: Some(changes),
        ..
    }
    | EventBody::CommentEdited {
        changes: Some(changes),
        ..
    }) = &event.body
    else {
        return Ok(());
    };
    if !changes
        .iter()
        .any(|change| matches!(change, ItemChange::Mentions { .. }))
    {
        return Ok(());
    }
    let item = event
        .item
        .ok_or_else(|| StoreError::Internal("mention event requires an item".into()))?;
    m.c.exec(
        "INSERT INTO @.mention_events(seq,item,actor,at) VALUES($1,$2,$3,$4)",
        &[
            &integer(event.seq.0)?,
            &item.to_string(),
            &event.actor.map(|actor| actor.to_string()),
            &event.at.0,
        ],
    )?;
    Ok(())
}

/// Moves the child counters of a parent task or the task counters of a
/// project, and records them.
fn counter(m: &mut Mutation<'_, '_>, id: ItemId, delta: i64, open: i64) -> Result<()> {
    if delta == 0 && open == 0 {
        return Ok(());
    }
    let what = if matches!(id, ItemId::Task(_)) {
        "parent item"
    } else {
        "project"
    };
    let mut item: ItemDetail = m.c.data("items", id, what)?;
    let body = adjust(&mut item, delta, open)?;
    write_rows(&mut m.c, std::slice::from_ref(&item))?;
    emit(m, item.card.board_id, id, body)
}

/// Moves the child counters of a parent task or the task counters of a
/// project, with the event that records them.
fn adjust(item: &mut ItemDetail, delta: i64, open: i64) -> Result<EventBody> {
    let (id, card) = (item.card.id, &mut item.card);
    let task = matches!(id, ItemId::Task(_));
    let (count, opened) = if task {
        (&mut card.child_count, &mut card.open_child_count)
    } else {
        (&mut card.task_count, &mut card.open_task_count)
    };
    for (value, delta) in [(count, delta), (opened, open)] {
        let next = value.unwrap_or(0).checked_add_signed(delta);
        *value = Some(next.ok_or_else(|| StoreError::Internal("invalid item counter".into()))?);
    }
    #[rustfmt::skip]
    return Ok(EventBody::ItemCounters {
        item_id: id, comment_count: card.comment_count, child_count: card.child_count.filter(|_| task),
        open_child_count: card.open_child_count.filter(|_| task), task_count: card.task_count,
        open_task_count: card.open_task_count,
    });
}

/// The parent and project counters of an item that joins (`1`) or leaves
/// (`-1`) them, or (`0`) changes only its open state by `open`.
fn counters(m: &mut Mutation<'_, '_>, card: &ItemCard, delta: i64, open: i64) -> Result<()> {
    if let Some(project) = card.project_id {
        counter(m, project.into(), delta, open)?;
    }
    if let Some(parent) = card.parent_id {
        counter(m, parent.into(), delta, open)?;
    }
    Ok(())
}

/// The owner's own write refreshes its activity time.
fn refresh_activity(m: &Mutation<'_, '_>, card: &mut ItemCard) -> Option<AgentRef> {
    let owner = card.owner.as_ref()?;
    if Some(owner.id) != m.ctx.actor.id() {
        return None;
    }
    card.owner_active_at = Some(board_core::Timestamp(
        card.owner_active_at
            .map_or(m.ctx.now.0, |old| old.0.max(m.ctx.now.0)),
    ));
    Some(owner.clone())
}

/// A new version of the item, saved.
fn changed(
    m: &mut Mutation<'_, '_>,
    old: &ItemDetail,
    t: &mut ItemDetail,
    activity: bool,
) -> Result<()> {
    if activity {
        refresh_activity(m, &mut t.card);
    }
    t.card.version += 1;
    t.card.updated_at = m.ctx.now;
    project(&mut m.c, &mut t.card)?;
    save(&mut m.c, Some(old), t, None)
}

/// The nearest card in the column before (`descending`) or after `bound`.
fn neighbor(
    c: &mut Conn<'_, '_>,
    status: StatusId,
    excluded: &str,
    bound: Option<&ItemCard>,
    descending: bool,
) -> Result<Option<ItemCard>> {
    let (op, order) = if descending { ("<", "DESC") } else { (">", "") };
    let bound = bound.map(|card| (card.rank.as_str(), card.id.to_string()));
    let (rank, id) = (
        bound.as_ref().map(|b| b.0),
        bound.as_ref().map(|b| b.1.as_str()),
    );
    let sql = format!(
        "SELECT card FROM @.items WHERE status_id=$1 AND id<>$2 \
         AND ($3::text IS NULL OR (rank,id){op}($3,$4)) ORDER BY rank {order},id {order} LIMIT 1"
    );
    c.opt(&sql, &[&status.to_string(), &excluded, &rank, &id])?
        .map(|row| decode(col(&row, 0)?))
        .transpose()
}

/// The rows that one batched statement binds.
const CHUNK: usize = 256;

/// The rank of a new or moved item at `position` in the column. A rank that
/// grows too long spaces the whole column again first.
fn rank(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    status: StatusId,
    position: Position,
    old: Option<&ItemCard>,
) -> Result<Rank> {
    let excluded = old.map_or(String::new(), |t| t.id.to_string());
    if matches!(position, Position::Before(id) | Position::After(id) if Some(id) == old.map(|t| t.id))
    {
        return old
            .filter(|t| t.status_id == status)
            .map(|t| t.rank.clone())
            .ok_or_else(|| invalid("position item is in another column"));
    }
    let (before, after) = match position {
        Position::Top => (None, neighbor(&mut m.c, status, &excluded, None, false)?),
        Position::Bottom => (neighbor(&mut m.c, status, &excluded, None, true)?, None),
        Position::Before(id) | Position::After(id) => {
            let t: ItemDetail = m.c.data("items", id, "position item")?;
            if t.card.status_id != status {
                return Err(invalid("position item is in another column"));
            }
            if matches!(position, Position::Before(_)) {
                let before = neighbor(&mut m.c, status, &excluded, Some(&t.card), true)?;
                (before, Some(t.card))
            } else {
                let after = neighbor(&mut m.c, status, &excluded, Some(&t.card), false)?;
                (Some(t.card), after)
            }
        }
    };
    if let Some(old) = old
        && old.status_id == status
        && before.as_ref().is_none_or(|b| b.rank < old.rank)
        && after.as_ref().is_none_or(|a| old.rank < a.rank)
    {
        return Ok(old.rank.clone());
    }
    let value = Rank::between(
        before.as_ref().map(|t| &t.rank),
        after.as_ref().map(|t| &t.rank),
    )
    .map_err(invalid)?;
    if value.len() <= board_core::limits::MAX_RANK_LEN {
        return Ok(value);
    }
    let ids: Vec<String> =
        m.c.rows(
            "SELECT id FROM @.items WHERE status_id=$1 ORDER BY rank,id",
            &[&status.to_string()],
        )?
        .iter()
        .map(|row| col(row, 0))
        .collect::<Result<_>>()?;
    let ranks: Vec<String> = Rank::spaced(ids.len())
        .map_err(invalid)?
        .iter()
        .map(|r| r.as_str().to_owned())
        .collect();
    // Bounded chunks: the rank and its copy in the stored card and detail
    // change in SQL, and no child row of an item is written.
    for (ids, ranks) in ids.chunks(CHUNK).zip(ranks.chunks(CHUNK)) {
        m.c.exec(
            "UPDATE @.items i SET rank=u.r,card=jsonb_set(i.card::jsonb,'{rank}',to_jsonb(u.r))::text,\
             data=jsonb_set(i.data::jsonb,'{rank}',to_jsonb(u.r))::text \
             FROM unnest($1::text[],$2::text[]) AS u(id,r) WHERE i.id=u.id",
            &[&ids, &ranks],
        )?;
    }
    m.emit(Some(board), EventBody::ColumnReranked { status_id: status })?;
    let refreshed = old
        .map(|t| m.c.data::<ItemDetail>("items", t.id, "item"))
        .transpose()?;
    rank(
        m,
        board,
        status,
        position,
        refreshed.as_ref().map(|t| &t.card),
    )
}

/// Puts the item at `position` in `status`, with its parent and project
/// counters and its status times.
fn relocate(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    status: &Status,
    position: Position,
) -> Result<()> {
    t.card.rank = rank(m, t.card.board_id, status.id, position, Some(&t.card))?;
    if t.card.status_id != status.id {
        let open = i64::from(status.category != StatusCategory::Done)
            - i64::from(is_open(&mut m.c, t.card.status_id)?);
        counters(m, &t.card, 0, open)?;
        if open == 1 && t.card.kind == board_core::ItemKind::Task {
            t.card.owner_assigned_at = t.card.owner.as_ref().map(|_| m.ctx.now);
        }
        t.card.status_id = status.id;
        t.card.status_changed_at = m.ctx.now;
        t.card.completed_at = (status.category == StatusCategory::Done).then_some(m.ctx.now);
    }
    Ok(())
}

/// Moves the item into a status of its board (`id`, else the first of
/// `fallback`). With a `position` the item is placed in that column, its
/// own column too; without one only a new column moves it, to the bottom.
/// A task that leaves the done category loses its duplicate relation.
fn enter(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    id: Option<StatusId>,
    fallback: StatusCategory,
    position: Option<Position>,
) -> Result<Option<board_core::ClearedRelation>> {
    let card = &t.card;
    let status = target(&mut m.c, card.board_id, card.kind, id, fallback)?;
    guard_duplicate(&mut m.c, card, &status)?;
    if position.is_none() && status.id == card.status_id {
        return Ok(None);
    }
    let (was_open, open) = (
        is_open(&mut m.c, card.status_id)?,
        status.category != StatusCategory::Done,
    );
    relocate(m, t, &status, position.unwrap_or(Position::Bottom))?;
    if !was_open && open {
        return relations::clear_duplicate(m, t);
    }
    Ok(None)
}

/// Recounts the dependents of a task whose open state changed (`was_open`
/// before the write).
fn reopened(
    m: &mut Mutation<'_, '_>,
    (card, was_open): (&ItemCard, bool),
    cleared: Option<&board_core::ClearedRelation>,
) -> Result<()> {
    if was_open != is_open(&mut m.c, card.status_id)? {
        deps::refresh(m, &[card.board_id], &[(card.id, cleared)])?;
    }
    Ok(())
}

/// The parent and project counters of the items of a status whose open
/// state changes by `open`, one event each. With `per_item`, it writes the
/// counters without events and returns their value before the change.
pub(in crate::store) fn status_counters(
    m: &mut Mutation<'_, '_>,
    status: StatusId,
    open: i64,
    per_item: bool,
) -> Result<Running> {
    let mut links = Vec::new();
    for column in ["project_id", "parent_id"] {
        let sql = format!(
            "SELECT {column},count(*) FROM @.items WHERE status_id=$1 AND {column} IS NOT NULL \
             GROUP BY {column} ORDER BY {column}"
        );
        for row in m.c.rows(&sql, &[&status.to_string()])? {
            let link: ItemId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
            links.push((link, col::<i64>(&row, 1)? * open));
        }
    }
    let deltas: std::collections::HashMap<_, _> = links.iter().copied().collect();
    let ids: Vec<_> = links.iter().map(|(link, _)| *link).collect();
    let mut before = Running::new();
    chunked(m, &ids, |_, batch, mut t| {
        let open = deltas.get(&t.card.id).copied().unwrap_or(0);
        let body = adjust(&mut t, 0, open)?;
        if per_item {
            let mut start = body.clone();
            step(&mut start, -open)?;
            before.insert(t.card.id, (t.card.board_id, start));
        } else {
            batch.events.push((t.card.board_id, t.card.id, body));
        }
        batch.rows.push(t);
        Ok(())
    })?;
    Ok(before)
}

/// The counter events of the parents and projects that an item opens or
/// closes one at a time: each link with its board and its counters so far.
pub(in crate::store) type Running = std::collections::HashMap<ItemId, (BoardId, EventBody)>;

/// Moves the open count of a counters event by `open`.
fn step(body: &mut EventBody, open: i64) -> Result<()> {
    if let EventBody::ItemCounters {
        item_id,
        open_child_count,
        open_task_count,
        ..
    } = body
    {
        let value = if matches!(item_id, ItemId::Task(_)) {
            open_child_count
        } else {
            open_task_count
        };
        let next = value.unwrap_or(0).checked_add_signed(open);
        *value = Some(next.ok_or_else(|| StoreError::Internal("invalid item counter".into()))?);
    }
    Ok(())
}

/// The item ids that a statement selects with one bound value.
pub(super) fn item_ids(c: &mut Conn<'_, '_>, sql: &str, value: &str) -> Result<Vec<ItemId>> {
    c.rows(sql, &[&value])?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect()
}

/// The items of a status that duplicate another task.
fn linked(c: &mut Conn<'_, '_>, status: StatusId) -> Result<Vec<ItemId>> {
    let sql = "SELECT r.a FROM @.item_relations r JOIN @.items i ON i.id=r.a \
        WHERE r.kind='duplicates' AND i.status_id=$1";
    item_ids(c, sql, &status.to_string())
}

/// The stored items of `ids`, in that order, with their status category.
pub(super) fn load_many(c: &mut Conn<'_, '_>, ids: &[ItemId]) -> Result<Vec<ItemDetail>> {
    let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let data = item_json("i", "data");
    let sql = format!(
        "SELECT {data},s.category FROM @.items i JOIN @.statuses s ON s.id=i.status_id \
         WHERE i.id=ANY($1::text[]) ORDER BY array_position($1::text[],i.id)"
    );
    c.rows(&sql, &[&ids])?
        .iter()
        .map(|row| {
            let mut t: ItemDetail = decode(col(row, 0)?)?;
            let category = serde_json::Value::String(col(row, 1)?);
            t.card.status_category = Some(serde_json::from_value(category).map_err(json_error)?);
            Ok(t)
        })
        .collect()
}

/// Writes the status, rank, times, version, dependency and item counters
/// and stored copies of items in one statement; no child row of an item is
/// read or written.
pub(super) fn write_rows(c: &mut Conn<'_, '_>, items: &[ItemDetail]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let (mut ids, mut statuses, mut ranks, mut cards, mut datas) =
        (vec![], vec![], vec![], vec![], vec![]);
    let (mut versions, mut updated, mut changed, mut completed) = (vec![], vec![], vec![], vec![]);
    let (mut open, mut count, mut counters) = (vec![], vec![], vec![]);
    let (mut assigned, mut liveness) = (vec![], vec![]);
    for t in items {
        let (card, data) = stored(t)?;
        let k = &t.card;
        ids.push(k.id.to_string());
        statuses.push(k.status_id.to_string());
        ranks.push(k.rank.as_str().to_owned());
        cards.push(card);
        datas.push(data);
        versions.push(integer(k.version)?);
        updated.push(k.updated_at.0);
        changed.push(k.status_changed_at.0);
        completed.push(k.completed_at.map(|at| at.0));
        assigned.push(k.owner_assigned_at.map(|at| at.0));
        liveness.push(k.owner_liveness_at().map(|at| at.0));
        open.push(integer(k.open_deps.unwrap_or(0))?);
        count.push(integer(k.dep_count.unwrap_or(0))?);
        let opt = |v: Option<u64>| v.map(integer).transpose();
        let all = [
            k.child_count,
            k.open_child_count,
            k.task_count,
            k.open_task_count,
        ];
        counters.push(all.into_iter().map(opt).collect::<Result<Vec<_>>>()?);
    }
    // One array per counter column, in item order.
    let column = |at: usize| counters.iter().map(|c| c[at]).collect::<Vec<Option<i64>>>();
    let (children, open_children, tasks, open_tasks) = (column(0), column(1), column(2), column(3));
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &ids, &statuses, &ranks, &cards, &datas, &versions, &updated, &changed, &completed, &open, &count,
        &children, &open_children, &tasks, &open_tasks, &assigned, &liveness,
    ];
    c.exec(
        "UPDATE @.items i SET status_id=u.s,rank=u.r,card=u.c,data=u.d,version=u.v,updated_at=u.u,\
         status_changed_at=u.t,completed_at=u.f,open_deps=u.o,dep_count=u.n,child_count=u.cc,\
         open_child_count=u.oc,task_count=u.tc,open_task_count=u.ot,owner_assigned_at=u.a,\
         owner_active_at=u.l FROM unnest($1::text[],$2::text[],\
         $3::text[],$4::text[],$5::text[],$6::int8[],$7::int8[],$8::int8[],$9::int8[],$10::int8[],\
         $11::int8[],$12::int8[],$13::int8[],$14::int8[],$15::int8[],$16::int8[],$17::int8[]) \
         AS u(id,s,r,c,d,v,u,t,f,o,n,cc,oc,tc,ot,a,l) WHERE i.id=u.id",
        params,
    )?;
    Ok(())
}

/// The rows and events of a bulk item write that wait for the next flush.
#[derive(Default)]
pub(super) struct Batch {
    pub(super) rows: Vec<ItemDetail>,
    pub(super) events: Vec<(BoardId, ItemId, EventBody)>,
}

impl Batch {
    /// Writes the rows in one statement and appends the events in order.
    pub(super) fn flush(&mut self, m: &mut Mutation<'_, '_>) -> Result<()> {
        write_rows(&mut m.c, &std::mem::take(&mut self.rows))?;
        emit_all(m, std::mem::take(&mut self.events))
    }
}

/// Runs `each` on the items of `ids` in order, [`CHUNK`] items at a time:
/// one statement reads a chunk, and its rows and events go out before the
/// next chunk, so a bulk write holds at most one chunk of items.
pub(super) fn chunked(
    m: &mut Mutation<'_, '_>,
    ids: &[ItemId],
    mut each: impl FnMut(&mut Mutation<'_, '_>, &mut Batch, ItemDetail) -> Result<()>,
) -> Result<()> {
    let mut batch = Batch::default();
    for chunk in ids.chunks(CHUNK) {
        for t in load_many(&mut m.c, chunk)? {
            each(m, &mut batch, t)?;
        }
        batch.flush(m)?;
    }
    Ok(())
}

/// A new version of an item, at the time of the write.
fn bump(m: &Mutation<'_, '_>, t: &mut ItemDetail) {
    t.card.version += 1;
    t.card.updated_at = m.ctx.now;
}

/// The items of a status whose category changed from `old`, after the
/// status, in id order and in chunks: an update event each, the duplicate
/// relations of the tasks that leave the done category, then their
/// completion times, and the recounts of their dependents.
pub(in crate::store) fn recategorized(
    m: &mut Mutation<'_, '_>,
    s: &Status,
    old: StatusCategory,
) -> Result<()> {
    let done = |category| category == StatusCategory::Done;
    let (reopened, closed) = (done(old) && !done(s.category), done(s.category));
    let (done_changed, completed_at) = (done(old) != closed, closed.then_some(m.ctx.now));
    let sql = "SELECT id FROM @.items WHERE status_id=$1 ORDER BY id";
    let ids = item_ids(&mut m.c, sql, &s.id.to_string())?;
    let linked = if reopened {
        linked(&mut m.c, s.id)?
    } else {
        Vec::new()
    };
    let mut sources = Vec::new();
    chunked(m, &ids, |m, batch, mut t| {
        let (id, mut fields, mut cleared) = (t.card.id, vec!["status_category".to_owned()], None);
        if linked.contains(&id) {
            // The relation event of the canonical comes before this item's.
            batch.flush(m)?;
            cleared = relations::clear_duplicate(m, &mut t)?;
            if t.card.completed_at != completed_at {
                t.card.completed_at = completed_at;
                fields.push("completed_at".to_owned());
            }
            bump(m, &mut t);
            fields.push("relations".to_owned());
            batch.rows.push(t.clone());
        }
        let changes = relations::transition_changes(None, cleared.as_ref());
        #[rustfmt::skip]
        batch.events.push((s.board_id, id, EventBody::ItemUpdated { item: t.card, fields, changes, dependency_recount_boards: Vec::new() }));
        if done_changed && id.kind() == board_core::ItemKind::Task {
            sources.push((id, cleared));
        }
        Ok(())
    })?;
    if done_changed {
        chunked(m, &ids, |m, batch, mut t| {
            if t.card.completed_at != completed_at {
                t.card.completed_at = completed_at;
                bump(m, &mut t);
                #[rustfmt::skip]
                batch.events.push((s.board_id, t.card.id, EventBody::ItemUpdated {
                    item: t.card.clone(), fields: vec!["completed_at".to_owned()], changes: Some(Vec::new()),
                    dependency_recount_boards: Vec::new(),
                }));
                batch.rows.push(t);
            }
            Ok(())
        })?;
    }
    let sources: Vec<_> = sources.iter().map(|(id, c)| (*id, c.as_ref())).collect();
    deps::refresh(m, &[s.board_id], &sources)
}

/// Moves the items of a deleted status `from` to the bottom of `to`, in
/// column order and in chunks, with a move event each; `then` removes the
/// status, and the dependents of tasks whose open state changed are
/// recounted last. The counters of the parents and projects are written in
/// one pass, and their events come before each item's move. A
/// Duplicate status takes duplicates only. The result is the number of
/// items.
pub(in crate::store) fn evacuate(
    m: &mut Mutation<'_, '_>,
    (from, to): (&Status, &Status),
    then: impl FnOnce(&mut Mutation<'_, '_>) -> Result<()>,
) -> Result<u64> {
    let sql = "SELECT id FROM @.items WHERE status_id=$1 ORDER BY rank,id";
    let ids = item_ids(&mut m.c, sql, &from.id.to_string())?;
    let plain = "SELECT EXISTS(SELECT 1 FROM @.items i WHERE i.status_id=$1 AND NOT EXISTS(\
        SELECT 1 FROM @.item_relations r WHERE r.kind='duplicates' AND r.a=i.id))";
    if to.role == Some(StatusRole::Duplicate) && m.c.flag(plain, &[&from.id.to_string()])? {
        let reason = ConflictReason::MarkDuplicateRequired { status: to.id };
        return Err(StoreError::Conflict(reason));
    }
    let done = |category| category == StatusCategory::Done;
    let (reopens, flips) = (
        done(from.category) && !done(to.category),
        done(from.category) != done(to.category),
    );
    let open = if done(to.category) { -1 } else { 1 };
    let mut running = if flips {
        status_counters(m, from.id, open, true)?
    } else {
        Running::new()
    };
    let linked = if reopens {
        linked(&mut m.c, from.id)?
    } else {
        Vec::new()
    };
    let changes = status_change(&mut m.c, from.id, to.id)?;
    // A key after the column's last key is a short integer key.
    let mut last = neighbor(&mut m.c, to.id, "", None, true)?.map(|card| card.rank);
    let (now, mut sources) = (m.ctx.now, Vec::new());
    chunked(m, &ids, |m, batch, mut t| {
        let rank = Rank::between(last.as_ref(), None).map_err(invalid)?;
        last = Some(rank.clone());
        let links = [
            t.card.project_id.map(ItemId::from),
            t.card.parent_id.map(ItemId::from),
        ];
        for link in links.into_iter().flatten() {
            if let Some((board, body)) = running.get_mut(&link) {
                step(body, open)?;
                batch.events.push((*board, link, body.clone()));
            }
        }
        let k = &mut t.card;
        (k.rank, k.status_id, k.status_category) = (rank, to.id, Some(to.category));
        (k.status_changed_at, k.completed_at) = (now, done(to.category).then_some(now));
        let cleared = if linked.contains(&k.id) {
            batch.flush(m)?;
            relations::clear_duplicate(m, &mut t)?
        } else {
            None
        };
        if flips && t.card.kind == board_core::ItemKind::Task {
            if reopens {
                t.card.owner_assigned_at = t.card.owner.as_ref().map(|_| now);
                refresh_activity(m, &mut t.card);
            }
            sources.push((t.card.id, cleared.clone()));
        }
        bump(m, &mut t);
        let changes = relations::transition_changes(changes.clone(), cleared.as_ref());
        // The row keeps the final counters; the card shows the counters so far.
        let mut item = t.card.clone();
        if let Some((
            _,
            EventBody::ItemCounters {
                open_child_count,
                open_task_count,
                ..
            },
        )) = running.get(&item.id)
        {
            (item.open_child_count, item.open_task_count) = (*open_child_count, *open_task_count);
        }
        #[rustfmt::skip]
        batch.events.push((from.board_id, t.card.id, EventBody::ItemMoved {
            item, from_status: from.id, changes, reason: board_core::MoveReason::StatusDeleted,
            message: None, cleared_relation: cleared,
        }));
        batch.rows.push(t);
        Ok(())
    })?;
    then(m)?;
    let sources: Vec<_> = sources.iter().map(|(id, c)| (*id, c.as_ref())).collect();
    deps::refresh(m, &[from.board_id], &sources)?;
    u64::try_from(ids.len()).map_err(invalid)
}

/// Releases every item that `owner` holds (with a `board`, its open items
/// on that board), keeping status, in one statement that leaves the child
/// rows alone. The events follow in id order.
pub(in crate::store) fn release_owned_items(
    m: &mut Mutation<'_, '_>,
    (owner, board): (AgentId, Option<BoardId>),
    reason: board_core::HandOffReason,
    detail: Option<board_core::ReleaseDetail>,
) -> Result<()> {
    let card = item_json("i", "card");
    let sql = format!(
        "WITH old AS (SELECT i.id,i.card::jsonb->'owner' AS owner FROM @.items i WHERE i.owner=$1 \
         AND ($2::text IS NULL OR (i.board_id=$2 AND EXISTS(SELECT 1 FROM @.statuses s \
         WHERE s.id=i.status_id AND s.category<>'done'))) FOR UPDATE) \
         UPDATE @.items i SET owner=NULL,claimed_at=NULL,owner_active_at=NULL,owner_assigned_at=NULL,version=i.version+1,updated_at=$3,\
         card=(i.card::jsonb-'owner'-'claimed_at'-'owner_active_at'-'owner_assigned_at'\
         ||jsonb_build_object('version',i.version+1,'updated_at',$3::int8))::text,\
         data=(i.data::jsonb-'owner'-'claimed_at'-'owner_active_at'-'owner_assigned_at'\
         ||jsonb_build_object('version',i.version+1,'updated_at',$3::int8))::text FROM old WHERE i.id=old.id \
         RETURNING {card},old.owner::text,(SELECT category FROM @.statuses s WHERE s.id=i.status_id)"
    );
    let rows = m.c.rows(
        &sql,
        &[
            &owner.to_string(),
            &board.map(|b| b.to_string()),
            &m.ctx.now.0,
        ],
    )?;
    let mut released = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut card: ItemCard = decode(col(row, 0)?)?;
        let category = serde_json::Value::String(col(row, 2)?);
        card.status_category = Some(serde_json::from_value(category).map_err(json_error)?);
        released.push((card, decode::<AgentRef>(col(row, 1)?)?));
    }
    released.sort_by_key(|(card, _)| card.id.to_string());
    let events = released.into_iter().map(|(card, previous_owner)| {
        #[rustfmt::skip]
        let body = EventBody::ItemReleased {
            item: card.clone(), from_status: card.status_id, changes: None, previous_owner,
            message: None, reason: Some(reason), detail, cleared_relation: None,
        };
        (card.board_id, card.id, body)
    });
    emit_all(m, events.collect())
}
