use std::collections::BTreeMap;

use board_core::{
    BoardId, ConflictReason, Description, EventBody, EventKind, Fingerprint, ItemCard, ItemChange,
    ItemDetail, ItemId, ItemKey, ItemKind, ItemSnapshot, LabelAppliesTo, LabelId, LabelRef,
    MentionOutcome, MentionSource, ProjectId, StatusCategory, StatusRole, SubscriptionLevel,
    SubscriptionRef, TaskId,
    input::{ItemPatch, NewItem, NewLabel, Precondition},
};
use board_store::{ItemCreated, ItemUpdated, StoreError};

use super::{
    active_agent, changed, comments, counter, counters, deps, emit, is_open, label_snapshot, load,
    member, precondition, rank, save, snapshot, subscribers, target,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, enum_text, integer, invalid, unsigned},
    notify::Notice,
    ops::{join, labels, statuses},
};

/// Records who saved each title or description source last.
fn record_saver(m: &mut Mutation<'_, '_>, item: ItemId, sources: &[&str]) -> Result<()> {
    let actor = m.ctx.actor.id().map(|id| id.to_string());
    m.c.exec(
        "INSERT INTO @.mention_sources(item,source_kind,saved_by,saved_at) \
         SELECT $1,unnest($2::text[]),$3,$4 ON CONFLICT(item,source_kind) \
         DO UPDATE SET saved_by=excluded.saved_by,saved_at=excluded.saved_at",
        &[&item.to_string(), &sources, &actor, &m.ctx.now.0],
    )?;
    Ok(())
}

/// Keeps the newest 20 revisions of a description and returns the new one.
fn save_revision(m: &mut Mutation<'_, '_>, item: ItemId, text: &Description) -> Result<u64> {
    let id = item.to_string();
    let current: i64 = col(
        &m.c.row(
            "SELECT COALESCE(MAX(revision),0) FROM @.item_description_revisions WHERE item=$1",
            &[&id],
        )?,
        0,
    )?;
    let revision = unsigned(current)? + 1;
    insert_revision(m, &id, text, revision)?;
    m.c.exec(
        "DELETE FROM @.item_description_revisions WHERE item=$1 AND revision NOT IN \
         (SELECT revision FROM @.item_description_revisions WHERE item=$1 ORDER BY revision DESC LIMIT 20)",
        &[&id],
    )?;
    Ok(revision)
}

fn insert_revision(
    m: &mut Mutation<'_, '_>,
    id: &str,
    text: &Description,
    revision: u64,
) -> Result<()> {
    let (author, number) = (m.ctx.actor.id().map(|a| a.to_string()), integer(revision)?);
    m.c.exec(
        "INSERT INTO @.item_description_revisions(item,revision,text,author,at) VALUES($1,$2,$3,$4,$5)",
        &[&id, &number, &text.as_str(), &author, &m.ctx.now.0],
    )?;
    Ok(())
}

/// Refuses an estimate that the board's scale does not accept.
fn check_estimate(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    estimate: board_core::Estimate,
) -> Result<()> {
    let scale = c
        .data::<board_core::Board>("boards", board, "board")?
        .estimate_scale;
    if scale.accepts(estimate) {
        return Ok(());
    }
    let reason = if scale.is_on() {
        let points: Vec<String> = scale.points().iter().map(u8::to_string).collect();
        let (points, scale) = (points.join(", "), scale.as_str());
        format!("must be one of {points} on the board's {scale} scale")
    } else {
        "estimates are off on this board".to_owned()
    };
    Err(invalid(board_core::CoreError::invalid("estimate", reason)))
}

pub(super) fn parent_check(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    item: Option<ItemId>,
    parent: Option<TaskId>,
) -> Result<()> {
    let Some(parent) = parent else {
        return Ok(());
    };
    // A new item has no children, so only its parent is read. An edit reads
    // the ancestry in one query; UNION drops repeated rows, so a stored
    // cycle ends the walk.
    let sql = if item.is_none() {
        "SELECT id,board_id,kind FROM @.items WHERE id=$1"
    } else {
        "WITH RECURSIVE up(id,parent,board,kind) AS (SELECT id,parent_id,board_id,kind FROM @.items \
         WHERE id=$1 UNION SELECT i.id,i.parent_id,i.board_id,i.kind FROM @.items i JOIN up \
         ON i.id=up.parent) SELECT id,board,kind FROM up"
    };
    let rows = c.rows(sql, &[&parent.to_string()])?;
    if rows.is_empty() {
        return Err(StoreError::NotFound {
            what: "parent item",
        });
    }
    let (board, task) = (board.to_string(), enum_text(&ItemKind::Task)?);
    for row in &rows {
        let id: &str = col(row, 0)?;
        if item.is_some_and(|item| id == item.to_string()) {
            return Err(invalid("parent cycle"));
        }
        if col::<&str>(row, 1)? != board || col::<&str>(row, 2)? != task {
            return Err(invalid("parent belongs to another board"));
        }
    }
    Ok(())
}

pub(super) fn project_check(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    project: Option<ProjectId>,
) -> Result<()> {
    if let Some(id) = project {
        let item: ItemDetail = c.data("items", id, "project")?;
        if item.card.board_id != board || item.card.kind != ItemKind::Project {
            return Err(invalid("project must be a project item on the same board"));
        }
    }
    Ok(())
}

/// The labels after removing and adding: one per exclusive group, at most 32.
fn apply_labels(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    kind: ItemKind,
    mut current: Vec<LabelId>,
    add: &[LabelRef],
    remove: &[LabelRef],
    create_missing: bool,
) -> Result<Vec<LabelId>> {
    for reference in remove {
        let id = labels::resolve_label(&mut m.c, board, reference)?;
        current.retain(|l| *l != id);
    }
    // The groups of the kept labels, read once.
    let ids: Vec<String> = current.iter().map(ToString::to_string).collect();
    let mut groups = std::collections::HashMap::new();
    for row in
        m.c.rows("SELECT id,group_id FROM @.labels WHERE id=ANY($1)", &[&ids])?
    {
        let parse = |text: &str| text.parse::<LabelId>().map_err(invalid);
        let group = col::<Option<&str>>(&row, 1)?.map(parse).transpose()?;
        groups.insert(parse(col(&row, 0)?)?, group);
    }
    add_labels(m, board, kind, current, groups, add, create_missing)
}

fn add_labels(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    kind: ItemKind,
    mut current: Vec<LabelId>,
    mut groups: std::collections::HashMap<LabelId, Option<LabelId>>,
    add: &[LabelRef],
    create_missing: bool,
) -> Result<Vec<LabelId>> {
    for reference in add {
        let id = match (labels::resolve_label(&mut m.c, board, reference), reference) {
            (Ok(id), _) => id,
            (Err(StoreError::NotFound { .. }), LabelRef::Name(name)) if create_missing => {
                #[rustfmt::skip]
                let new = NewLabel {
                    name: name.clone(), color: None, description: None, group: None,
                    applies_to: LabelAppliesTo::Any,
                };
                labels::create_label(m, (board, new))?.id
            }
            (Err(StoreError::NotFound { .. }), _) => {
                return Err(StoreError::NotFound { what: "label" });
            }
            (Err(error), _) => return Err(error),
        };
        let label: board_core::Label = m.c.data("labels", id, "label")?;
        if !label.applies_to.accepts(kind) {
            return Err(invalid("label applies_to does not match item kind"));
        }
        if let Some(group) = label.group {
            current.retain(|id| groups.get(id).copied().flatten() != Some(group));
        }
        groups.insert(id, label.group);
        current.push(id);
    }
    current.sort();
    current.dedup();
    if current.len() > 32 {
        return Err(invalid("at most 32 labels per item"));
    }
    Ok(current)
}

pub(in crate::store) fn replay_item_key(
    m: &mut Mutation<'_, '_>,
    (board, key, fingerprint): (BoardId, ItemKey, Fingerprint),
) -> Result<ItemCreated> {
    member(m, board, "board")?;
    replay_key(m, board, &key, &fingerprint)
}

fn replay_key(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    key: &ItemKey,
    fingerprint: &Fingerprint,
) -> Result<ItemCreated> {
    let row = m.c.opt(
        "SELECT id,key_fingerprint FROM @.items WHERE board_id=$1 AND key=$2 UNION ALL \
         SELECT i.id,i.key_fingerprint FROM @.item_key_aliases a JOIN @.items i ON i.id=a.item_id \
         WHERE a.board_id=$1 AND a.key=$2 AND NOT EXISTS(SELECT 1 FROM @.items WHERE board_id=$1 AND key=$2) \
         LIMIT 1",
        &[&board.to_string(), &key.as_str()],
    )?;
    let row = row.ok_or(StoreError::NotFound { what: "item key" })?;
    let id: ItemId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
    let item = load(&mut m.c, id, "item")?;
    if let (true, Some(agent)) = (m.admin_grants_only, m.ctx.actor.as_agent()) {
        crate::store::ops::require_member(&mut m.c, item.card.board_id, agent.id)
            .map_err(super::read::hidden)?;
    }
    if col::<Option<&str>>(&row, 1)? != Some(fingerprint.to_string().as_str()) {
        return Err(StoreError::Conflict(ConflictReason::KeyExists { item: id }));
    }
    Ok(ItemCreated {
        item: item.card,
        created: false,
        mentions: MentionOutcome::default(),
    })
}

fn initial_subscribers(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    subscribers: &[board_core::AgentId],
) -> Result<Vec<SubscriptionRef>> {
    if subscribers.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = subscribers.iter().map(ToString::to_string).collect();
    let rows = m.c.rows(
        "SELECT a.data, member.agent_id IS NOT NULL FROM unnest($1::text[]) WITH ORDINALITY requested(id,ord) \
         LEFT JOIN @.agents a ON a.id=requested.id LEFT JOIN @.board_members member \
         ON member.board_id=$2 AND member.agent_id=requested.id ORDER BY requested.ord",
        &[&ids,&board.to_string()],
    )?;
    let mut initial = Vec::with_capacity(rows.len());
    let mut joins = Vec::new();
    let mut count = 0;
    for row in &rows {
        let data = col::<Option<&str>>(row, 0)?.ok_or(StoreError::NotFound { what: "agent" })?;
        let record: board_core::Agent = crate::store::db::decode(data)?;
        if record.state != board_core::AgentState::Active {
            return Err(invalid(
                "owners, subscribers and waited-on agents must be active",
            ));
        }
        let agent = board_core::AgentRef::from(&record);
        if !col::<bool>(row, 1)? {
            if joins.is_empty() {
                if m.admin_grants_only {
                    crate::store::ops::require_admin(m, board)?;
                }
                count = super::member_count(m, board)?;
            }
            let limit = board_core::limits::MAX_BOARD_MEMBERS;
            if count + joins.len() >= limit {
                return Err(invalid(format!("at most {limit} members per board")));
            }
            joins.push(agent.clone());
        }
        initial.push(SubscriptionRef {
            agent,
            level: SubscriptionLevel::Status,
        });
    }
    super::join_subscribers(m, board, joins)?;
    Ok(initial)
}

pub(in crate::store) fn create_item(
    m: &mut Mutation<'_, '_>,
    (new, fingerprint): (NewItem, Option<Fingerprint>),
) -> Result<ItemCreated> {
    let new = new.validate().map_err(invalid)?;
    member(m, new.board, "board")?;
    if let Some(key) = &new.key {
        let fingerprint = fingerprint
            .as_ref()
            .ok_or_else(|| invalid("key requires a fingerprint"))?;
        match replay_key(m, new.board, key, fingerprint) {
            Err(StoreError::NotFound { what: "item key" }) => {}
            result => return result,
        }
    }
    let dependencies: Vec<ItemId> = new.dependencies.iter().map(|&d| d.into()).collect();
    let details = deps::preflight(m, dependencies.iter().copied())?;
    let mut outcome = MentionOutcome::default();
    let (board, kind) = (new.board, new.kind);
    let status = if new.status.is_some() {
        target(&mut m.c, board, kind, new.status, StatusCategory::Backlog)?
    } else {
        let all = statuses(&mut m.c, board, kind)?;
        let ordinary = || all.iter().filter(|s| s.role != Some(StatusRole::Duplicate));
        ordinary()
            .find(|s| s.category == StatusCategory::Backlog)
            .or_else(|| ordinary().next())
            .cloned()
            .ok_or_else(|| invalid("board has no status"))?
    };
    if status.role == Some(StatusRole::Duplicate) {
        return Err(StoreError::Conflict(
            ConflictReason::MarkDuplicateRequired { status: status.id },
        ));
    }
    parent_check(&mut m.c, new.board, None, new.parent)?;
    project_check(&mut m.c, new.board, new.project)?;
    let rank = rank(m, new.board, status.id, new.position, None)?;
    let owner = new.owner.map(|id| active_agent(&mut m.c, id)).transpose()?;
    if let Some(owner) = &owner {
        join(m, new.board, owner.id, true)?;
    }
    let mut subscribers = new.subscribers;
    let mut initial = initial_subscribers(m, new.board, &subscribers)?;
    // The creator follows what it creates (at its level, or the setting's),
    // unless it owns it. At the cap it is reported, not refused.
    let creator = m.ctx.actor.as_agent().ok_or(StoreError::Unauthorized)?;
    let creator = creator.clone();
    let setting = |c: &mut Conn<'_, '_>| crate::store::db::settings(c);
    let level = match new.creator_level {
        Some(level) => level,
        None => setting(&mut m.c)?.subscription.creator_level,
    };
    let level = level.subscription();
    if let Some(level) = level
        && owner.as_ref().is_none_or(|o| o.id != creator.id)
    {
        if let Some(found) = initial
            .iter_mut()
            .find(|subscription| subscription.agent.id == creator.id)
        {
            found.level = level;
        } else if subscribers.len() >= board_core::limits::MAX_SUBSCRIBERS {
            outcome.not_subscribed.push(board_core::NotSubscribed {
                agent: creator.clone(),
                reason: board_core::NotSubscribedReason::SubscriberLimit,
            });
        } else {
            subscribers.push(creator.id);
            subscribers.sort();
            initial.push(SubscriptionRef {
                agent: active_agent(&mut m.c, creator.id)?,
                level,
            });
            initial.sort_by_key(|subscription| subscription.agent.id);
        }
    }
    let labels = add_labels(
        m,
        new.board,
        new.kind,
        vec![],
        std::collections::HashMap::new(),
        &new.labels,
        new.create_missing,
    )?;
    let number: i64 = col(
        &m.c.row(
            "UPDATE @.boards SET next_number=next_number+1 WHERE id=$1 RETURNING next_number-1",
            &[&new.board.to_string()],
        )?,
        0,
    )?;
    let id = match new.kind {
        ItemKind::Task => ItemId::from(TaskId::new()),
        ItemKind::Project => ItemId::from(ProjectId::new()),
        ItemKind::Unknown => return Err(invalid("unknown item kind")),
    };
    let task = new.kind == ItemKind::Task;
    if !task && !dependencies.is_empty() {
        return Err(invalid("project items cannot have dependencies"));
    }
    let (mut added, mut open_deps) = (Vec::new(), 0_u64);
    for (dependency, item) in dependencies.iter().zip(&details) {
        deps::capacity(m, *dependency, 1)?;
        open_deps += u64::from(item.card.status_category != Some(StatusCategory::Done));
        added.push(snapshot(&mut m.c, *dependency, new.board)?);
    }
    added.sort_by_key(|s| (s.number, s.id));
    let dep_count = u64::try_from(dependencies.len()).map_err(invalid)?;
    if let Some(estimate) = new.estimate {
        check_estimate(&mut m.c, new.board, estimate)?;
    }
    let project = new.kind == ItemKind::Project;
    let now = m.ctx.now;
    let subscriber_count = u64::try_from(subscribers.len()).map_err(invalid)?;
    #[rustfmt::skip]
    let card = ItemCard {
        appearance: new.appearance,
        estimate: new.estimate, due: new.due, id, board_id: new.board, kind: new.kind,
        duplicate_of: None, number: unsigned(number)?, key: new.key, title: new.title,
        status_id: status.id, waiting_on: None, waiting_by: None, waiting_question: None,
        waiting_questions: None, wait_id: None, waiting_since: None, waits: Vec::new(),
        status_category: Some(status.category), rank, owner_assigned_at: owner.as_ref().map(|_| now),
        owner_active_at: owner.as_ref().filter(|o| Some(o.id) == m.ctx.actor.id()).map(|_| now),
        owner, subscriber_count, attachment_count: 0, subscriber_ids: subscribers,
        priority: new.priority, labels, pull_requests: new.pull_requests, fields: new.fields,
        project_id: new.project, milestone: None, parent_id: new.parent, version: 1, comment_count: 0,
        child_count: task.then_some(0), open_child_count: task.then_some(0),
        open_deps: (dep_count > 0).then_some(open_deps), dep_count: (dep_count > 0).then_some(dep_count), task_count: project.then_some(0), open_task_count: project.then_some(0),
        created_by: creator, created_at: now, updated_at: now, status_changed_at: now,
        claimed_at: None, deleted: false,
        completed_at: (status.category == StatusCategory::Done).then_some(now),
    };
    #[rustfmt::skip]
    let mut detail = ItemDetail {
        card, description: new.description, mentions: Vec::new(), links: new.links,
        subscribers: initial, dependencies: Vec::new(), dependents: Vec::new(),
        relations: board_core::ItemRelations::default(),
        active_waits: Vec::new(),
    };
    save(&mut m.c, None, &detail, fingerprint.as_ref())?;
    for dependency in &dependencies {
        deps::link(&mut m.c, id, *dependency, true)?;
    }
    let source_id = id.to_string();
    insert_revision(m, &source_id, &detail.description, 1)?;
    // The mentions of the title, then of the description: the stored
    // occurrences, the saver, the subscription of each mentioned agent and
    // the change that the event records.
    let mut mention_changes = Vec::new();
    let sources = [
        (
            "title",
            MentionSource::Title,
            detail.card.title.as_str().to_owned(),
        ),
        (
            "description",
            MentionSource::Description,
            detail.description.as_str().to_owned(),
        ),
    ];
    let mut before = None;
    for (kind, source, text) in sources {
        let reconciled = comments::reconcile_mentions(m, &text, &[])?;
        comments::insert_source_mentions(m, (id, kind, &source_id), &reconciled.occurrences)?;
        record_saver(m, id, &[kind])?;
        comments::merge_mention_outcome(&mut outcome, &reconciled);
        if !reconciled.added.is_empty() {
            before.get_or_insert_with(|| detail.clone());
        }
        comments::apply_mention_subscriptions(m, &mut detail, &reconciled.added, &mut outcome)?;
        mention_changes.extend(comments::mention_change(source, &reconciled));
    }
    if let Some(old) = before
        && detail.card.subscriber_ids != old.card.subscriber_ids
    {
        save(&mut m.c, Some(&old), &detail, fingerprint.as_ref())?;
    }
    let card = detail.card.clone();
    let (mut fields, mut changes): (Vec<String>, Vec<_>) = card
        .appearance
        .changes(&board_core::appearance::ProjectAppearance::default())
        .into_iter()
        .flatten()
        .map(|(name, change)| (name.to_owned(), change))
        .unzip();
    if !card.fields.is_empty() {
        fields.push("fields".into());
    }
    if dep_count > 0 {
        fields.extend(["dependencies".into(), "dep_count".into()]);
        fields.extend((open_deps > 0).then(|| "open_deps".into()));
    }
    fields.extend((!mention_changes.is_empty()).then(|| "mentions".into()));
    if dep_count > 0 {
        changes.push(ItemChange::Dependencies {
            added,
            removed: Vec::new(),
        });
    }
    changes.extend(mention_changes);
    let body = EventBody::ItemCreated {
        item: card.clone(),
        fields,
        changes: (!changes.is_empty()).then_some(changes),
    };
    let notice_start = m.mention_notices.len();
    emit(m, card.board_id, id, body)?;
    outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
    let open = i64::from(status.category != StatusCategory::Done);
    counters(m, &card, 1, open)?;
    deps::dependents_changed(m, id, (&dependencies, &[]))?;
    let mentions = outcome.reported();
    Ok(ItemCreated {
        item: card,
        created: true,
        mentions,
    })
}

/// The values of `x` that `y` does not hold, in `x`'s order.
fn diff<T: PartialEq + Clone>(x: &[T], y: &[T]) -> Vec<T> {
    x.iter().filter(|v| !y.contains(v)).cloned().collect()
}

/// The changes of an edit, with display snapshots read in its transaction.
fn item_changes(
    c: &mut Conn<'_, '_>,
    before: &ItemDetail,
    after: &ItemDetail,
    revision: Option<u64>,
) -> Result<Vec<ItemChange>> {
    let (b, a) = (&before.card, &after.card);
    let mut changes = Vec::new();
    macro_rules! values {
        ($($field:ident => $change:ident),*) => {$(
            if b.$field != a.$field {
                changes.push(ItemChange::$change { from: b.$field, to: a.$field });
            }
        )*};
    }
    values!(priority => Priority, estimate => Estimate, due => Due);
    let board = a.board_id;
    let mut snap = |id: Option<ItemId>| id.map(|id| snapshot(c, id, board)).transpose();
    if b.project_id != a.project_id {
        let from = snap(b.project_id.map(ItemId::from))?;
        changes.push(ItemChange::ProjectId {
            from,
            to: snap(a.project_id.map(ItemId::from))?,
        });
    }
    if b.parent_id != a.parent_id {
        let from = snap(b.parent_id.map(ItemId::from))?;
        changes.push(ItemChange::ParentId {
            from,
            to: snap(a.parent_id.map(ItemId::from))?,
        });
    }
    if b.title != a.title {
        let (from, to) = (b.title.as_str().to_owned(), a.title.as_str().to_owned());
        changes.push(ItemChange::Title { from, to });
    }
    if let Some(revision) = revision {
        changes.push(ItemChange::Description { revision });
    }
    let (added, removed) = (diff(&a.labels, &b.labels), diff(&b.labels, &a.labels));
    if !added.is_empty() || !removed.is_empty() {
        let mut labels = |ids: Vec<LabelId>| -> Result<Vec<_>> {
            ids.into_iter().map(|id| label_snapshot(c, id)).collect()
        };
        let added = labels(added)?;
        changes.push(ItemChange::Labels {
            added,
            removed: labels(removed)?,
        });
    }
    let text = |refs: Vec<board_core::PullRequestRef>| {
        refs.iter().map(ToString::to_string).collect::<Vec<_>>()
    };
    let (added, removed) = (
        text(diff(&a.pull_requests, &b.pull_requests)),
        text(diff(&b.pull_requests, &a.pull_requests)),
    );
    if !added.is_empty() || !removed.is_empty() {
        changes.push(ItemChange::PullRequests { added, removed });
    }
    let key = |l: &board_core::Link| format!("{}={}", l.kind.as_str(), l.target.as_str());
    let (old, new): (Vec<_>, Vec<_>) = (
        before.links.iter().map(key).collect(),
        after.links.iter().map(key).collect(),
    );
    let (added, removed) = (diff(&new, &old), diff(&old, &new));
    if !added.is_empty() || !removed.is_empty() {
        changes.push(ItemChange::Links { added, removed });
    }
    changes.extend(comments::subscriber_changes(c, before, after)?);
    let set: BTreeMap<_, _> = a
        .fields
        .iter()
        .filter(|&(k, v)| b.fields.get(k) != Some(v))
        .map(|(k, v)| {
            (
                k.clone(),
                board_core::FieldValueChange {
                    from: b.fields.get(k).cloned(),
                    to: v.clone(),
                },
            )
        })
        .collect();
    let unset: BTreeMap<_, _> = b
        .fields
        .iter()
        .filter(|(k, _)| !a.fields.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !set.is_empty() || !unset.is_empty() {
        changes.push(ItemChange::Fields { set, unset });
    }
    Ok(changes)
}

/// The snapshots of the dependencies that a task gains and loses, and
/// their ids; `None` when its edges stay. Its counts follow the edges.
type Edges = (
    Vec<ItemSnapshot>,
    Vec<ItemSnapshot>,
    (Vec<ItemId>, Vec<ItemId>),
);

fn update_dependencies(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    (add, remove): (&[TaskId], &[TaskId]),
) -> Result<Option<Edges>> {
    if add.is_empty() && remove.is_empty() {
        return Ok(None);
    }
    let (id, board) = (t.card.id, t.card.board_id);
    if t.card.kind != ItemKind::Task {
        return Err(invalid("dependencies are task-only"));
    }
    let (add, remove): (Vec<ItemId>, Vec<ItemId>) = (
        add.iter().map(|&d| d.into()).collect(),
        remove.iter().map(|&d| d.into()).collect(),
    );
    let current = deps::edges(&mut m.c, id, true)?;
    let removals: Vec<_> = remove.into_iter().filter(|d| current.contains(d)).collect();
    let additions: Vec<_> = add.into_iter().filter(|d| !current.contains(d)).collect();
    if current.len() - removals.len() + additions.len() > board_core::limits::MAX_DEPENDENCIES {
        return Err(invalid("at most 64 dependencies"));
    }
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    if !removals.is_empty() {
        // A notice of the task that a removal clears reads these boards.
        m.remember_blocker_boards(deps::task_id(id)?)?;
    }
    for dependency in &removals {
        removed.push(snapshot(&mut m.c, *dependency, board)?);
        deps::link(&mut m.c, id, *dependency, false)?;
    }
    for dependency in &additions {
        if deps::cycle(&mut m.c, id, *dependency)? {
            let reason = ConflictReason::DependencyCycle {
                dependency: deps::task_id(*dependency)?,
            };
            return Err(super::relations::conflict(m, *dependency, reason)?);
        }
        deps::capacity(m, *dependency, 1)?;
        added.push(snapshot(&mut m.c, *dependency, board)?);
        deps::link(&mut m.c, id, *dependency, true)?;
    }
    if added.is_empty() && removed.is_empty() {
        return Ok(None);
    }
    added.sort_by_key(|s| (s.number, s.id));
    removed.sort_by_key(|s| (s.number, s.id));
    let counts = deps::counts(&mut m.c, id, None)?;
    deps::set_counts(&mut t.card, counts);
    Ok(Some((added, removed, (additions, removals))))
}

pub(in crate::store) fn update_item(
    m: &mut Mutation<'_, '_>,
    (id, patch, pre): (ItemId, ItemPatch, Precondition),
) -> Result<ItemUpdated> {
    let patch = patch.validate().map_err(invalid)?;
    let mut t = load(&mut m.c, id, "item")?;
    member(m, t.card.board_id, "item")?;
    precondition(&t.card, pre)?;
    // The subscriptions before the edit: a mention subscribes agents, and
    // the event reports what changed.
    t.subscribers = subscribers(&mut m.c, id)?;
    let edges = patch
        .add_dependencies
        .iter()
        .chain(&patch.remove_dependencies);
    deps::preflight(m, edges.map(|&d| d.into()))?;
    let old = t.clone();
    patch.appearance.apply(&mut t.card).map_err(invalid)?;
    let card = &mut t.card;
    if let Some(v) = patch.title {
        card.title = v;
    }
    if let Some(v) = patch.description {
        t.description = v;
    }
    if let Some(v) = patch.priority {
        card.priority = v;
    }
    if let Some(v) = patch.estimate {
        // A new value must be on the scale; clearing or keeping one is not checked.
        if let Some(estimate) = v
            && v != card.estimate
        {
            check_estimate(&mut m.c, card.board_id, estimate)?;
        }
        card.estimate = v;
    }
    if let Some(v) = patch.due {
        card.due = v;
    }
    for (key, value) in patch.set_fields {
        card.fields.insert(key, value);
    }
    for key in patch.unset_fields {
        card.fields.remove(&key);
    }
    board_core::field::validate_fields(&card.fields).map_err(invalid)?;
    let (board, kind, current) = (card.board_id, card.kind, std::mem::take(&mut card.labels));
    t.card.labels = apply_labels(
        m,
        board,
        kind,
        current,
        &patch.add_labels,
        &patch.remove_labels,
        patch.create_missing,
    )?;
    let card = &mut t.card;
    if kind != ItemKind::Task
        && (!patch.add_pull_requests.is_empty() || !patch.remove_pull_requests.is_empty())
    {
        return Err(invalid("pull_requests are task-only"));
    }
    card.pull_requests
        .retain(|r| !patch.remove_pull_requests.contains(r));
    card.pull_requests.extend(patch.add_pull_requests);
    card.pull_requests.sort_unstable();
    card.pull_requests.dedup();
    if card.pull_requests.len() > board_core::limits::MAX_PULL_REQUESTS {
        return Err(invalid("at most 32 pull requests"));
    }
    t.links.retain(|l| {
        !patch
            .remove_links
            .iter()
            .any(|r| r.kind == l.kind && r.target == l.target)
    });
    for link in patch.add_links {
        match t
            .links
            .iter_mut()
            .find(|l| l.kind == link.kind && l.target == link.target)
        {
            Some(existing) => *existing = link,
            None => t.links.push(link),
        }
    }
    board_core::item::validate_links(&t.links).map_err(invalid)?;
    if let Some(parent) = patch.parent {
        if kind != ItemKind::Task {
            return Err(invalid("parent is task-only"));
        }
        parent_check(&mut m.c, board, Some(id), parent)?;
        t.card.parent_id = parent;
    }
    let edges = (&patch.add_dependencies[..], &patch.remove_dependencies[..]);
    let edges = update_dependencies(m, &mut t, edges)?;
    let (c, o) = (&t, &old);
    let appearance = t.card.appearance.changes(&old.card.appearance);
    let mut fields: Vec<String> = [
        ("title", c.card.title != o.card.title),
        ("description", c.description != o.description),
        ("priority", c.card.priority != o.card.priority),
        ("estimate", c.card.estimate != o.card.estimate),
        ("due", c.card.due != o.card.due),
        ("labels", c.card.labels != o.card.labels),
        (
            "pull_requests",
            c.card.pull_requests != o.card.pull_requests,
        ),
        ("links", c.links != o.links),
        ("fields", c.card.fields != o.card.fields),
        ("parent", c.card.parent_id != o.card.parent_id),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(name, _)| name.to_owned())
    .collect();
    fields.extend(
        appearance
            .iter()
            .flatten()
            .map(|(name, _)| (*name).to_owned()),
    );
    let counts = |c: &ItemCard| (c.open_deps.unwrap_or(0), c.dep_count.unwrap_or(0));
    let (before, after) = (counts(&old.card), counts(&t.card));
    for (name, changed) in [
        ("dependencies", edges.is_some()),
        ("open_deps", before.0 != after.0),
        ("dep_count", before.1 != after.1),
    ] {
        fields.extend(changed.then(|| name.to_owned()));
    }
    let mut cleared_milestone = None;
    if let Some(project) = patch.project {
        if kind != ItemKind::Task {
            return Err(invalid("project is task-only"));
        }
        project_check(&mut m.c, board, project)?;
        t.card.project_id = project;
        if t.card.project_id != old.card.project_id {
            fields.push("project".into());
            if let Some(ms) = t.card.milestone.take() {
                cleared_milestone = Some(ms.id);
                fields.push("milestone".into());
            }
        }
    }
    let mut outcome = MentionOutcome::default();
    let mut mention_changes = Vec::new();
    let source_id = id.to_string();
    let sources = [
        (
            "title",
            MentionSource::Title,
            old.card.title.as_str().to_owned(),
            t.card.title.as_str().to_owned(),
        ),
        (
            "description",
            MentionSource::Description,
            old.description.as_str().to_owned(),
            t.description.as_str().to_owned(),
        ),
    ];
    for (kind, source, before, after) in sources {
        if before == after {
            continue;
        }
        let baseline = comments::source_baseline(m, (id, kind), &before)?;
        let reconciled = comments::reconcile_mentions(m, &after, &baseline)?;
        comments::persist_source_mentions(m, (id, kind, &source_id), &reconciled.occurrences)?;
        record_saver(m, id, &[kind])?;
        comments::merge_mention_outcome(&mut outcome, &reconciled);
        if let Some(change) = comments::mention_change(source, &reconciled) {
            if !fields.iter().any(|field| field == "mentions") {
                fields.push("mentions".into());
            }
            mention_changes.push(change);
        }
        comments::apply_mention_subscriptions(m, &mut t, &reconciled.added, &mut outcome)?;
    }
    let subscriber_changes = comments::subscriber_changes(&mut m.c, &old, &t)?;
    if !subscriber_changes.is_empty() {
        fields.push("subscribers".into());
    }
    let (added_subscribers, removed_subscribers) = subscriber_changes
        .iter()
        .find_map(|change| match change {
            ItemChange::Subscribers { added, removed } => Some((added.clone(), removed.clone())),
            _ => None,
        })
        .unwrap_or_default();
    if !fields.is_empty() {
        let revision = (t.description != old.description)
            .then(|| save_revision(m, id, &t.description))
            .transpose()?;
        // `item_changes` records the subscriber changes.
        let mut changes = item_changes(&mut m.c, &old, &t, revision)?;
        changes.extend(appearance.into_iter().flatten().map(|(_, change)| change));
        changes.extend(mention_changes);
        let ids = edges.as_ref().map(|(added, removed, ids)| {
            #[rustfmt::skip]
            changes.push(ItemChange::Dependencies { added: added.clone(), removed: removed.clone() });
            ids
        });
        if let Some(from) = cleared_milestone {
            m.c.exec(
                "UPDATE @.items SET milestone_id=NULL WHERE id=$1",
                &[&id.to_string()],
            )?;
            changes.push(ItemChange::MilestoneId {
                from: Some(from),
                to: None,
            });
        }
        changed(m, &old, &mut t, true)?;
        #[rustfmt::skip]
        let body = EventBody::ItemUpdated {
            item: t.card.clone(), fields, changes: Some(changes), dependency_recount_boards: Vec::new(),
        };
        // The notices of the event read the item as it was before the edit.
        m.expect_notice((id, EventKind::ItemUpdated), Notice::before(&old));
        let notice_start = m.mention_notices.len();
        emit(m, board, id, body)?;
        if let Some((added, removed)) = ids {
            deps::dependents_changed(m, id, (added, removed))?;
        }
        outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
        if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
            // A subscriber that a mention adds gets the notice of that
            // mention, not a second one for the subscription.
            let subscribed = added_subscribers.iter().map(|agent| agent.id).collect();
            m.expect_notice(
                (id, EventKind::SubscribersChanged),
                Notice::without(subscribed),
            );
            #[rustfmt::skip]
            let body = EventBody::SubscribersChanged {
                item: t.card.clone(), added: added_subscribers, removed: removed_subscribers,
            };
            emit(m, board, id, body)?;
        }
        let open = i64::from(is_open(&mut m.c, t.card.status_id)?);
        let (before, after) = (&old.card, &t.card);
        let project = |card: &ItemCard| card.project_id.map(ItemId::from);
        let parent = |card: &ItemCard| card.parent_id.map(ItemId::from);
        let links = [
            (project(before), project(after)),
            (parent(before), parent(after)),
        ];
        for (from, to) in links.into_iter().filter(|(from, to)| from != to) {
            for (link, delta) in [(from, -1), (to, 1)] {
                if let Some(link) = link {
                    counter(m, link, delta, delta * open)?;
                }
            }
        }
    }
    let mentions = outcome.reported();
    Ok(ItemUpdated {
        item: t.card,
        mentions,
    })
}

/// Takes a deleted label off its items, in id order and in chunks, with
/// an update event each; one statement removes the label rows.
pub(in crate::store) fn remove_label(
    m: &mut Mutation<'_, '_>,
    (label, board): (LabelId, BoardId),
) -> Result<()> {
    let removed = vec![label_snapshot(&mut m.c, label)?];
    let sql = "SELECT item_id FROM @.item_labels WHERE label_id=$1 ORDER BY item_id";
    let ids = super::item_ids(&mut m.c, sql, &label.to_string())?;
    super::chunked(m, &ids, |m, batch, mut t| {
        t.card.labels.retain(|l| *l != label);
        super::bump(m, &mut t);
        #[rustfmt::skip]
        let changes = vec![ItemChange::Labels { added: Vec::new(), removed: removed.clone() }];
        #[rustfmt::skip]
        batch.events.push((board, t.card.id, EventBody::ItemUpdated {
            item: t.card.clone(), fields: vec!["labels".into()], changes: Some(changes), dependency_recount_boards: Vec::new(),
        }));
        batch.rows.push(t);
        Ok(())
    })?;
    let sql = "DELETE FROM @.item_labels WHERE label_id=$1";
    m.c.exec(sql, &[&label.to_string()]).map(drop)
}

pub(in crate::store) fn purge_description_revisions(
    m: &mut Mutation<'_, '_>,
    id: ItemId,
) -> Result<()> {
    let item = load(&mut m.c, id, "item")?;
    crate::store::ops::require_admin(m, item.card.board_id)?;
    let removed = m.c.exec(
        "DELETE FROM @.item_description_revisions WHERE item=$1 AND revision<\
         (SELECT MAX(revision) FROM @.item_description_revisions WHERE item=$1)",
        &[&id.to_string()],
    )?;
    let redacted = super::comment_edits::redact_keyed_results(&mut m.c, &id.to_string(), |p| {
        board_store::strip_item_text_siblings(p, &id.to_string())
    })?;
    if removed > 0 || redacted > 0 {
        m.checkpoint = true;
        emit(
            m,
            item.card.board_id,
            id,
            EventBody::DescriptionRevisionsPurged { item: item.card },
        )?;
    }
    Ok(())
}
