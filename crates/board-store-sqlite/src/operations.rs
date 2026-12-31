use crate::{
    Result, SqliteStore, attachments,
    db::{self, Mutation},
    milestones, queries,
};
use async_trait::async_trait;
use board_core::board::BoardOrder;
use board_core::{
    AgentId, AgentRef, AnswerWait, AttachmentId, Board, BoardChange, BoardId, BoardRef, BoardRole,
    BoardWatch, BoardWatchLevel, ClaimNextOwner, ClearedItemAssociations, ClearedRelation, Comment,
    CommentBody, CommentId, CommentKind, ConflictReason, Cursor, DeliveryReach, DependencyTransfer,
    Description, DuplicateOf, Event, EventBody, Fingerprint, HandOffReason, IdempotencyKey,
    ItemBoard, ItemBoardMoved, ItemBoardPosition, ItemBoardSource, ItemCard, ItemChange,
    ItemDetail, ItemId, ItemKind, ItemRef, ItemSnapshot, Label, LabelAppliesTo, LabelId, LabelRef,
    LabelSnapshot, MarkDuplicate, MentionListItem, MovePolicy, MoveReason, NotRepointed,
    NotSubscribedRelation, Page, PageRequest, PresenceState, ProjectId, Rank, RelatedItem,
    Relation, RelationChangeReason, RelationKind, RelationRecord, RelationRecordKind,
    RelationSubscriberReason, ReleaseDetail, RepointReason, Status, StatusCategory, StatusId,
    StatusMessage, StatusRef, StatusRole, StatusSnapshot, StoreId, StructuredWaitAnswers,
    SubscriptionLevel, SubscriptionRef, TaskId, Timestamp, WaitId, WaitingSnapshot,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, LabelPatch, MoveTo, NewBoard,
        NewItem, NewLabel, NewStatus, Position, Precondition, ReleaseItem, SetOwner, SetWaiting,
        StatusPatch,
    },
    render_wait_answers, resolve_wait_answers,
};
use board_core::{MilestoneCatalog, MilestoneId, MilestoneName, ProjectMilestone};
use board_store::{
    AgentListQuery, BoardView, BoardWithStatuses, CommentAdded, DeliveryReader, EventFeed,
    EventFilter, ForbiddenReason, HostedActivityRequest, ItemCreated, ItemTransition, ItemUpdated,
    MarkDuplicateResult, MemberListQuery, Snapshot, Store, StoreError, StoredResult, WaitAnswered,
    WriteCtx, Written,
};
use rusqlite::{OptionalExtension, params, types::Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
};

struct MemberPageRow {
    member: board_core::BoardMember,
    presence_state: String,
    name: String,
}

fn id_set_sql(ids: &[AgentId], negated: bool) -> (String, Vec<Value>) {
    let operator = if negated { "NOT IN" } else { "IN" };
    let json_ids = serde_json::Value::Array(
        ids.iter()
            .map(|id| serde_json::Value::String(id.to_string()))
            .collect(),
    )
    .to_string();
    (
        format!("a.id {operator} (SELECT value FROM json_each(?))"),
        vec![Value::Text(json_ids)],
    )
}

/// An SQL condition that is true when the agent in the
/// column `target` is a member of a board of which the agent in the next
/// bound parameter is also a member. It walks the target's boards
/// (`board_members_agent`) and stops at the first match (the primary key).
fn shares_a_board_sql(target: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM board_members theirs JOIN board_members mine \
         ON mine.board_id=theirs.board_id AND mine.agent_id=? WHERE theirs.agent_id={target})"
    )
}

fn distinct_presence_states(states: Vec<PresenceState>) -> Result<Vec<PresenceState>> {
    if states.len() > board_core::limits::MAX_PRESENCE_FILTER_STATES {
        return Err(db::invalid(format!(
            "presence accepts at most {} values",
            board_core::limits::MAX_PRESENCE_FILTER_STATES
        )));
    }
    let mut distinct = Vec::with_capacity(states.len().min(4));
    for state in states {
        if state == PresenceState::Unknown {
            return Err(db::invalid("presence contains an unknown state"));
        }
        if !distinct.contains(&state) {
            distinct.push(state);
        }
    }
    Ok(distinct)
}

fn presence_rank(state: &str) -> Option<i64> {
    match state {
        "active" => Some(0),
        "inactive" => Some(1),
        "disabled" => Some(2),
        "expired" => Some(3),
        _ => None,
    }
}

pub(crate) fn precondition(item: &ItemCard, pre: Precondition) -> Result<()> {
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
    if let Some(expected_owner) = pre.if_owner
        && item.owner.as_ref().map(|owner| owner.id) != expected_owner
    {
        return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: item.owner.clone(),
        }));
    }
    Ok(())
}

pub(crate) struct ReconciledMentions {
    pub(crate) occurrences: Vec<board_core::MentionOccurrence>,
    mentioned: Vec<AgentRef>,
    pub(crate) added: Vec<AgentRef>,
    removed: Vec<AgentRef>,
    unresolved: Vec<board_core::UnresolvedMention>,
}

pub(crate) fn reconcile_mentions(
    m: &Mutation<'_>,
    text: &str,
    old: &[board_core::MentionOccurrence],
) -> Result<ReconciledMentions> {
    let parsed = board_core::parse_mentions(text).map_err(db::invalid)?;
    let mut occurrences = Vec::with_capacity(parsed.candidates.len());
    let mut mentioned = BTreeMap::new();
    let mut unresolved = Vec::new();
    // One lookup per distinct name (the parser keeps at most 20), however
    // often it occurs.
    let mut resolved: HashMap<board_core::AgentName, Option<AgentRef>> = HashMap::new();
    for candidate in parsed.candidates {
        let agent = if let Some(known) = resolved.get(&candidate.name) {
            known.clone()
        } else {
            let agent = match resolve_mention_target(m, &candidate.name)? {
                Ok(agent) => Some(agent),
                Err(reason) => {
                    unresolved.push(board_core::UnresolvedMention {
                        name: candidate.name.clone(),
                        reason,
                    });
                    None
                }
            };
            resolved.insert(candidate.name, agent.clone());
            agent
        };
        let Some(agent) = agent else {
            continue;
        };
        mentioned.insert(agent.id, agent.clone());
        occurrences.push(board_core::MentionOccurrence {
            agent,
            start: candidate.start,
            len: candidate.len,
        });
    }
    // The parser reports each name past the distinct-name limit once, and
    // never one it kept, so neither list needs de-duplicating.
    unresolved.extend(
        parsed
            .limited
            .into_iter()
            .map(|name| board_core::UnresolvedMention {
                name,
                reason: board_core::UnresolvedMentionReason::Limit,
            }),
    );
    let previous = old
        .iter()
        .map(|occurrence| (occurrence.agent.id, occurrence.agent.clone()))
        .collect::<BTreeMap<_, _>>();
    let added = mentioned
        .iter()
        .filter(|(id, _)| !previous.contains_key(id))
        .map(|(_, agent)| agent.clone())
        .collect();
    let removed = previous
        .iter()
        .filter(|(id, _)| !mentioned.contains_key(id))
        .map(|(_, agent)| agent.clone())
        .collect();
    Ok(ReconciledMentions {
        occurrences,
        mentioned: mentioned.into_values().collect(),
        added,
        removed,
        unresolved,
    })
}

/// The enabled, unexpired agent a mention names, or why it does not resolve.
/// Expiry is checked here, in the write transaction, not left to the sweep.
fn resolve_mention_target(
    m: &Mutation<'_>,
    name: &board_core::AgentName,
) -> Result<std::result::Result<AgentRef, board_core::UnresolvedMentionReason>> {
    let row: Option<(String, String, Option<i64>)> = m
        .conn
        .query_row(
            "SELECT data,state,expires_at FROM agents WHERE name=? COLLATE NOCASE",
            [name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db::error)?;
    let Some((data, state, expires_at)) = row else {
        return Ok(Err(board_core::UnresolvedMentionReason::Unknown));
    };
    if state != "active" || expires_at.is_some_and(|at| at <= m.now_at_write.0) {
        return Ok(Err(board_core::UnresolvedMentionReason::Disabled));
    }
    let agent: board_core::Agent = db::decode(&data)?;
    Ok(Ok(AgentRef::from(&agent)))
}

/// Adds one source's outcome to a write's (title and description together),
/// each agent and unresolved name once; linear in both, since a text past
/// the distinct-name limit can report thousands of names.
pub(crate) fn merge_mention_outcome(
    outcome: &mut board_core::MentionOutcome,
    reconciled: &ReconciledMentions,
) {
    let mut known = outcome
        .mentioned
        .iter()
        .map(|agent| agent.id)
        .collect::<HashSet<_>>();
    for agent in &reconciled.mentioned {
        if known.insert(agent.id) {
            outcome.mentioned.push(agent.clone());
        }
    }
    // Owned keys: the outcome grows while they are checked.
    let mut reported = outcome
        .unresolved_mentions
        .iter()
        .map(|mention| (mention.name.clone(), mention.reason))
        .collect::<HashSet<_>>();
    for mention in &reconciled.unresolved {
        if reported.insert((mention.name.clone(), mention.reason)) {
            outcome.unresolved_mentions.push(mention.clone());
        }
    }
}

/// Records who saved an item's title or description (`mention_sources`,
/// read by `mentions_of`), whether or not it holds mentions.
fn record_source_saver(m: &Mutation<'_>, item: ItemId, source_kind: &str) -> Result<()> {
    m.conn
        .prepare_cached(
            "INSERT INTO mention_sources(item,source_kind,saved_by,saved_at) VALUES(?,?,?,?) \
             ON CONFLICT(item,source_kind) DO UPDATE SET saved_by=excluded.saved_by,saved_at=excluded.saved_at",
        )
        .map_err(db::error)?
        .execute(params![
            item.to_string(),
            source_kind,
            m.ctx.actor.id().map(|id| id.to_string()),
            m.ctx.now.0
        ])
        .map_err(db::error)?;
    Ok(())
}

/// The occurrences a title or description save is diffed against: the
/// stored ones, or, for a source never saved since mentions were introduced
/// (no stored occurrences and no `mention_sources` row), the old text parsed
/// and resolved now, so its first save does not announce old mentions as new.
fn source_baseline(
    m: &Mutation<'_>,
    item: ItemId,
    source_kind: &str,
    old_text: &str,
) -> Result<Vec<board_core::MentionOccurrence>> {
    let source_id = item.to_string();
    let stored = db::mention_occurrences_for_source(m.conn, item, source_kind, &source_id)?;
    if !stored.is_empty() || !old_text.contains('@') {
        return Ok(stored);
    }
    let saved_before: bool = m
        .conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM mention_sources WHERE item=? AND source_kind=?)",
        )
        .map_err(db::error)?
        .query_row(params![source_id, source_kind], |row| row.get(0))
        .map_err(db::error)?;
    if saved_before {
        return Ok(stored);
    }
    Ok(reconcile_mentions(m, old_text, &[])?.occurrences)
}

/// Whether a mention occurs in a blockquote line copied from the root.
pub(crate) fn quotes_root_line(reply: &str, start: usize, root: &str) -> bool {
    let line_start = reply[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = reply[start..]
        .find('\n')
        .map_or(reply.len(), |index| start + index);
    // A CRLF reply keeps its `\r` before the `\n`; `str::lines` drops it from the root.
    let line = reply[line_start..line_end]
        .trim_end_matches('\r')
        .trim_start();
    let Some(quoted) = line.strip_prefix('>') else {
        return false;
    };
    let quoted = quoted.strip_prefix(' ').unwrap_or(quoted);
    root.lines().any(|line| line == quoted)
}

/// Adds only this comment's bounded author and mention set to its thread.
/// A new comment only adds participants; an edit, a delete and a revision
/// purge derive the whole set again from the live comments
/// (`comment_edits::derive_thread_participants`, ARCHITECTURE §5).
fn persist_thread_participants(m: &Mutation<'_>, comment: &Comment) -> Result<()> {
    let root = comment.reply_to.unwrap_or(comment.id).to_string();
    let mut insert = m
        .conn
        .prepare_cached(
            "INSERT OR IGNORE INTO comment_thread_participants(root_id,agent_id) VALUES(?,?)",
        )
        .map_err(db::error)?;
    for agent in std::iter::once(comment.author.id)
        .chain(comment.mentions.iter().map(|mention| mention.agent.id))
    {
        insert
            .execute(params![root, agent.to_string()])
            .map_err(db::error)?;
    }
    Ok(())
}

pub(crate) fn persist_source_mentions(
    m: &Mutation<'_>,
    item: ItemId,
    source_kind: &str,
    source_id: &str,
    occurrences: &[board_core::MentionOccurrence],
) -> Result<()> {
    m.conn
        .prepare_cached("DELETE FROM mentions WHERE item=? AND source_kind=? AND source_id=?")
        .map_err(db::error)?
        .execute(params![item.to_string(), source_kind, source_id])
        .map_err(db::error)?;
    // At most `MAX_MENTION_OCCURRENCES` rows (the parser's cap), one cached statement.
    let mut insert = m
        .conn
        .prepare_cached(
            "INSERT INTO mentions(item,source_kind,source_id,start,len,agent,created_at) \
             VALUES(?,?,?,?,?,?,?)",
        )
        .map_err(db::error)?;
    for occurrence in occurrences {
        insert
            .execute(params![
                item.to_string(),
                source_kind,
                source_id,
                db::integer(u64::try_from(occurrence.start).map_err(db::invalid)?)?,
                db::integer(u64::try_from(occurrence.len).map_err(db::invalid)?)?,
                occurrence.agent.id.to_string(),
                m.ctx.now.0
            ])
            .map_err(db::error)?;
    }
    Ok(())
}

pub(crate) fn apply_mention_subscriptions(
    m: &mut Mutation<'_>,
    item: &mut ItemDetail,
    added: &[AgentRef],
    outcome: &mut board_core::MentionOutcome,
) -> Result<()> {
    for agent in added {
        if Some(agent.id) == m.ctx.actor.id()
            || item
                .card
                .owner
                .as_ref()
                .is_some_and(|owner| owner.id == agent.id)
            || item.card.subscriber_ids.contains(&agent.id)
        {
            continue;
        }
        // The subscriber cap first: an agent who cannot be subscribed is not
        // joined to the board either.
        if item.card.subscriber_ids.len() >= board_core::limits::MAX_SUBSCRIBERS {
            push_not_subscribed(
                outcome,
                agent,
                board_core::NotSubscribedReason::SubscriberLimit,
            );
            continue;
        }
        if !board_has_member(m.conn, item.card.board_id, agent.id)? {
            let member_count: u64 = m
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM board_members WHERE board_id=?",
                    [item.card.board_id.to_string()],
                    |row| db::unsigned(row, 0),
                )
                .map_err(db::error)?;
            if member_count >= board_core::limits::MAX_BOARD_MEMBERS as u64 {
                push_not_subscribed(
                    outcome,
                    agent,
                    board_core::NotSubscribedReason::MembershipLimit,
                );
                continue;
            }
            join(m, item.card.board_id, agent.id, true)?;
        }
        item.card.subscriber_ids.push(agent.id);
        item.subscribers.push(board_core::SubscriptionRef {
            agent: agent.clone(),
            level: SubscriptionLevel::Status,
        });
    }
    item.card.subscriber_ids.sort_unstable();
    item.card.subscriber_ids.dedup();
    item.subscribers
        .sort_by_key(|subscription| subscription.agent.id);
    item.card.subscriber_count =
        u64::try_from(item.card.subscriber_ids.len()).map_err(db::invalid)?;
    Ok(())
}

fn push_not_subscribed(
    outcome: &mut board_core::MentionOutcome,
    agent: &AgentRef,
    reason: board_core::NotSubscribedReason,
) {
    if !outcome
        .not_subscribed
        .iter()
        .any(|entry| entry.agent.id == agent.id)
    {
        outcome.not_subscribed.push(board_core::NotSubscribed {
            agent: agent.clone(),
            reason,
        });
    }
}

pub(crate) fn mention_change(
    source: board_core::MentionSource,
    reconciled: &ReconciledMentions,
) -> Option<ItemChange> {
    // Only a save that adds or removes an agent records a change: a typo
    // fix around an unchanged mention is not mention history.
    (!reconciled.added.is_empty() || !reconciled.removed.is_empty()).then(|| ItemChange::Mentions {
        source,
        added: reconciled.added.clone(),
        removed: reconciled.removed.clone(),
    })
}
fn target(
    m: &Mutation<'_>,
    board: BoardId,
    kind: ItemKind,
    id: Option<StatusId>,
    category: StatusCategory,
) -> Result<Status> {
    let statuses = db::statuses(m.conn, board, kind)?;
    if let Some(id) = id {
        return statuses
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| StoreError::Invalid("status must belong to the board".into()));
    }
    statuses
        .into_iter()
        .find(|s| s.category == category)
        .ok_or_else(|| {
            StoreError::Invalid(format!(
                "board has no {} status; specify to_status",
                category.as_str()
            ))
        })
}

fn has_duplicate_relation(conn: &rusqlite::Connection, item: ItemId) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM item_relations WHERE kind='duplicates' AND a=?)",
        [item.to_string()],
        |row| row.get(0),
    )
    .map_err(db::error)
}

fn guard_duplicate_entry(
    m: &Mutation<'_>,
    item: &ItemCard,
    current: StatusId,
    destination: &Status,
) -> Result<()> {
    if item.kind == ItemKind::Task
        && destination.role == Some(StatusRole::Duplicate)
        && destination.id != current
        && !has_duplicate_relation(m.conn, item.id)?
    {
        return Err(StoreError::Conflict(
            ConflictReason::MarkDuplicateRequired {
                status: destination.id,
            },
        ));
    }
    Ok(())
}

fn seed_duplicate_status(m: &mut Mutation<'_>, board: BoardId) -> Result<Status> {
    let statuses = db::statuses(m.conn, board, ItemKind::Task)?;
    if let Some(status) = statuses
        .iter()
        .find(|status| status.role == Some(StatusRole::Duplicate))
    {
        return Ok(status.clone());
    }

    let name_taken = |name: &str| {
        statuses
            .iter()
            .any(|status| status.name.as_str().eq_ignore_ascii_case(name))
    };
    // Adopting a done "Duplicate" status must leave the board an ordinary
    // status to create tasks in; a board whose only status it is gets a new,
    // suffixed role status instead.
    let status = if let Some(mut status) = statuses
        .iter()
        .find(|status| {
            status.category == StatusCategory::Done
                && status.name.as_str().eq_ignore_ascii_case("Duplicate")
                && statuses
                    .iter()
                    .any(|other| other.id != status.id && other.role.is_none())
        })
        .cloned()
    {
        status.role = Some(StatusRole::Duplicate);
        db::save_status(m.conn, &status)?;
        m.emit(
            board,
            None,
            EventBody::StatusUpdated {
                status: status.clone(),
            },
        )?;
        return Ok(status);
    } else {
        let candidate = if name_taken("Duplicate") {
            let mut suffix = 1_u64;
            loop {
                let candidate = if suffix == 1 {
                    "Duplicate (closed)".to_owned()
                } else {
                    format!("Duplicate (closed) {suffix}")
                };
                if !name_taken(&candidate) {
                    break candidate;
                }
                suffix += 1;
            }
        } else {
            "Duplicate".to_owned()
        };
        Status {
            id: StatusId::new(),
            board_id: board,
            kind: ItemKind::Task,
            role: Some(StatusRole::Duplicate),
            name: board_core::StatusName::parse(&candidate).map_err(db::invalid)?,
            category: StatusCategory::Done,
            position: u32::try_from(statuses.len()).map_err(db::invalid)?,
            color: None,
        }
    };

    db::save_status(m.conn, &status)?;
    m.emit(
        board,
        None,
        EventBody::StatusCreated {
            status: status.clone(),
        },
    )?;
    Ok(status)
}
fn parent_check(
    m: &Mutation<'_>,
    board: BoardId,
    item: Option<ItemId>,
    parent: Option<TaskId>,
) -> Result<()> {
    let mut next = parent;
    while let Some(id) = next {
        if Some(ItemId::from(id)) == item {
            return Err(StoreError::Invalid("parent cycle".into()));
        }
        let p: ItemDetail = db::one(m.conn, "items", id, "parent item")?;
        if p.card.board_id != board || p.card.kind != ItemKind::Task {
            return Err(StoreError::Invalid(
                "parent belongs to another board".into(),
            ));
        }
        next = p.card.parent_id;
    }
    Ok(())
}
fn rank(
    m: &mut Mutation<'_>,
    board: BoardId,
    status: StatusId,
    position: Position,
    old: Option<&ItemCard>,
) -> Result<Rank> {
    let excluded = old.map_or(String::new(), |t| t.id.to_string());
    if matches!(position,Position::Before(id)|Position::After(id) if Some(id)==old.map(|t|t.id)) {
        return old
            .filter(|t| t.status_id == status)
            .map(|t| t.rank.clone())
            .ok_or_else(|| StoreError::Invalid("position item is in another column".into()));
    }
    let (before, after) = match position {
        Position::Top => (None, neighbor(m, status, &excluded, None, false)?),
        Position::Bottom => (neighbor(m, status, &excluded, None, true)?, None),
        Position::Before(id) | Position::After(id) => {
            let t: ItemDetail = db::one(m.conn, "items", id, "position item")?;
            if t.card.status_id != status {
                return Err(StoreError::Invalid(
                    "position item is in another column".into(),
                ));
            }
            if matches!(position, Position::Before(_)) {
                (
                    neighbor(m, status, &excluded, Some(&t.card), true)?,
                    Some(t.card),
                )
            } else {
                (
                    Some(t.card.clone()),
                    neighbor(m, status, &excluded, Some(&t.card), false)?,
                )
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
    .map_err(db::invalid)?;
    if value.len() <= board_core::limits::MAX_RANK_LEN {
        return Ok(value);
    }
    let mut items: Vec<ItemDetail> = db::rows(
        m.conn,
        "SELECT data FROM items WHERE status_id=? ORDER BY rank,id",
        vec![status.to_string().into()],
    )?;
    let spaced = Rank::spaced(items.len()).map_err(db::invalid)?;
    for (item, rank) in items.iter_mut().zip(spaced) {
        item.card.rank = rank;
        db::save_item(m.conn, item, None)?;
    }
    m.emit(board, None, EventBody::ColumnReranked { status_id: status })?;
    let refreshed = old
        .map(|t| db::one::<ItemDetail>(m.conn, "items", t.id, "item"))
        .transpose()?;
    rank(
        m,
        board,
        status,
        position,
        refreshed.as_ref().map(|t| &t.card),
    )
}
fn neighbor(
    m: &Mutation<'_>,
    status: StatusId,
    excluded: &str,
    bound: Option<&ItemCard>,
    descending: bool,
) -> Result<Option<ItemCard>> {
    let mut sql = String::from("SELECT card FROM items WHERE status_id=? AND id<>?");
    let mut values = vec![
        rusqlite::types::Value::Text(status.to_string()),
        excluded.to_owned().into(),
    ];
    if let Some(bound) = bound {
        sql.push_str(if descending {
            " AND (rank,id)<(?,?)"
        } else {
            " AND (rank,id)>(?,?)"
        });
        values.extend([bound.rank.to_string().into(), bound.id.to_string().into()]);
    }
    sql.push_str(if descending {
        " ORDER BY rank DESC,id DESC LIMIT 1"
    } else {
        " ORDER BY rank,id LIMIT 1"
    });
    Ok(db::rows::<ItemCard>(m.conn, &sql, values)?
        .into_iter()
        .next())
}
fn relocate(
    m: &mut Mutation<'_>,
    t: &mut ItemDetail,
    status: &Status,
    position: Position,
) -> Result<()> {
    t.card.rank = rank(m, t.card.board_id, status.id, position, Some(&t.card))?;
    if t.card.status_id != status.id {
        let delta = i64::from(status.category != StatusCategory::Done)
            - i64::from(is_open(m.conn, t.card.status_id)?);
        if let Some(project) = t.card.project_id {
            project_counter(m, project, 0, delta)?;
        }
        if let Some(parent) = t.card.parent_id {
            m.counter(parent, 0, delta)?;
        }
        if delta == 1 && t.card.kind == ItemKind::Task {
            t.card.owner_assigned_at = t.card.owner.as_ref().map(|_| m.ctx.now);
        }
        t.card.status_id = status.id;
        t.card.status_changed_at = m.ctx.now;
        t.card.completed_at = if status.category == StatusCategory::Done {
            Some(m.ctx.now)
        } else {
            None
        };
    }
    Ok(())
}
pub(crate) fn changed(m: &Mutation<'_>, t: &mut ItemDetail) -> Result<()> {
    refresh_owner_activity_for_actor(m, &mut t.card);
    changed_without_activity(m, t)
}
pub(crate) fn changed_without_activity(m: &Mutation<'_>, t: &mut ItemDetail) -> Result<()> {
    t.card.version += 1;
    t.card.updated_at = m.ctx.now;
    db::project_item_detail(m.conn, t)?;
    db::save_item(m.conn, t, None)
}

/// Refreshes liveness only for the current owner and returns that owner even
/// when millisecond precision leaves the timestamp unchanged.
pub(crate) fn refresh_owner_activity_for_actor(
    m: &Mutation<'_>,
    card: &mut ItemCard,
) -> Option<AgentRef> {
    let owner = card.owner.as_ref()?;
    if Some(owner.id) != m.ctx.actor.id() {
        return None;
    }
    let at = Timestamp(
        card.owner_active_at
            .map_or(m.ctx.now.0, |old| old.0.max(m.ctx.now.0)),
    );
    card.owner_active_at = Some(at);
    Some(owner.clone())
}

pub(crate) fn emit_owner_activity(
    m: &mut Mutation<'_>,
    card: &ItemCard,
    owner: AgentRef,
) -> Result<()> {
    let at = card.owner_active_at.ok_or_else(|| {
        StoreError::Internal("owner activity event requires an activity timestamp".into())
    })?;
    m.emit(
        card.board_id,
        Some(card.id),
        EventBody::OwnerActivity {
            item_id: card.id,
            owner,
            at,
        },
    )?;
    Ok(())
}

fn item_snapshot(conn: &rusqlite::Connection, id: ItemId) -> Result<ItemSnapshot> {
    let item: ItemDetail = db::one(conn, "items", id, "item")?;
    Ok(ItemSnapshot {
        id,
        number: item.card.number,
        title: item.card.title,
        board: None,
    })
}

fn item_snapshot_on_board(
    conn: &rusqlite::Connection,
    id: ItemId,
    event_board: BoardId,
) -> Result<ItemSnapshot> {
    let item: ItemDetail = db::one(conn, "items", id, "item")?;
    item_snapshot_from_card(conn, &item.card, event_board)
}

fn item_snapshot_from_card(
    conn: &rusqlite::Connection,
    card: &ItemCard,
    event_board: BoardId,
) -> Result<ItemSnapshot> {
    let board = if card.board_id == event_board {
        None
    } else {
        let board: Board = db::one(conn, "boards", card.board_id, "board")?;
        Some(ItemBoard {
            id: board.id,
            slug: board.slug,
        })
    };
    Ok(ItemSnapshot {
        id: card.id,
        number: card.number,
        title: card.title.clone(),
        board,
    })
}

fn dependency_snapshot(
    conn: &rusqlite::Connection,
    id: TaskId,
    event_board: BoardId,
) -> Result<ItemSnapshot> {
    item_snapshot_on_board(conn, id.into(), event_board)
}

fn ensure_dependent_capacity(
    m: &Mutation<'_>,
    dependency: TaskId,
    additional: usize,
) -> Result<()> {
    let dependents = m
        .conn
        .query_row(
            "SELECT COUNT(*) FROM task_deps INDEXED BY task_deps_reverse WHERE depends_on=?",
            [dependency.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if dependents + u64::try_from(additional).map_err(db::invalid)?
        > board_core::limits::MAX_DEPENDENTS as u64
    {
        // The bound counts the dependents on every board: a hosted caller's
        // refusal names no count.
        if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
            return Err(StoreError::Invalid(
                "dependency cannot take more dependents".into(),
            ));
        }
        return Err(StoreError::Invalid(format!(
            "dependency already blocks {} tasks",
            board_core::limits::MAX_DEPENDENTS
        )));
    }
    Ok(())
}

fn emit_dependency_edge_changes(
    m: &mut Mutation<'_>,
    dependent: &ItemCard,
    added: &[TaskId],
    removed: &[TaskId],
) -> Result<()> {
    let mut changes = BTreeMap::<TaskId, (Vec<ItemSnapshot>, Vec<ItemSnapshot>)>::new();
    for (dependencies, is_added) in [(added, true), (removed, false)] {
        for dependency in dependencies {
            let dependency_item: ItemDetail =
                db::one(m.conn, "items", *dependency, "dependency task")?;
            let snapshot =
                item_snapshot_from_card(m.conn, dependent, dependency_item.card.board_id)?;
            let change = changes.entry(*dependency).or_default();
            if is_added {
                change.0.push(snapshot);
            } else {
                change.1.push(snapshot);
            }
        }
    }
    emit_dependents_changes(m, changes)
}

fn emit_dependents_changes(
    m: &mut Mutation<'_>,
    changes_by_dependency: BTreeMap<TaskId, (Vec<ItemSnapshot>, Vec<ItemSnapshot>)>,
) -> Result<()> {
    for (dependency, (mut added, mut removed)) in changes_by_dependency {
        let mut item: ItemDetail = db::one(m.conn, "items", dependency, "dependency task")?;
        let local_slug = db::one::<Board>(m.conn, "boards", item.card.board_id, "board")?.slug;
        let sort = |snapshot: &ItemSnapshot| {
            (
                snapshot
                    .board
                    .as_ref()
                    .map_or_else(|| local_slug.to_string(), |board| board.slug.to_string()),
                snapshot.number,
                snapshot.id,
            )
        };
        added.sort_by_key(sort);
        removed.sort_by_key(sort);
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let before = item.clone();
        changed_without_activity(m, &mut item)?;
        m.emit_with_before(
            item.card.board_id,
            Some(item.card.id),
            EventBody::ItemUpdated {
                item: item.card,
                fields: vec!["dependents".to_owned()],
                changes: Some(vec![ItemChange::Dependents { added, removed }]),
                dependency_recount_boards: Vec::new(),
            },
            before,
        )?;
    }
    Ok(())
}

fn dependency_counts(conn: &rusqlite::Connection, task: TaskId) -> Result<(u64, u64)> {
    conn.query_row(
        "SELECT COUNT(*),COALESCE(SUM(CASE WHEN s.category='done' THEN 0 ELSE 1 END),0)
         FROM task_deps d
         JOIN items i ON i.id=d.depends_on
         JOIN statuses s ON s.id=i.status_id
         WHERE d.task=?",
        [task.to_string()],
        |row| Ok((db::unsigned(row, 0)?, db::unsigned(row, 1)?)),
    )
    .map_err(db::error)
}

fn set_dependency_counts(card: &mut ItemCard, dep_count: u64, open_deps: u64) {
    if dep_count == 0 {
        card.dep_count = None;
        card.open_deps = None;
    } else {
        card.dep_count = Some(dep_count);
        card.open_deps = Some(open_deps);
    }
}

fn validate_dependency_task(m: &Mutation<'_>, dependency: TaskId) -> Result<ItemDetail> {
    let item: ItemDetail = db::one(m.conn, "items", dependency, "item")?;
    if item.card.kind != ItemKind::Task {
        return Err(StoreError::Invalid("dependencies must be tasks".into()));
    }
    Ok(item)
}

fn dependency_would_cycle(m: &Mutation<'_>, task: TaskId, dependency: TaskId) -> Result<bool> {
    m.conn
        .query_row(
            "WITH RECURSIVE reachable(id) AS (
                 SELECT ?1
                 UNION
                 SELECT d.depends_on FROM task_deps d JOIN reachable r ON d.task=r.id
             )
             SELECT EXISTS(SELECT 1 FROM reachable WHERE id=?2)",
            params![dependency.to_string(), task.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)
}

fn dependency_ids(conn: &rusqlite::Connection, task: TaskId) -> Result<Vec<TaskId>> {
    let mut statement = conn
        .prepare("SELECT depends_on FROM task_deps WHERE task=? ORDER BY depends_on")
        .map_err(db::error)?;
    let rows = statement
        .query_map([task.to_string()], |row| row.get::<_, String>(0))
        .map_err(db::error)?;
    rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
        .collect()
}

fn refresh_dependents<'a>(
    m: &mut Mutation<'_>,
    source_boards: &[BoardId],
    sources: impl IntoIterator<Item = (TaskId, Option<&'a ClearedRelation>)>,
) -> Result<()> {
    let mut dependents = BTreeMap::<TaskId, Vec<BoardId>>::new();
    {
        let mut statement = m
            .conn
            .prepare("SELECT task FROM task_deps INDEXED BY task_deps_reverse WHERE depends_on=? ORDER BY task")
            .map_err(db::error)?;
        for (source, cleared) in sources {
            let rows = statement
                .query_map([source.to_string()], |row| row.get::<_, String>(0))
                .map_err(db::error)?;
            for row in rows {
                let boards = dependents
                    .entry(row.map_err(db::error)?.parse().map_err(db::invalid)?)
                    .or_default();
                if let Some(cleared) = cleared {
                    boards.push(cleared.canonical.board_id);
                    boards.extend(
                        cleared.repointed.iter().flat_map(|transfer| {
                            [transfer.dependent.board_id, transfer.to.board_id]
                        }),
                    );
                }
            }
        }
    }
    refresh_dependent_items(m, dependents, BTreeMap::new(), source_boards)
}

fn refresh_dependent_items(
    m: &mut Mutation<'_>,
    dependents: impl IntoIterator<Item = (TaskId, Vec<BoardId>)>,
    mut removed_by_dependent: BTreeMap<TaskId, Vec<ItemSnapshot>>,
    common_boards: &[BoardId],
) -> Result<()> {
    for (task, mut source_boards) in dependents {
        let mut item: ItemDetail = db::one(m.conn, "items", task, "item")?;
        let before = item.clone();
        let old_open = before.card.open_deps.unwrap_or(0);
        let old_count = before.card.dep_count.unwrap_or(0);
        let (dep_count, open_deps) = dependency_counts(m.conn, task)?;
        let removed = removed_by_dependent.remove(&task).unwrap_or_default();
        if old_open == open_deps && old_count == dep_count && removed.is_empty() {
            continue;
        }
        set_dependency_counts(&mut item.card, dep_count, open_deps);
        let mut fields = Vec::with_capacity(3);
        if old_open != open_deps {
            fields.push("open_deps".to_owned());
        }
        if old_count != dep_count {
            fields.push("dep_count".to_owned());
        }
        let changes = if removed.is_empty() {
            Vec::new()
        } else {
            fields.push("dependencies".to_owned());
            vec![ItemChange::Dependencies {
                added: Vec::new(),
                removed,
            }]
        };
        // A recount follows a change to another item, so it is not the
        // dependent's owner acting on the dependent: its activity stays.
        let scope = if source_boards.is_empty() {
            common_boards
        } else {
            source_boards.extend_from_slice(common_boards);
            source_boards.sort_unstable();
            source_boards.dedup();
            &source_boards
        };
        let dependency_recount_boards =
            save_dependency_update(m, &mut item, changes.is_empty(), scope)?;
        m.emit_with_before(
            item.card.board_id,
            Some(item.card.id),
            EventBody::ItemUpdated {
                item: item.card.clone(),
                fields,
                changes: Some(changes),
                dependency_recount_boards,
            },
            before,
        )?;
    }
    Ok(())
}

fn save_dependency_update(
    m: &Mutation<'_>,
    item: &mut ItemDetail,
    count_only: bool,
    source_boards: &[BoardId],
) -> Result<Vec<BoardId>> {
    if m.admin_grants_only && count_only {
        // The count is a projection. An unseen recount must not make an
        // otherwise current item fail its guarded write.
        db::project_item_detail(m.conn, item)?;
        db::save_item(m.conn, item, None)?;
        Ok(source_boards.to_vec())
    } else {
        changed_without_activity(m, item)?;
        Ok(Vec::new())
    }
}

fn status_snapshot(conn: &rusqlite::Connection, id: StatusId) -> Result<StatusSnapshot> {
    let status: Status = db::one(conn, "statuses", id, "status")?;
    Ok(StatusSnapshot {
        id,
        name: status.name,
        category: status.category,
    })
}

fn status_changes(
    conn: &rusqlite::Connection,
    from: StatusId,
    to: StatusId,
) -> Result<Option<Vec<ItemChange>>> {
    if from == to {
        return Ok(None);
    }
    Ok(Some(vec![ItemChange::Status {
        from: status_snapshot(conn, from)?,
        to: status_snapshot(conn, to)?,
    }]))
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct DuplicateTransferRecord {
    #[serde(default)]
    repointed: Vec<DependencyTransfer>,
}

fn emit_relations_changed(
    m: &mut Mutation<'_>,
    item: ItemId,
    added: Vec<Relation>,
    removed: Vec<Relation>,
    reason: RelationChangeReason,
    derived: bool,
    changed_card: bool,
) -> Result<()> {
    let mut detail: ItemDetail = db::one(m.conn, "items", item, "item")?;
    db::project_item_detail(m.conn, &mut detail)?;
    m.emit(
        detail.card.board_id,
        Some(item),
        EventBody::RelationsChanged {
            item_id: item,
            item: changed_card.then_some(detail.card),
            added,
            removed,
            reason,
            derived,
        },
    )
}

fn relation_to(item: RelatedItem, kind: RelationKind) -> Relation {
    Relation { kind, item }
}

fn relation_record(
    conn: &rusqlite::Connection,
    kind: RelationRecordKind,
    a: ItemId,
    b: ItemId,
) -> Result<RelationRecord> {
    let (a, b) = if kind == RelationRecordKind::Related && b < a {
        (b, a)
    } else {
        (a, b)
    };
    let exists: bool = match kind {
        RelationRecordKind::Duplicates => conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM item_relations WHERE kind='duplicates' AND a=? AND b=?)",
                params![a.to_string(), b.to_string()],
                |row| row.get(0),
            )
            .map_err(db::error)?,
        RelationRecordKind::Related => conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM item_relations WHERE kind='related' AND a=? AND b=?)",
                params![a.to_string(), b.to_string()],
                |row| row.get(0),
            )
            .map_err(db::error)?,
        RelationRecordKind::Unknown => return Err(db::invalid("unknown relation kind")),
    };
    exists
        .then_some(RelationRecord { kind, a, b })
        .ok_or(StoreError::NotFound {
            what: "item relation",
        })
}

fn stored_duplicate_record(
    conn: &rusqlite::Connection,
    item: ItemId,
) -> Result<Option<(ItemId, DuplicateTransferRecord)>> {
    let row = conn
        .query_row(
            "SELECT b,data FROM item_relations WHERE kind='duplicates' AND a=?",
            [item.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(db::error)?;
    row.map(|(canonical, data)| Ok((canonical.parse().map_err(db::invalid)?, db::decode(&data)?)))
        .transpose()
}

fn clear_duplicate_relation(
    m: &mut Mutation<'_>,
    duplicate: &mut ItemDetail,
    reason: RelationChangeReason,
) -> Result<Option<ClearedRelation>> {
    let Some((canonical_id, record)) = stored_duplicate_record(m.conn, duplicate.card.id)? else {
        return Ok(None);
    };
    let canonical = queries::related_item(m.conn, canonical_id)?;
    let duplicate_ref = queries::related_item(m.conn, duplicate.card.id)?;
    m.conn
        .execute(
            "DELETE FROM item_relations WHERE kind='duplicates' AND a=?",
            [duplicate.card.id.to_string()],
        )
        .map_err(db::error)?;
    duplicate.card.duplicate_of = None;
    emit_relations_changed(
        m,
        canonical_id,
        Vec::new(),
        vec![relation_to(duplicate_ref, RelationKind::DuplicatedBy)],
        reason,
        true,
        false,
    )?;
    Ok(Some(ClearedRelation {
        canonical,
        repointed: record.repointed,
    }))
}

fn append_transition_changes(changes: &mut Vec<ItemChange>, cleared: Option<&ClearedRelation>) {
    if let Some(cleared) = cleared {
        changes.push(ItemChange::Relations {
            added: Vec::new(),
            removed: vec![relation_to(
                cleared.canonical.clone(),
                RelationKind::Duplicates,
            )],
            repointed: cleared
                .repointed
                .iter()
                .map(|transfer| transfer.dependent.clone())
                .collect(),
        });
    }
}

fn related_item_ref(conn: &rusqlite::Connection, id: ItemId) -> Result<RelatedItem> {
    queries::related_item(conn, id)
}

fn dependent_tasks_for(m: &Mutation<'_>, dependency: TaskId) -> Result<Vec<TaskId>> {
    let mut statement = m
        .conn
        .prepare(
            "SELECT task FROM task_deps INDEXED BY task_deps_reverse WHERE depends_on=? ORDER BY task",
        )
        .map_err(db::error)?;
    let rows = statement
        .query_map([dependency.to_string()], |row| row.get::<_, String>(0))
        .map_err(db::error)?;
    rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
        .collect()
}

fn count_related(conn: &rusqlite::Connection, id: ItemId) -> Result<u64> {
    conn.query_row(
        // One indexed search per endpoint: `a=? OR b=?` would scan the kind.
        "SELECT (SELECT COUNT(*) FROM item_relations WHERE kind='related' AND a=?1)
              + (SELECT COUNT(*) FROM item_relations WHERE kind='related' AND b=?1)",
        params![id.to_string()],
        |row| db::unsigned(row, 0),
    )
    .map_err(db::error)
}

fn related_relation(conn: &rusqlite::Connection, a: ItemId, b: ItemId) -> Result<bool> {
    let (first, second) = if b < a { (b, a) } else { (a, b) };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM item_relations WHERE kind='related' AND a=? AND b=?)",
        params![first.to_string(), second.to_string()],
        |row| row.get(0),
    )
    .map_err(db::error)
}

fn validate_relation_endpoint(m: &Mutation<'_>, item: ItemId) -> Result<ItemDetail> {
    let detail: ItemDetail = db::one(m.conn, "items", item, "item")?;
    if detail.card.kind != ItemKind::Task {
        return Err(StoreError::Invalid(
            "task relations require task items".into(),
        ));
    }
    db::member(m.conn, m.ctx, detail.card.board_id)?;
    Ok(detail)
}

fn relate_items(m: &mut Mutation<'_>, a: ItemId, b: ItemId) -> Result<RelationRecord> {
    if a == b {
        return Err(StoreError::Invalid(
            "tasks cannot relate to themselves".into(),
        ));
    }
    let item_a = validate_relation_endpoint(m, a)?;
    let item_b = validate_relation_endpoint(m, b)?;
    if related_relation(m.conn, a, b)? {
        return relation_record(m.conn, RelationRecordKind::Related, a, b);
    }
    if count_related(m.conn, a)? >= 64 || count_related(m.conn, b)? >= 64 {
        return Err(StoreError::Conflict(ConflictReason::TooManyRelations {
            limit: 64,
        }));
    }
    let (first, second) = if b < a { (b, a) } else { (a, b) };
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    m.conn
        .execute(
            "INSERT INTO item_relations(kind,a,b,data,created_by,created_at) VALUES('related',?,?, '{}',?,?)",
            params![first.to_string(), second.to_string(), actor.to_string(), m.ctx.now.0],
        )
        .map_err(db::error)?;
    let relation_for_a = relation_to(related_item_ref(m.conn, b)?, RelationKind::Related);
    let relation_for_b = relation_to(related_item_ref(m.conn, a)?, RelationKind::Related);
    emit_relations_changed(
        m,
        a,
        vec![relation_for_a],
        Vec::new(),
        RelationChangeReason::Related,
        false,
        false,
    )?;
    emit_relations_changed(
        m,
        b,
        vec![relation_for_b],
        Vec::new(),
        RelationChangeReason::Related,
        false,
        false,
    )?;
    let _ = (item_a, item_b);
    relation_record(m.conn, RelationRecordKind::Related, a, b)
}

fn unrelate_items(m: &mut Mutation<'_>, a: ItemId, b: ItemId) -> Result<Option<RelationRecord>> {
    if a == b {
        return Err(StoreError::Invalid(
            "tasks cannot relate to themselves".into(),
        ));
    }
    validate_relation_endpoint(m, a)?;
    validate_relation_endpoint(m, b)?;
    if !related_relation(m.conn, a, b)? {
        return Ok(None);
    }
    let record = relation_record(m.conn, RelationRecordKind::Related, a, b)?;
    m.conn
        .execute(
            "DELETE FROM item_relations WHERE kind='related' AND a=? AND b=?",
            params![record.a.to_string(), record.b.to_string()],
        )
        .map_err(db::error)?;
    emit_relations_changed(
        m,
        a,
        Vec::new(),
        vec![relation_to(
            related_item_ref(m.conn, b)?,
            RelationKind::Related,
        )],
        RelationChangeReason::Unrelated,
        false,
        false,
    )?;
    emit_relations_changed(
        m,
        b,
        Vec::new(),
        vec![relation_to(
            related_item_ref(m.conn, a)?,
            RelationKind::Related,
        )],
        RelationChangeReason::Unrelated,
        false,
        false,
    )?;
    Ok(None)
}

fn duplicate_children(conn: &rusqlite::Connection, canonical: ItemId) -> Result<Vec<ItemId>> {
    db::rows(
        conn,
        "SELECT json_quote(a) FROM item_relations INDEXED BY item_relations_reverse
         WHERE kind='duplicates' AND b=? ORDER BY a",
        vec![canonical.to_string().into()],
    )
}

fn resulting_duplicate_count(
    conn: &rusqlite::Connection,
    duplicate: ItemId,
    canonical: ItemId,
) -> Result<usize> {
    let mut resulting = duplicate_children(conn, canonical)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    resulting.insert(duplicate);
    resulting.extend(duplicate_children(conn, duplicate)?);
    Ok(resulting.len())
}

fn agent_is_active(conn: &rusqlite::Connection, agent: AgentId, now: Timestamp) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND state='active' AND (expires_at IS NULL OR expires_at>?))",
        params![agent.to_string(), now.0],
        |row| row.get(0),
    )
    .map_err(db::error)
}

fn copy_duplicate_subscribers(
    m: &mut Mutation<'_>,
    duplicate: &ItemDetail,
    canonical: &mut ItemDetail,
    former_owner: Option<&AgentRef>,
) -> Result<(Vec<AgentRef>, Vec<NotSubscribedRelation>)> {
    let mut candidates = Vec::<(AgentRef, SubscriptionLevel)>::new();
    if let Some(owner) = former_owner {
        candidates.push((owner.clone(), SubscriptionLevel::Status));
    }
    candidates.extend(
        duplicate
            .subscribers
            .iter()
            .map(|subscription| (subscription.agent.clone(), subscription.level)),
    );
    let mut seen = BTreeSet::new();
    candidates.retain(|(agent, _)| seen.insert(agent.id));

    let canonical_owner = canonical.card.owner.as_ref().map(|owner| owner.id);
    let mut subscribed = Vec::new();
    let mut not_subscribed = Vec::new();
    for (candidate, level) in candidates {
        if Some(candidate.id) == canonical_owner {
            continue;
        }
        if canonical
            .subscribers
            .iter()
            .any(|subscription| subscription.agent.id == candidate.id)
        {
            continue;
        }
        let reason =
            if agent_is_active(m.conn, candidate.id, m.now_at_write)? {
                let is_member: bool = m
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=?)",
                    params![canonical.card.board_id.to_string(), candidate.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
                if !is_member {
                    Some(RelationSubscriberReason::NotAMember)
                } else if canonical.subscribers.len() >= 64 {
                    Some(RelationSubscriberReason::Limit)
                } else {
                    None
                }
            } else {
                Some(RelationSubscriberReason::Inactive)
            };
        if let Some(reason) = reason {
            not_subscribed.push(NotSubscribedRelation {
                agent: candidate,
                reason,
            });
            continue;
        }
        canonical.card.subscriber_ids.push(candidate.id);
        canonical.subscribers.push(SubscriptionRef {
            agent: candidate.clone(),
            level,
        });
        subscribed.push(candidate);
    }
    if !subscribed.is_empty() {
        canonical.card.subscriber_ids.sort_unstable();
        canonical.card.subscriber_ids.dedup();
        canonical
            .subscribers
            .sort_by_key(|subscription| subscription.agent.id);
        canonical.card.subscriber_count =
            u64::try_from(canonical.card.subscriber_ids.len()).map_err(db::invalid)?;
        let before = queries::item_detail(m.conn, canonical.card.id, None)?;
        let changes = subscriber_changes(m.conn, &before, canonical)?;
        changed_without_activity(m, canonical)?;
        m.emit_with_before(
            canonical.card.board_id,
            Some(canonical.card.id),
            EventBody::ItemUpdated {
                item: canonical.card.clone(),
                fields: vec!["subscribers".into()],
                changes: Some(changes),
                dependency_recount_boards: Vec::new(),
            },
            before.clone(),
        )?;
        m.emit_with_before(
            canonical.card.board_id,
            Some(canonical.card.id),
            EventBody::SubscribersChanged {
                item: canonical.card.clone(),
                added: subscribed.clone(),
                removed: Vec::new(),
            },
            before,
        )?;
    }
    Ok((subscribed, not_subscribed))
}

#[derive(Debug, Clone, Copy)]
enum DependencyRepointAction {
    Transfer(TaskId),
    Deduplicate(TaskId),
}

#[derive(Debug, Default)]
struct DependencyRepointPlan {
    actions: Vec<DependencyRepointAction>,
    not_repointed: Vec<NotRepointed>,
}

struct AppliedDependencyRepoints {
    before: BTreeMap<TaskId, ItemDetail>,
    before_counts: BTreeMap<TaskId, (u64, u64)>,
    added_by: BTreeMap<TaskId, Vec<ItemSnapshot>>,
    removed_by: BTreeMap<TaskId, Vec<ItemSnapshot>>,
    dependents_added_by_dependency: BTreeMap<TaskId, Vec<ItemSnapshot>>,
    dependents_removed_by_dependency: BTreeMap<TaskId, Vec<ItemSnapshot>>,
    repointed: Vec<RelatedItem>,
    transfers: Vec<DependencyTransfer>,
}

fn plan_dependency_repoints(
    m: &Mutation<'_>,
    canonical: TaskId,
    dependents: &[TaskId],
) -> Result<DependencyRepointPlan> {
    let mut plan = DependencyRepointPlan::default();
    for dependent in dependents {
        let detail: ItemDetail = db::one(m.conn, "items", *dependent, "dependent task")?;
        match member_or_local_admin(m, detail.card.board_id) {
            Ok(()) => {}
            Err(StoreError::Conflict(ConflictReason::NotAMember { .. })) => {
                plan.not_repointed.push(NotRepointed {
                    item: related_item_ref(m.conn, ItemId::from(*dependent))?,
                    reason: RepointReason::NotAMember,
                });
                continue;
            }
            Err(error) => return Err(error),
        }
        let has_canonical: bool = m
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM task_deps WHERE task=? AND depends_on=?)",
                params![dependent.to_string(), canonical.to_string()],
                |row| row.get(0),
            )
            .map_err(db::error)?;
        if has_canonical {
            plan.actions
                .push(DependencyRepointAction::Deduplicate(*dependent));
        } else if dependency_would_cycle(m, *dependent, canonical)? {
            plan.not_repointed.push(NotRepointed {
                item: related_item_ref(m.conn, ItemId::from(*dependent))?,
                reason: RepointReason::Cycle,
            });
        } else {
            plan.actions
                .push(DependencyRepointAction::Transfer(*dependent));
        }
    }
    plan.not_repointed
        .sort_by_key(|item| (item.item.number, item.item.id));
    Ok(plan)
}

/// Require board membership for item mutations, while preserving local-admin access.
fn member_or_local_admin(m: &Mutation<'_>, board: BoardId) -> Result<()> {
    if matches!(&m.ctx.actor, board_core::ActorRef::LocalAdmin) {
        let _: Board = db::one(m.conn, "boards", board, "board")?;
        Ok(())
    } else {
        db::member(m.conn, m.ctx, board)
    }
}

pub(crate) fn item_member(m: &Mutation<'_>, board: BoardId) -> Result<()> {
    db::member(m.conn, m.ctx, board).map_err(|error| {
        if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
            queries::hosted_target_error(error, "item")
        } else {
            error
        }
    })
}

fn apply_dependency_repoints(
    m: &mut Mutation<'_>,
    duplicate: TaskId,
    canonical: TaskId,
    dependents: &[TaskId],
    actions: &[DependencyRepointAction],
) -> Result<AppliedDependencyRepoints> {
    let mut before = BTreeMap::new();
    let mut before_counts = BTreeMap::new();
    let mut added_by = BTreeMap::<TaskId, Vec<ItemSnapshot>>::new();
    let mut removed_by = BTreeMap::<TaskId, Vec<ItemSnapshot>>::new();
    let mut dependents_added_by_dependency = BTreeMap::<TaskId, Vec<ItemSnapshot>>::new();
    let mut dependents_removed_by_dependency = BTreeMap::<TaskId, Vec<ItemSnapshot>>::new();
    let mut repointed = Vec::new();
    let mut transfers = Vec::new();

    for dependent in dependents {
        let detail: ItemDetail = db::one(m.conn, "items", *dependent, "dependent task")?;
        before_counts.insert(*dependent, dependency_counts(m.conn, *dependent)?);
        before.insert(*dependent, detail);
    }
    let duplicate_detail: ItemDetail = db::one(m.conn, "items", duplicate, "duplicate task")?;
    let duplicate_board: Board =
        db::one(m.conn, "boards", duplicate_detail.card.board_id, "board")?;
    let canonical_detail: ItemDetail = db::one(m.conn, "items", canonical, "canonical task")?;
    let canonical_board: Board =
        db::one(m.conn, "boards", canonical_detail.card.board_id, "board")?;
    for action in actions {
        let dependent = match action {
            DependencyRepointAction::Transfer(task)
            | DependencyRepointAction::Deduplicate(task) => *task,
        };
        let dependent_detail = before.get(&dependent).ok_or_else(|| {
            StoreError::Internal("missing dependent snapshot for dependency repoint".into())
        })?;
        let duplicate_snapshot =
            dependency_snapshot(m.conn, duplicate, dependent_detail.card.board_id)?;
        let canonical_snapshot =
            dependency_snapshot(m.conn, canonical, dependent_detail.card.board_id)?;
        dependents_removed_by_dependency
            .entry(duplicate)
            .or_default()
            .push(item_snapshot_on_board(
                m.conn,
                dependent.into(),
                duplicate_board.id,
            )?);
        m.remember_blocker_boards(dependent)?;
        m.conn
            .execute(
                "DELETE FROM task_deps WHERE task=? AND depends_on=?",
                params![dependent.to_string(), duplicate.to_string()],
            )
            .map_err(db::error)?;
        removed_by
            .entry(dependent)
            .or_default()
            .push(duplicate_snapshot.clone());
        if matches!(action, DependencyRepointAction::Transfer(_)) {
            m.conn
                .execute(
                    "INSERT INTO task_deps(task,depends_on) VALUES(?,?)",
                    params![dependent.to_string(), canonical.to_string()],
                )
                .map_err(db::error)?;
            added_by
                .entry(dependent)
                .or_default()
                .push(canonical_snapshot.clone());
            dependents_added_by_dependency
                .entry(canonical)
                .or_default()
                .push(item_snapshot_on_board(
                    m.conn,
                    dependent.into(),
                    canonical_board.id,
                )?);
            let dependent_ref = related_item_ref(m.conn, ItemId::from(dependent))?;
            repointed.push(dependent_ref.clone());
            transfers.push(DependencyTransfer {
                dependent: dependent_ref,
                to: related_item_ref(m.conn, ItemId::from(canonical))?,
            });
        }
    }

    repointed.sort_by_key(|item| (item.number, item.id));
    transfers.sort_by_key(|transfer| (transfer.dependent.number, transfer.dependent.id));
    Ok(AppliedDependencyRepoints {
        before,
        before_counts,
        added_by,
        removed_by,
        dependents_added_by_dependency,
        dependents_removed_by_dependency,
        repointed,
        transfers,
    })
}

fn emit_dependency_repoint_events(
    m: &mut Mutation<'_>,
    mut applied: AppliedDependencyRepoints,
    source_boards: &[BoardId],
) -> Result<()> {
    for dependent in applied.before.keys().copied().collect::<Vec<_>>() {
        let before = applied
            .before
            .get(&dependent)
            .cloned()
            .ok_or_else(|| StoreError::Internal("missing dependent snapshot".into()))?;
        let mut item: ItemDetail = db::one(m.conn, "items", dependent, "dependent task")?;
        db::project_item_detail(m.conn, &mut item)?;
        let (dep_count, open_deps) = dependency_counts(m.conn, dependent)?;
        let (old_count, old_open) = applied.before_counts[&dependent];
        let added = applied.added_by.remove(&dependent).unwrap_or_default();
        let removed = applied.removed_by.remove(&dependent).unwrap_or_default();
        if old_count == dep_count && old_open == open_deps && added.is_empty() && removed.is_empty()
        {
            continue;
        }
        set_dependency_counts(&mut item.card, dep_count, open_deps);
        let mut fields = Vec::new();
        if old_open != open_deps {
            fields.push("open_deps".to_owned());
        }
        if old_count != dep_count {
            fields.push("dep_count".to_owned());
        }
        let changes = if added.is_empty() && removed.is_empty() {
            Vec::new()
        } else {
            fields.push("dependencies".to_owned());
            vec![ItemChange::Dependencies { added, removed }]
        };
        let dependency_recount_boards =
            save_dependency_update(m, &mut item, changes.is_empty(), source_boards)?;
        m.emit_with_before(
            item.card.board_id,
            Some(item.card.id),
            EventBody::ItemUpdated {
                item: item.card.clone(),
                fields,
                changes: Some(changes),
                dependency_recount_boards,
            },
            before,
        )?;
    }
    let dependents_added = std::mem::take(&mut applied.dependents_added_by_dependency);
    let dependents_removed = std::mem::take(&mut applied.dependents_removed_by_dependency);
    let mut dependents_changes = BTreeMap::new();
    for (dependency, added) in dependents_added {
        dependents_changes
            .entry(dependency)
            .or_insert_with(|| (Vec::new(), Vec::new()))
            .0 = added;
    }
    for (dependency, removed) in dependents_removed {
        dependents_changes
            .entry(dependency)
            .or_insert_with(|| (Vec::new(), Vec::new()))
            .1 = removed;
    }
    emit_dependents_changes(m, dependents_changes)?;
    Ok(())
}

fn mark_duplicate(
    m: &mut Mutation<'_>,
    item_id: ItemId,
    canonical_id: ItemId,
    options: MarkDuplicate,
) -> Result<MarkDuplicateResult> {
    if item_id == canonical_id {
        return Err(StoreError::Invalid("a task cannot duplicate itself".into()));
    }
    let mut duplicate: ItemDetail = db::one(m.conn, "items", item_id, "item")?;
    let mut canonical: ItemDetail = db::one(m.conn, "items", canonical_id, "item")?;
    if duplicate.card.kind != ItemKind::Task || canonical.card.kind != ItemKind::Task {
        return Err(StoreError::Invalid(
            "duplicate relations require task items".into(),
        ));
    }
    db::project_item_detail(m.conn, &mut duplicate)?;
    db::project_item_detail(m.conn, &mut canonical)?;
    duplicate.subscribers = db::item_subscribers(m.conn, item_id)?;
    canonical.subscribers = db::item_subscribers(m.conn, canonical_id)?;
    member_or_local_admin(m, duplicate.card.board_id)?;
    member_or_local_admin(m, canonical.card.board_id)?;
    precondition(&duplicate.card, options.precondition)?;
    enforce_move_policy(m, &duplicate.card, false)?;

    if let Some((chained_to, _)) = stored_duplicate_record(m.conn, canonical_id)? {
        return Err(StoreError::Conflict(ConflictReason::DuplicateChain {
            canonical: chained_to,
        }));
    }
    let old_relation = stored_duplicate_record(m.conn, item_id)?;
    let old_canonical_id = old_relation.as_ref().map(|(id, _)| *id);
    let child_duplicates = duplicate_children(m.conn, item_id)?;
    // The mark rewrites each child duplicate: a hosted caller needs a grant
    // on the board of every child.
    if let (true, Some(agent)) = (
        m.admin_grants_only && !m.ctx.actor.is_local_admin(),
        m.ctx.actor.id(),
    ) {
        let gate = crate::hosted::HostedGate::new(m.conn, agent);
        for child in &child_duplicates {
            item_member(m, gate.item_board(*child)?)?;
        }
    }
    if resulting_duplicate_count(m.conn, item_id, canonical_id)? > 64 {
        return Err(StoreError::Conflict(ConflictReason::TooManyRelations {
            limit: 64,
        }));
    }

    let mut dependency_ids = Vec::new();
    if options.repoint_deps {
        let ItemId::Task(duplicate_task) = item_id else {
            return Err(StoreError::Invalid("dependencies require tasks".into()));
        };
        dependency_ids = dependent_tasks_for(m, duplicate_task)?;
        if dependency_ids.len() > 64 {
            return Err(StoreError::Conflict(ConflictReason::TooManyRelations {
                limit: 64,
            }));
        }
    }
    let dependency_plan = if options.repoint_deps {
        let canonical_task = match canonical_id {
            ItemId::Task(task) => task,
            ItemId::Project(_) => {
                return Err(StoreError::Invalid("dependencies require tasks".into()));
            }
        };
        plan_dependency_repoints(m, canonical_task, &dependency_ids)?
    } else {
        DependencyRepointPlan::default()
    };
    if options.repoint_deps {
        let canonical_task = match canonical_id {
            ItemId::Task(task) => task,
            ItemId::Project(_) => {
                return Err(StoreError::Invalid("dependencies require tasks".into()));
            }
        };
        let transfer_count = dependency_plan
            .actions
            .iter()
            .filter(|action| matches!(action, DependencyRepointAction::Transfer(_)))
            .count();
        ensure_dependent_capacity(m, canonical_task, transfer_count)?;
    }

    let existing_role_status = db::statuses(m.conn, duplicate.card.board_id, ItemKind::Task)?
        .into_iter()
        .find(|status| status.role == Some(StatusRole::Duplicate));
    let is_already_duplicate = old_canonical_id == Some(canonical_id);
    let can_noop = is_already_duplicate
        && existing_role_status
            .as_ref()
            .is_some_and(|status| duplicate.card.status_id == status.id)
        && duplicate.card.owner.is_none()
        && duplicate.card.waiting_on.is_none()
        && child_duplicates.is_empty()
        && dependency_plan.actions.is_empty();
    if can_noop {
        return Ok(MarkDuplicateResult {
            item: duplicate.card,
            canonical: canonical.card,
            repointed: Vec::new(),
            not_repointed: dependency_plan.not_repointed,
            subscribed: Vec::new(),
            not_subscribed: Vec::new(),
        });
    }

    let duplicate_status = seed_duplicate_status(m, duplicate.card.board_id)?;
    let old_card = duplicate.card.clone();
    let old_waits = crate::waits::active_for_item(m.conn, item_id)?;
    let old_owner = duplicate.card.owner.clone();
    let old_duplicate_ref = old_canonical_id
        .map(|id| related_item_ref(m.conn, id))
        .transpose()?;
    let new_canonical_ref = related_item_ref(m.conn, canonical_id)?;

    let mut applied_dependencies = None;
    if options.repoint_deps && !dependency_ids.is_empty() {
        let duplicate_task = match item_id {
            ItemId::Task(task) => task,
            ItemId::Project(_) => {
                return Err(StoreError::Invalid("dependencies require tasks".into()));
            }
        };
        let canonical_task = match canonical_id {
            ItemId::Task(task) => task,
            ItemId::Project(_) => {
                return Err(StoreError::Invalid("dependencies require tasks".into()));
            }
        };
        applied_dependencies = Some(apply_dependency_repoints(
            m,
            duplicate_task,
            canonical_task,
            &dependency_ids,
            &dependency_plan.actions,
        )?);
    }
    let repointed = applied_dependencies
        .as_ref()
        .map_or_else(Vec::new, |applied| applied.repointed.clone());
    let transfers = applied_dependencies
        .as_ref()
        .map_or_else(Vec::new, |applied| applied.transfers.clone());
    let not_repointed = dependency_plan.not_repointed;
    let child_refs = child_duplicates
        .iter()
        .map(|child| related_item_ref(m.conn, *child))
        .collect::<Result<Vec<_>>>()?;

    for child in &child_duplicates {
        let previous_ref = related_item_ref(m.conn, item_id)?;
        let mut child_detail: ItemDetail = db::one(m.conn, "items", *child, "duplicate task")?;
        child_detail.card.duplicate_of = Some(DuplicateOf {
            id: canonical_id,
            board_id: new_canonical_ref.board_id,
            number: new_canonical_ref.number,
        });
        m.conn
            .execute(
                "UPDATE item_relations SET b=? WHERE kind='duplicates' AND a=?",
                params![canonical_id.to_string(), child.to_string()],
            )
            .map_err(db::error)?;
        changed_without_activity(m, &mut child_detail)?;
        let child_ref = related_item_ref(m.conn, *child)?;
        emit_relations_changed(
            m,
            *child,
            vec![relation_to(
                new_canonical_ref.clone(),
                RelationKind::Duplicates,
            )],
            vec![relation_to(previous_ref, RelationKind::Duplicates)],
            RelationChangeReason::Repointed,
            true,
            true,
        )?;
        emit_relations_changed(
            m,
            item_id,
            Vec::new(),
            vec![relation_to(child_ref.clone(), RelationKind::DuplicatedBy)],
            RelationChangeReason::Repointed,
            true,
            false,
        )?;
        emit_relations_changed(
            m,
            canonical_id,
            vec![relation_to(child_ref, RelationKind::DuplicatedBy)],
            Vec::new(),
            RelationChangeReason::Repointed,
            true,
            false,
        )?;
    }

    if old_canonical_id != Some(canonical_id) {
        m.conn
            .execute(
                "DELETE FROM item_relations WHERE kind='duplicates' AND a=?",
                [item_id.to_string()],
            )
            .map_err(db::error)?;
    }
    let mut transfer_record = old_relation
        .as_ref()
        .map(|(_, record)| record.repointed.clone())
        .unwrap_or_default();
    for transfer in &transfers {
        transfer_record.retain(|old| old.dependent.id != transfer.dependent.id);
        transfer_record.push(transfer.clone());
    }
    if transfer_record.len() > 64 {
        transfer_record.drain(..transfer_record.len() - 64);
    }
    let record_data = db::encode(&DuplicateTransferRecord {
        repointed: transfer_record,
    })?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    m.conn
        .execute(
            "INSERT INTO item_relations(kind,a,b,data,created_by,created_at) VALUES('duplicates',?,?,?,?,?)
             ON CONFLICT(kind,a,b) DO UPDATE SET data=excluded.data",
            params![item_id.to_string(), canonical_id.to_string(), record_data, actor.to_string(), m.ctx.now.0],
        )
        .map_err(db::error)?;

    if duplicate.card.status_id != duplicate_status.id {
        relocate(m, &mut duplicate, &duplicate_status, Position::Bottom)?;
    }
    duplicate.card.owner = None;
    duplicate.card.claimed_at = None;
    duplicate.card.owner_active_at = None;
    duplicate.card.owner_assigned_at = None;
    for wait in &old_waits {
        crate::waits::mark_ended(
            m.conn,
            wait,
            "cleared",
            m.ctx.now,
            m.ctx.actor.id(),
            None,
            board_core::WaitClearKind::Duplicate,
            None,
        )?;
    }
    crate::waits::sync_projection(m.conn, &mut duplicate)?;
    duplicate.card.duplicate_of = Some(DuplicateOf {
        id: canonical_id,
        board_id: canonical.card.board_id,
        number: canonical.card.number,
    });
    duplicate.card.subscriber_count =
        u64::try_from(duplicate.card.subscriber_ids.len()).map_err(db::invalid)?;
    let card_changed = old_card != duplicate.card;
    if card_changed {
        changed_without_activity(m, &mut duplicate)?;
    }

    if duplicate.card.parent_id.map(ItemId::from) == Some(canonical_id) {
        // Relocation updated this parent's counters after the initial canonical read.
        canonical = queries::item_detail(m.conn, canonical_id, None)?;
    }
    let (subscribed, not_subscribed) =
        copy_duplicate_subscribers(m, &duplicate, &mut canonical, old_owner.as_ref())?;

    let mut changes =
        status_changes(m.conn, old_card.status_id, duplicate.card.status_id)?.unwrap_or_default();
    if old_owner != duplicate.card.owner {
        changes.push(ItemChange::Owner {
            from: old_owner.clone(),
            to: None,
        });
    }
    if old_duplicate_ref
        .as_ref()
        .is_none_or(|old| old.id != new_canonical_ref.id)
        || !transfers.is_empty()
        || !child_refs.is_empty()
    {
        let mut removed = Vec::new();
        if let Some(old) = old_duplicate_ref
            && old.id != new_canonical_ref.id
        {
            removed.push(relation_to(old, RelationKind::Duplicates));
        }
        removed.extend(
            child_refs
                .iter()
                .cloned()
                .map(|child| relation_to(child, RelationKind::DuplicatedBy)),
        );
        let added = if is_already_duplicate {
            Vec::new()
        } else {
            vec![relation_to(
                new_canonical_ref.clone(),
                RelationKind::Duplicates,
            )]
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
        changes.push(ItemChange::WaitingOn {
            from: Some(from),
            to: None,
            comment: None,
            answers: None,
            reactivated: false,
            target_expired: false,
            clear_kind: Some(board_core::WaitClearKind::Duplicate),
            forced: false,
            reason: None,
        });
    }

    let transition = if let Some(previous_owner) = old_owner {
        EventBody::ItemReleased {
            item: duplicate.card.clone(),
            from_status: old_card.status_id,
            changes: (!changes.is_empty()).then_some(changes),
            previous_owner,
            message: options.message,
            reason: Some(HandOffReason::MarkedDuplicate),
            detail: None,
            cleared_relation: None,
        }
    } else {
        EventBody::ItemMoved {
            item: duplicate.card.clone(),
            from_status: old_card.status_id,
            changes: (!changes.is_empty()).then_some(changes),
            reason: MoveReason::MarkedDuplicate,
            message: options.message,
            cleared_relation: None,
        }
    };
    let source_boards = transition.board_scope(Some(duplicate.card.board_id));
    m.emit(duplicate.card.board_id, Some(item_id), transition)?;

    if old_canonical_id != Some(canonical_id)
        && let Some(old_canonical_id) = old_canonical_id
    {
        let duplicate_ref = related_item_ref(m.conn, item_id)?;
        emit_relations_changed(
            m,
            old_canonical_id,
            Vec::new(),
            vec![relation_to(duplicate_ref, RelationKind::DuplicatedBy)],
            RelationChangeReason::Replaced,
            true,
            false,
        )?;
    }
    if !is_already_duplicate {
        let duplicate_ref = related_item_ref(m.conn, item_id)?;
        emit_relations_changed(
            m,
            canonical_id,
            vec![relation_to(duplicate_ref, RelationKind::DuplicatedBy)],
            Vec::new(),
            RelationChangeReason::Marked,
            false,
            false,
        )?;
    }

    if let Some(applied) = applied_dependencies {
        emit_dependency_repoint_events(m, applied, &source_boards)?;
    } else if !options.repoint_deps
        && let ItemId::Task(task) = item_id
        && is_open(m.conn, old_card.status_id)?
        && !is_open(m.conn, duplicate.card.status_id)?
    {
        refresh_dependents(m, &source_boards, [(task, None)])?;
    }

    // The dependency recount above can save a newer canonical (one that
    // depends on the duplicate) than the copy held here, so the result
    // carries the committed cards.
    let committed_card = |id: ItemId| -> Result<ItemCard> {
        let mut detail: ItemDetail = db::one(m.conn, "items", id, "item")?;
        db::project_item_detail(m.conn, &mut detail)?;
        Ok(detail.card)
    };
    Ok(MarkDuplicateResult {
        item: committed_card(item_id)?,
        canonical: committed_card(canonical_id)?,
        repointed,
        not_repointed,
        subscribed,
        not_subscribed,
    })
}

fn label_snapshot(conn: &rusqlite::Connection, id: LabelId) -> Result<LabelSnapshot> {
    let label: Label = db::one(conn, "labels", id, "label")?;
    Ok(LabelSnapshot {
        id,
        name: label.name,
        color: label.color,
    })
}

fn relation_snapshot(
    conn: &rusqlite::Connection,
    id: Option<ItemId>,
) -> Result<Option<ItemSnapshot>> {
    id.map(|id| item_snapshot(conn, id)).transpose()
}

pub(crate) fn subscriber_changes(
    conn: &rusqlite::Connection,
    before: &ItemDetail,
    after: &ItemDetail,
) -> Result<Vec<ItemChange>> {
    let mut prior = before.subscribers.clone();
    if prior.is_empty() && !before.card.subscriber_ids.is_empty() {
        prior = db::item_subscribers(conn, before.card.id)?;
    }
    let prior_by_id = prior
        .iter()
        .map(|subscription| (subscription.agent.id, subscription))
        .collect::<std::collections::BTreeMap<_, _>>();
    let explicit_after = after
        .subscribers
        .iter()
        .map(|subscription| (subscription.agent.id, subscription))
        .collect::<std::collections::BTreeMap<_, _>>();
    let after_by_id = after
        .card
        .subscriber_ids
        .iter()
        .map(|id| {
            let prior = prior_by_id.get(id).copied();
            let explicit = explicit_after.get(id).copied();
            let agent = explicit
                .map(|subscription| subscription.agent.clone())
                .or_else(|| prior.map(|subscription| subscription.agent.clone()));
            let level = explicit
                .map(|subscription| subscription.level)
                .or_else(|| prior.map(|subscription| subscription.level))
                .unwrap_or_default();
            Ok((
                *id,
                board_core::SubscriptionRef {
                    agent: match agent {
                        Some(agent) => agent,
                        None => agent_refs(conn, &[*id])?
                            .into_iter()
                            .next()
                            .ok_or_else(|| {
                                StoreError::Internal("subscriber agent disappeared".into())
                            })?,
                    },
                    level,
                },
            ))
        })
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    let old_ids = prior_by_id
        .keys()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    let new_ids = after_by_id
        .keys()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    let added = new_ids.difference(&old_ids).copied().collect::<Vec<_>>();
    let removed = old_ids.difference(&new_ids).copied().collect::<Vec<_>>();
    let mut changes = Vec::new();
    if !added.is_empty() || !removed.is_empty() {
        changes.push(ItemChange::Subscribers {
            added: added
                .iter()
                .map(|id| after_by_id[id].agent.clone())
                .collect(),
            removed: removed
                .iter()
                .map(|id| prior_by_id[id].agent.clone())
                .collect(),
        });
    }
    for id in old_ids.union(&new_ids) {
        let from = prior_by_id.get(id).map(|subscription| subscription.level);
        let to = after_by_id.get(id).map(|subscription| subscription.level);
        if from != to {
            let agent = after_by_id
                .get(id)
                .map(|subscription| subscription.agent.clone())
                .or_else(|| {
                    prior_by_id
                        .get(id)
                        .map(|subscription| subscription.agent.clone())
                })
                .ok_or_else(|| StoreError::Internal("subscriber agent disappeared".into()))?;
            changes.push(ItemChange::SubscriptionLevel { agent, from, to });
        }
    }
    Ok(changes)
}

pub(crate) fn subscriber_event_changes(changes: &[ItemChange]) -> (Vec<AgentRef>, Vec<AgentRef>) {
    changes
        .iter()
        .find_map(|change| match change {
            ItemChange::Subscribers { added, removed } => Some((added.clone(), removed.clone())),
            _ => None,
        })
        .unwrap_or_default()
}

/// Captures display snapshots while the transaction still has both item
/// states and referenced rows available. The event stores no description text.
fn item_changes(
    conn: &rusqlite::Connection,
    before: &ItemDetail,
    after: &ItemDetail,
    description_revision: Option<u64>,
) -> Result<Vec<ItemChange>> {
    let mut changes = Vec::new();
    if before.card.priority != after.card.priority {
        changes.push(ItemChange::Priority {
            from: before.card.priority,
            to: after.card.priority,
        });
    }
    if before.card.estimate != after.card.estimate {
        changes.push(ItemChange::Estimate {
            from: before.card.estimate,
            to: after.card.estimate,
        });
    }
    if before.card.due != after.card.due {
        changes.push(ItemChange::Due {
            from: before.card.due,
            to: after.card.due,
        });
    }
    if before.card.status_id != after.card.status_id {
        changes.push(ItemChange::Status {
            from: status_snapshot(conn, before.card.status_id)?,
            to: status_snapshot(conn, after.card.status_id)?,
        });
    }
    if before.card.owner != after.card.owner {
        changes.push(ItemChange::Owner {
            from: before.card.owner.clone(),
            to: after.card.owner.clone(),
        });
    }
    if before.card.project_id != after.card.project_id {
        changes.push(ItemChange::ProjectId {
            from: relation_snapshot(conn, before.card.project_id.map(ItemId::from))?,
            to: relation_snapshot(conn, after.card.project_id.map(ItemId::from))?,
        });
    }
    if before.card.parent_id != after.card.parent_id {
        changes.push(ItemChange::ParentId {
            from: relation_snapshot(conn, before.card.parent_id.map(ItemId::from))?,
            to: relation_snapshot(conn, after.card.parent_id.map(ItemId::from))?,
        });
    }
    if before.card.title != after.card.title {
        changes.push(ItemChange::Title {
            from: before.card.title.as_str().to_owned(),
            to: after.card.title.as_str().to_owned(),
        });
    }
    if let Some(revision) = description_revision {
        changes.push(ItemChange::Description { revision });
    }

    let added_labels = after
        .card
        .labels
        .iter()
        .filter(|id| !before.card.labels.contains(id))
        .copied()
        .map(|id| label_snapshot(conn, id))
        .collect::<Result<Vec<_>>>()?;
    let removed_labels = before
        .card
        .labels
        .iter()
        .filter(|id| !after.card.labels.contains(id))
        .copied()
        .map(|id| label_snapshot(conn, id))
        .collect::<Result<Vec<_>>>()?;
    if !added_labels.is_empty() || !removed_labels.is_empty() {
        changes.push(ItemChange::Labels {
            added: added_labels,
            removed: removed_labels,
        });
    }

    let added_prs = after
        .card
        .pull_requests
        .iter()
        .filter(|reference| !before.card.pull_requests.contains(reference))
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let removed_prs = before
        .card
        .pull_requests
        .iter()
        .filter(|reference| !after.card.pull_requests.contains(reference))
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if !added_prs.is_empty() || !removed_prs.is_empty() {
        changes.push(ItemChange::PullRequests {
            added: added_prs,
            removed: removed_prs,
        });
    }

    let link_key =
        |link: &board_core::Link| format!("{}={}", link.kind.as_str(), link.target.as_str());
    let before_links = before.links.iter().map(link_key).collect::<Vec<_>>();
    let after_links = after.links.iter().map(link_key).collect::<Vec<_>>();
    let added_links = after_links
        .iter()
        .filter(|link| !before_links.contains(link))
        .cloned()
        .collect::<Vec<_>>();
    let removed_links = before_links
        .iter()
        .filter(|link| !after_links.contains(link))
        .cloned()
        .collect::<Vec<_>>();
    if !added_links.is_empty() || !removed_links.is_empty() {
        changes.push(ItemChange::Links {
            added: added_links,
            removed: removed_links,
        });
    }
    changes.extend(subscriber_changes(conn, before, after)?);
    let set = after
        .card
        .fields
        .iter()
        .filter(|&(key, value)| before.card.fields.get(key) != Some(value))
        .map(|(key, value)| {
            (
                key.clone(),
                board_core::FieldValueChange {
                    from: before.card.fields.get(key).cloned(),
                    to: value.clone(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let unset = before
        .card
        .fields
        .iter()
        .filter(|(key, _)| !after.card.fields.contains_key(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    if !set.is_empty() || !unset.is_empty() {
        changes.push(ItemChange::Fields { set, unset });
    }
    Ok(changes)
}

fn save_description_revision(
    m: &mut Mutation<'_>,
    item: ItemId,
    text: &Description,
    author: Option<AgentId>,
    at: Timestamp,
) -> Result<u64> {
    let conn = m.conn;
    let current: u64 = conn
        .query_row(
            "SELECT COALESCE(MAX(revision),0) FROM item_description_revisions WHERE item=?",
            [item.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    let revision = current
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("description revision overflow".into()))?;
    conn.execute(
        "INSERT INTO item_description_revisions(item,revision,text,author,at) VALUES(?,?,?,?,?)",
        params![
            item.to_string(),
            db::integer(revision)?,
            text.as_str(),
            author.map(|id| id.to_string()),
            at.0
        ],
    )
    .map_err(db::error)?;
    conn.execute(
        "DELETE FROM item_description_revisions WHERE item=? AND revision NOT IN (SELECT revision FROM item_description_revisions WHERE item=? ORDER BY revision DESC LIMIT 20)",
        params![item.to_string(), item.to_string()],
    )
    .map_err(db::error)?;
    m.truncate_wal_deferred |= conn.changes() > 0;
    Ok(revision)
}

fn board_with_statuses(conn: &rusqlite::Connection, board: BoardId) -> Result<BoardWithStatuses> {
    Ok(BoardWithStatuses {
        board: db::one(conn, "boards", board, "board")?,
        task_statuses: db::statuses(conn, board, ItemKind::Task)?,
        project_statuses: db::statuses(conn, board, ItemKind::Project)?,
        aliases: db::board_aliases(conn, board)?,
    })
}
fn require_hosted_enrollment_admin(m: &Mutation<'_>) -> Result<()> {
    if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
        return Err(StoreError::Forbidden(
            board_store::ForbiddenReason::MembershipGrantRequired,
        ));
    }
    Ok(())
}

fn join(m: &mut Mutation<'_>, board: BoardId, agent: AgentId, auto: bool) -> Result<()> {
    if !auto {
        require_hosted_enrollment_admin(m)?;
    }
    let identity = db::active_agent(m.conn, agent)?;
    let _: Board = db::one(m.conn, "boards", board, "board")?;
    if db::is_board_member(m.conn, board, agent)? {
        return Ok(());
    }
    if auto && m.admin_grants_only {
        m.require_admin(board)?;
    }
    let count: u64 = m
        .conn
        .query_row(
            "SELECT count(*) FROM board_members WHERE board_id=?",
            [board.to_string()],
            |r| db::unsigned(r, 0),
        )
        .map_err(db::error)?;
    if count >= 1000 {
        return Err(StoreError::Invalid("at most 1000 members per board".into()));
    }
    m.conn
        .execute(
            "INSERT INTO board_members(board_id,agent_id,joined_at,role) VALUES(?,?,?,'member')",
            params![board.to_string(), agent.to_string(), m.ctx.now.0],
        )
        .map_err(db::error)?;
    m.emit(
        board,
        None,
        EventBody::MemberJoined {
            board_id: board,
            agent: identity,
            auto,
            admin: false,
            role: None,
        },
    )
}

fn member_role(
    m: &Mutation<'_>,
    board: BoardId,
    agent: AgentId,
) -> Result<board_core::BoardMember> {
    let row: Option<(String, i64, String)> = m
        .conn
        .query_row(
            "SELECT a.data,m.joined_at,m.role FROM board_members m JOIN agents a ON a.id=m.agent_id WHERE m.board_id=? AND m.agent_id=?",
            params![board.to_string(), agent.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db::error)?;
    let (data, joined_at, role) = row.ok_or(StoreError::NotFound { what: "member" })?;
    let agent: board_core::Agent = db::decode(&data)?;
    Ok(board_core::BoardMember {
        agent: AgentRef::from(&agent),
        parent: agent.parent,
        joined_at: Timestamp(joined_at),
        role: role_from_db(&role),
        delivery: None,
    })
}

pub(crate) fn role_from_db(role: &str) -> BoardRole {
    match role {
        "admin" => BoardRole::Admin,
        "member" => BoardRole::Member,
        _ => BoardRole::Unknown,
    }
}

fn active_admin_count(conn: &rusqlite::Connection, board: BoardId, now: Timestamp) -> Result<u64> {
    conn.query_row(
        "SELECT COUNT(*) FROM board_members m JOIN agents a ON a.id=m.agent_id WHERE m.board_id=? AND m.role='admin' AND a.state='active' AND (a.expires_at IS NULL OR a.expires_at>?)",
        params![board.to_string(), now.0],
        |row| db::unsigned(row, 0),
    )
    .map_err(db::error)
}

fn guard_last_admin_change(
    m: &Mutation<'_>,
    board: BoardId,
    agent: AgentId,
    current_role: BoardRole,
) -> Result<()> {
    if current_role != BoardRole::Admin {
        return Ok(());
    }
    // An expired admin that the sweep has not disabled still holds the role:
    // the sweep finds the board through it and hands the role to an active
    // member.
    let target_holds_role: bool = m
        .conn
        .query_row(
            "SELECT state='active' FROM agents WHERE id=?",
            params![agent.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    let other_admins = active_admin_count(m.conn, board, m.now_at_write)?
        .saturating_sub(u64::from(agent_is_active(m.conn, agent, m.now_at_write)?));
    if target_holds_role && other_admins == 0 {
        return Err(StoreError::Conflict(ConflictReason::LastAdmin { board }));
    }
    Ok(())
}

fn remove_membership(
    m: &mut Mutation<'_>,
    board: BoardId,
    agent: AgentRef,
    admin: bool,
    released: bool,
) -> Result<()> {
    if m.conn
        .execute(
            "DELETE FROM board_members WHERE board_id=? AND agent_id=?",
            params![board.to_string(), agent.id.to_string()],
        )
        .map_err(db::error)?
        > 0
    {
        m.emit(
            board,
            None,
            EventBody::MemberLeft {
                board_id: board,
                agent,
                auto: false,
                admin,
                released,
            },
        )?;
    }
    Ok(())
}

fn change_member_role(
    m: &mut Mutation<'_>,
    board: BoardId,
    agent: AgentId,
    role: BoardRole,
    auto: bool,
) -> Result<board_core::BoardMember> {
    let mut member = member_role(m, board, agent)?;
    let previous_role = member.role;
    if previous_role == role {
        return Ok(member);
    }
    m.conn
        .execute(
            "UPDATE board_members SET role=? WHERE board_id=? AND agent_id=?",
            params![db::enum_text(&role)?, board.to_string(), agent.to_string()],
        )
        .map_err(db::error)?;
    member.role = role;
    m.emit(
        board,
        None,
        EventBody::MemberRoleChanged {
            board_id: board,
            agent: member.agent.clone(),
            role,
            previous_role,
            auto,
        },
    )?;
    Ok(member)
}

fn promote_admins_after_disable(m: &mut Mutation<'_>, disabled: AgentId) -> Result<()> {
    let boards = {
        let mut statement = m
            .conn
            .prepare("SELECT board_id FROM board_members WHERE agent_id=? AND role='admin' ORDER BY board_id")
            .map_err(db::error)?;
        let rows = statement
            .query_map([disabled.to_string()], |row| row.get::<_, String>(0))
            .map_err(db::error)?;
        rows.map(|row| {
            row.map_err(db::error)?
                .parse::<BoardId>()
                .map_err(db::invalid)
        })
        .collect::<Result<Vec<_>>>()?
    };
    for board in boards {
        if active_admin_count(m.conn, board, m.now_at_write)? != 0 {
            continue;
        }
        let successor: Option<String> = m
            .conn
            .query_row(
                "SELECT m.agent_id FROM board_members m JOIN agents a ON a.id=m.agent_id WHERE m.board_id=? AND a.state='active' AND (a.expires_at IS NULL OR a.expires_at>?) ORDER BY m.joined_at,m.agent_id LIMIT 1",
                params![board.to_string(), m.now_at_write.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?;
        if let Some(successor) = successor {
            let successor = successor.parse::<AgentId>().map_err(db::invalid)?;
            change_member_role(m, board, successor, BoardRole::Admin, true)?;
        }
    }
    Ok(())
}

/// Applies the board's owner move policy at the write-transaction boundary.
fn enforce_move_policy(
    m: &mut Mutation<'_>,
    item: &ItemCard,
    allow_unowned_claim: bool,
) -> Result<()> {
    let board: Board = db::one(m.conn, "boards", item.board_id, "board")?;
    if board.move_policy != MovePolicy::Owner {
        return Ok(());
    }
    if allow_unowned_claim && item.owner.is_none() {
        return Ok(());
    }
    if m.ctx.actor.is_local_admin()
        || item
            .owner
            .as_ref()
            .is_some_and(|owner| Some(owner.id) == m.ctx.actor.id())
    {
        return Ok(());
    }
    if m.uses_board_admin(item.board_id)? {
        Ok(())
    } else {
        Err(StoreError::Conflict(ConflictReason::OwnerOnly {
            owner: item.owner.clone(),
        }))
    }
}

fn project_check(m: &Mutation<'_>, board: BoardId, project: Option<ProjectId>) -> Result<()> {
    if let Some(id) = project {
        let item: ItemDetail = db::one(m.conn, "items", id, "project")?;
        if item.card.board_id != board || item.card.kind != ItemKind::Project {
            return Err(StoreError::Invalid(
                "project must be a project item on the same board".into(),
            ));
        }
    }
    Ok(())
}
fn project_counter(m: &mut Mutation<'_>, project: ProjectId, tasks: i64, open: i64) -> Result<()> {
    if tasks == 0 && open == 0 {
        return Ok(());
    }
    let mut item: ItemDetail = db::one(m.conn, "items", project, "project")?;
    item.card.task_count = Some(
        item.card
            .task_count
            .unwrap_or(0)
            .checked_add_signed(tasks)
            .ok_or_else(|| StoreError::Internal("invalid task count".into()))?,
    );
    item.card.open_task_count = Some(
        item.card
            .open_task_count
            .unwrap_or(0)
            .checked_add_signed(open)
            .ok_or_else(|| StoreError::Internal("invalid open task count".into()))?,
    );
    db::save_item(m.conn, &item, None)?;
    m.emit(
        item.card.board_id,
        Some(item.card.id),
        EventBody::ItemCounters {
            item_id: item.card.id,
            comment_count: item.card.comment_count,
            child_count: None,
            open_child_count: None,
            task_count: item.card.task_count,
            open_task_count: item.card.open_task_count,
        },
    )
}

fn board_has_member(conn: &rusqlite::Connection, board: BoardId, agent: AgentId) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=?)",
        params![board.to_string(), agent.to_string()],
        |row| row.get(0),
    )
    .map_err(db::error)
}

fn board_move_status(
    m: &mut Mutation<'_>,
    board: BoardId,
    source: &Status,
    explicit: Option<StatusRef>,
    item: &ItemCard,
) -> Result<Status> {
    if source.role == Some(StatusRole::Duplicate) && item.duplicate_of.is_some() {
        return match explicit {
            Some(_) => Err(StoreError::Invalid(
                "a duplicate task keeps its Duplicate status when it moves; move it out of Duplicate first"
                    .into(),
            )),
            None => seed_duplicate_status(m, board),
        };
    }
    let statuses = db::statuses(m.conn, board, ItemKind::Task)?;
    let explicit = explicit
        .map(|reference| {
            statuses
                .iter()
                .find(|candidate| match &reference {
                    StatusRef::Id(id) => candidate.id == *id,
                    StatusRef::Name(name) => {
                        candidate.name.as_str().eq_ignore_ascii_case(name.as_str())
                    }
                })
                .cloned()
                .ok_or_else(|| StoreError::Invalid("status must belong to the target board".into()))
        })
        .transpose()?;
    if let Some(status) = &explicit {
        guard_duplicate_entry(m, item, source.id, status)?;
    }
    if let Some(status) = explicit {
        return Ok(status);
    }
    statuses
        .into_iter()
        .find(|status| {
            status.category == source.category && status.role != Some(StatusRole::Duplicate)
        })
        .ok_or(StoreError::Conflict(ConflictReason::NoStatusInCategory {
            category: source.category,
        }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "this transaction helper mirrors the store move contract"
)]
fn move_item_board(
    m: &mut Mutation<'_>,
    id: ItemId,
    target_board: BoardId,
    requested_status: Option<StatusRef>,
    target_project: Option<ProjectId>,
    message: Option<StatusMessage>,
    pre: Precondition,
    attachment_quota_bytes: u64,
) -> Result<ItemBoardMoved> {
    let mut detail: ItemDetail = db::one(m.conn, "items", id, "item")?;
    if detail.card.kind != ItemKind::Task {
        return Err(StoreError::Invalid(
            "only tasks can move between boards".into(),
        ));
    }
    let target: Board = db::one(m.conn, "boards", target_board, "board")?;
    if target_board == detail.card.board_id {
        return Err(StoreError::Invalid(
            "task is already on the target board".into(),
        ));
    }
    let source: Board = db::one(m.conn, "boards", detail.card.board_id, "board")?;
    let actor = m.ctx.actor.id();
    if !m.ctx.actor.is_local_admin() {
        db::member(m.conn, m.ctx, source.id)?;
        let target_member = match actor {
            Some(agent) => board_has_member(m.conn, target_board, agent)?,
            None => false,
        };
        if !target_member {
            return Err(StoreError::Conflict(ConflictReason::NotAMember {
                board: target_board,
            }));
        }
        let creator_or_owner = actor.is_some_and(|agent| {
            detail.card.created_by.id == agent
                || detail
                    .card
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.id == agent)
        });
        if !creator_or_owner && !m.uses_board_admin(source.id)? {
            return Err(StoreError::Forbidden(ForbiddenReason::MoveBoardSource {
                source_slug: source.slug.to_string(),
            }));
        }
    }
    db::project_item_detail(m.conn, &mut detail)?;
    precondition(&detail.card, pre)?;
    let child_count: u64 = m
        .conn
        .query_row(
            "SELECT count(*) FROM items WHERE parent_id=?",
            [id.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if child_count > 0 {
        return Err(StoreError::Conflict(ConflictReason::HasChildren {
            count: child_count,
        }));
    }
    for wait in crate::waits::active_for_item(m.conn, id)? {
        if let Some(questions) = wait.data.questions {
            for question in questions {
                if let Some(ctx) = question.context
                    && let Ok(att_id) = ctx.parse::<AttachmentId>()
                {
                    let count: u64 = m
                        .conn
                        .query_row(
                            "SELECT count(*) FROM attachments \
                             WHERE id=?1 AND item_id<>?2",
                            [att_id.to_string(), id.to_string()],
                            |row| db::unsigned(row, 0),
                        )
                        .map_err(db::error)?;
                    if count > 0 {
                        return Err(StoreError::Conflict(ConflictReason::WaitContextOtherItem));
                    }
                }
            }
        }
    }

    project_check(m, target_board, target_project)?;
    let source_status: Status = db::one(m.conn, "statuses", detail.card.status_id, "status")?;
    let status = board_move_status(
        m,
        target_board,
        &source_status,
        requested_status,
        &detail.card,
    )?;
    let before = detail.clone();
    let from_position = ItemBoardPosition {
        board_id: source.id,
        slug: source.slug.clone(),
        number: detail.card.number,
    };

    if let Some(key) = detail.card.key.as_ref() {
        let existing: Option<String> = m
            .conn
            .query_row(
                "SELECT COALESCE(\
                 (SELECT id FROM items WHERE board_id=?1 AND key=?2 AND id<>?3),\
                 (SELECT item_id FROM item_key_aliases WHERE board_id=?1 AND key=?2 AND item_id<>?3))",
                params![target_board.to_string(), key.as_str(), id.to_string()],
                |row| row.get(0),
            )
            .map_err(db::error)?;
        if let Some(existing) = existing {
            return Err(StoreError::Conflict(ConflictReason::KeyExists {
                item: existing.parse().map_err(db::invalid)?,
            }));
        }

        let source_alias: Option<String> = m
            .conn
            .query_row(
                "SELECT item_id FROM item_key_aliases WHERE board_id=? AND key=?",
                params![source.id.to_string(), key.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?;
        if let Some(source_alias) = source_alias
            && source_alias != id.to_string()
        {
            return Err(StoreError::Conflict(ConflictReason::KeyExists {
                item: source_alias.parse().map_err(db::invalid)?,
            }));
        }
    }

    let attachment_bytes: u64 = m
        .conn
        .query_row(
            "SELECT COALESCE(SUM(size),0) FROM attachments WHERE item_id=?",
            [id.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    let target_used: u64 = m
        .conn
        .query_row(
            "SELECT attachment_bytes FROM boards WHERE id=?",
            [target_board.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if target_used > attachment_quota_bytes
        || attachment_bytes > attachment_quota_bytes.saturating_sub(target_used)
    {
        return Err(StoreError::Conflict(ConflictReason::QuotaExceeded {
            used: target_used,
            limit: attachment_quota_bytes,
        }));
    }

    let mut joined = Vec::new();
    let mut people = BTreeSet::new();
    people.extend(detail.card.subscriber_ids.iter().copied());
    if let Some(owner) = detail.card.owner.as_ref() {
        people.insert(owner.id);
    }
    if let Some(waiting_on) = detail.card.waiting_on.as_ref() {
        people.insert(waiting_on.id);
    }
    for wait in crate::waits::active_for_item(m.conn, id)? {
        people.insert(wait.agent_id);
    }
    for agent_id in people {
        if board_has_member(m.conn, target_board, agent_id)? {
            continue;
        }
        let agent: board_core::Agent = db::one(m.conn, "agents", agent_id, "agent")?;
        if agent.state != board_core::AgentState::Active
            || agent
                .expires_at
                .is_some_and(|expires| expires <= m.now_at_write)
        {
            continue;
        }
        let reference = db::active_agent(m.conn, agent_id)?;
        join(m, target_board, agent_id, true)?;
        joined.push(reference);
    }

    if let ItemId::Task(task) = id {
        m.remember_dependent_boards(task)?;
    }
    let new_number: u64 = m
        .conn
        .query_row(
            "UPDATE boards SET next_number=next_number+1 WHERE id=? RETURNING next_number-1",
            [target_board.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    m.conn
        .execute(
            "INSERT INTO item_aliases(board_id,number,item_id) VALUES(?,?,?)",
            params![
                source.id.to_string(),
                db::integer(detail.card.number)?,
                id.to_string()
            ],
        )
        .map_err(db::error)?;
    if let Some(key) = detail.card.key.as_ref() {
        m.conn
            .execute(
                "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?,?,?) ON CONFLICT(board_id,key) DO NOTHING",
                params![source.id.to_string(), key.as_str(), id.to_string()],
            )
            .map_err(|cause| {
                if db::raised_item_key_exists(&cause) {
                    db::item_key_alias_conflict(m.conn, source.id, key, id, cause)
                } else {
                    db::error(cause)
                }
            })?;
    }
    m.conn
        .execute(
            "UPDATE items SET board_id=?,number=?,key=? WHERE id=?",
            params![
                target_board.to_string(),
                db::integer(new_number)?,
                detail.card.key.as_ref().map(board_core::ItemKey::as_str),
                id.to_string()
            ],
        )
        .map_err(|cause| {
            if db::raised_item_key_exists(&cause) {
                if let Some(key) = detail.card.key.as_ref() {
                    db::item_key_alias_conflict(m.conn, target_board, key, id, cause)
                } else {
                    db::error(cause)
                }
            } else {
                db::error(cause)
            }
        })?;

    m.conn
        .execute(
            "UPDATE item_waits SET board_id=?1,item_number=?2 WHERE item_id=?3 AND state='active'",
            params![
                target_board.to_string(),
                db::integer(new_number)?,
                id.to_string()
            ],
        )
        .map_err(db::error)?;

    let original_labels = detail.card.labels.clone();
    let target_labels: Vec<Label> = db::rows(
        m.conn,
        "SELECT data FROM labels WHERE board_id=? ORDER BY name_fold,id",
        vec![target_board.to_string().into()],
    )?;
    let mut mapped_labels = BTreeMap::new();
    for label_id in &original_labels {
        let original: Label = db::one(m.conn, "labels", *label_id, "label")?;
        if let Some(matching) = target_labels.iter().find(|label| {
            label.applies_to.accepts(ItemKind::Task) && label.name.fold() == original.name.fold()
        }) {
            mapped_labels.insert(matching.id, *label_id);
        }
    }
    let mut mapped_ids = Vec::new();
    let mut kept_source_labels = BTreeSet::new();
    let mut mapped_groups = BTreeSet::new();
    for target_label in &target_labels {
        if let Some(source_label) = mapped_labels.get(&target_label.id)
            && target_label
                .group
                .is_none_or(|group| mapped_groups.insert(group))
        {
            mapped_ids.push(target_label.id);
            kept_source_labels.insert(*source_label);
        }
    }
    mapped_ids.sort_unstable();
    let dropped_labels = original_labels
        .iter()
        .filter(|label| !kept_source_labels.contains(label))
        .map(|label| label_snapshot(m.conn, *label))
        .collect::<Result<Vec<_>>>()?;
    let mapped_labels = mapped_ids;

    let old_project = detail.card.project_id;
    let old_parent = detail.card.parent_id;
    let old_open = is_open(m.conn, detail.card.status_id)?;
    let new_open = status.category != StatusCategory::Done;
    let new_project = target_project;
    let cleared = ClearedItemAssociations {
        project: old_project
            .map(|project| item_snapshot_on_board(m.conn, project.into(), source.id))
            .transpose()?,
        parent: old_parent
            .map(|parent| item_snapshot_on_board(m.conn, parent.into(), source.id))
            .transpose()?,
    };
    let old_project_on_target = old_project
        .map(|project| item_snapshot_on_board(m.conn, project.into(), target_board))
        .transpose()?;
    let target_project_on_source = new_project
        .map(|project| item_snapshot_on_board(m.conn, project.into(), source.id))
        .transpose()?;
    let target_project_on_target = new_project
        .map(|project| item_snapshot_on_board(m.conn, project.into(), target_board))
        .transpose()?;
    let old_parent_on_target = old_parent
        .map(|parent| item_snapshot_on_board(m.conn, parent.into(), target_board))
        .transpose()?;
    if let Some(project) = old_project {
        project_counter(m, project, -1, -i64::from(old_open))?;
    }
    if let Some(project) = new_project {
        project_counter(m, project, 1, i64::from(new_open))?;
    }
    if let Some(parent) = old_parent {
        m.counter(parent, -1, -i64::from(old_open))?;
    }
    if attachment_bytes > 0 {
        let source_changed = m
            .conn
            .execute(
                "UPDATE boards SET attachment_bytes=attachment_bytes-? WHERE id=? AND attachment_bytes>=?",
                params![db::integer(attachment_bytes)?, source.id.to_string(), db::integer(attachment_bytes)?],
            )
            .map_err(db::error)?;
        if source_changed != 1 {
            return Err(StoreError::Internal(
                "source attachment quota counter underflow".into(),
            ));
        }
        m.conn
            .execute(
                "UPDATE boards SET attachment_bytes=attachment_bytes+? WHERE id=?",
                params![db::integer(attachment_bytes)?, target_board.to_string()],
            )
            .map_err(db::error)?;
    }
    m.conn
        .execute(
            "UPDATE attachments SET board_id=? WHERE item_id=?",
            params![target_board.to_string(), id.to_string()],
        )
        .map_err(db::error)?;

    detail.card.board_id = target_board;
    detail.card.number = new_number;
    detail.card.status_id = status.id;
    detail.card.project_id = new_project;
    detail.card.parent_id = None;
    detail.card.labels.clone_from(&mapped_labels);
    // An estimate the target board's scale accepts moves with the task; any
    // other is cleared here, and the move's changes record it.
    if let Some(estimate) = detail.card.estimate
        && !db::estimate_scale(m.conn, target_board)?.accepts(estimate)
    {
        detail.card.estimate = None;
    }
    detail.card.rank = rank(
        m,
        target_board,
        status.id,
        Position::Bottom,
        Some(&before.card),
    )?;
    detail.card.status_changed_at = m.ctx.now;
    detail.card.completed_at = match (source_status.category, status.category) {
        (StatusCategory::Done, StatusCategory::Done) => before.card.completed_at,
        (_, StatusCategory::Done) => Some(m.ctx.now),
        (_, _) => None,
    };
    // A task that leaves the done category loses its duplicate relation.
    let unlinked = if !old_open && new_open {
        detail.card.owner_assigned_at = detail.card.owner.as_ref().map(|_| m.ctx.now);
        clear_duplicate_relation(m, &mut detail, RelationChangeReason::Reopened)?
    } else {
        None
    };
    let cleared_milestone = milestones::clear_task_milestone(m.conn, id)?;
    changed(m, &mut detail)?;
    if let ItemId::Task(task) = id
        && old_open != new_open
    {
        refresh_dependents(m, &[source.id, target_board], [(task, unlinked.as_ref())])?;
    }

    let to_position = ItemBoardPosition {
        board_id: target_board,
        slug: target.slug.clone(),
        number: new_number,
    };
    let mut departure_changes = vec![ItemChange::Board {
        from: from_position.clone(),
        to: to_position.clone(),
    }];
    let mut arrival_changes = departure_changes.clone();
    if before.card.status_id != detail.card.status_id {
        let change = ItemChange::Status {
            from: status_snapshot(m.conn, before.card.status_id)?,
            to: status_snapshot(m.conn, detail.card.status_id)?,
        };
        departure_changes.push(change.clone());
        arrival_changes.push(change);
    }
    if before.card.project_id != detail.card.project_id {
        departure_changes.push(ItemChange::ProjectId {
            from: cleared.project.clone(),
            to: target_project_on_source,
        });
        arrival_changes.push(ItemChange::ProjectId {
            from: old_project_on_target,
            to: target_project_on_target,
        });
    }
    if let Some(from) = cleared_milestone {
        let change = ItemChange::MilestoneId {
            from: Some(from),
            to: None,
        };
        departure_changes.push(change.clone());
        arrival_changes.push(change);
    }
    if before.card.parent_id.is_some() {
        departure_changes.push(ItemChange::ParentId {
            from: cleared.parent.clone(),
            to: None,
        });
        arrival_changes.push(ItemChange::ParentId {
            from: old_parent_on_target,
            to: None,
        });
    }
    if before.card.estimate != detail.card.estimate {
        let change = ItemChange::Estimate {
            from: before.card.estimate,
            to: detail.card.estimate,
        };
        departure_changes.push(change.clone());
        arrival_changes.push(change);
    }
    if !mapped_labels.is_empty() || !original_labels.is_empty() {
        let change = ItemChange::Labels {
            added: mapped_labels
                .iter()
                .map(|label| label_snapshot(m.conn, *label))
                .collect::<Result<Vec<_>>>()?,
            removed: original_labels
                .iter()
                .map(|label| label_snapshot(m.conn, *label))
                .collect::<Result<Vec<_>>>()?,
        };
        departure_changes.push(change.clone());
        arrival_changes.push(change);
    }
    append_transition_changes(&mut departure_changes, unlinked.as_ref());
    append_transition_changes(&mut arrival_changes, unlinked.as_ref());
    m.emit_with_project(
        source.id,
        Some(id),
        EventBody::ItemBoardChanged {
            item: detail.card.clone(),
            departure: true,
            from: from_position.clone(),
            to: to_position.clone(),
            message: message.clone(),
            changes: departure_changes,
        },
        before.card.project_id,
    )?;
    m.emit_with_before(
        target_board,
        Some(id),
        EventBody::ItemBoardChanged {
            item: detail.card.clone(),
            departure: false,
            from: from_position.clone(),
            to: to_position,
            message,
            changes: arrival_changes,
        },
        before,
    )?;

    let duplicate_ids = {
        let mut statement = m
            .conn
            .prepare("SELECT a FROM item_relations WHERE kind='duplicates' AND b=? ORDER BY a")
            .map_err(db::error)?;
        let rows = statement
            .query_map([id.to_string()], |row| row.get::<_, String>(0))
            .map_err(db::error)?;
        rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
            .collect::<Result<Vec<ItemId>>>()?
    };
    for duplicate_id in duplicate_ids {
        let mut duplicate: ItemDetail = db::one(m.conn, "items", duplicate_id, "duplicate task")?;
        let duplicate_of = DuplicateOf {
            id,
            board_id: target_board,
            number: new_number,
        };
        if duplicate.card.duplicate_of == Some(duplicate_of) {
            continue;
        }
        let before_duplicate = duplicate.clone();
        duplicate.card.duplicate_of = Some(duplicate_of);
        changed_without_activity(m, &mut duplicate)?;
        m.emit_with_before(
            duplicate.card.board_id,
            Some(duplicate.card.id),
            EventBody::ItemUpdated {
                item: duplicate.card,
                fields: vec!["duplicate_of".to_owned()],
                changes: Some(Vec::new()),
                dependency_recount_boards: Vec::new(),
            },
            before_duplicate,
        )?;
    }

    Ok(ItemBoardMoved {
        item: detail.card,
        from: ItemBoardSource {
            board_id: source.id,
            number: from_position.number,
        },
        dropped_labels,
        cleared,
        joined,
    })
}
fn is_open(conn: &rusqlite::Connection, status: StatusId) -> Result<bool> {
    Ok(db::one::<Status>(conn, "statuses", status, "status")?.category != StatusCategory::Done)
}
fn group_check(
    conn: &rusqlite::Connection,
    board: BoardId,
    id: Option<LabelId>,
    group: Option<LabelId>,
) -> Result<()> {
    if let Some(group) = group {
        let parent: Label = db::one(conn, "labels", group, "label group")?;
        if parent.board_id != board || parent.group.is_some() || Some(group) == id {
            return Err(StoreError::Invalid(
                "label groups must be on the same board and one level deep".into(),
            ));
        }
        if let Some(id) = id {
            let children: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM labels WHERE group_id=?)",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .map_err(db::error)?;
            if children {
                return Err(StoreError::Invalid(
                    "a label group cannot itself join a group".into(),
                ));
            }
        }
    }
    Ok(())
}
fn make_label(m: &mut Mutation<'_>, board: BoardId, new: NewLabel) -> Result<Label> {
    new.validate().map_err(db::invalid)?;
    let count: u64 = m
        .conn
        .query_row(
            "SELECT count(*) FROM labels WHERE board_id=?",
            [board.to_string()],
            |r| db::unsigned(r, 0),
        )
        .map_err(db::error)?;
    if count >= 500 {
        return Err(StoreError::Invalid("at most 500 labels per board".into()));
    }
    group_check(m.conn, board, None, new.group)?;
    let label = Label {
        id: LabelId::new(),
        board_id: board,
        name: new.name,
        color: new.color,
        description: new.description,
        group: new.group,
        applies_to: new.applies_to,
        version: 1,
        created_by: m
            .ctx
            .actor
            .as_agent()
            .cloned()
            .ok_or(StoreError::Unauthorized)?,
        created_at: m.ctx.now,
        updated_at: m.ctx.now,
    };
    db::save_label(m.conn, &label)?;
    m.emit(
        board,
        None,
        EventBody::LabelCreated {
            label: label.clone(),
        },
    )?;
    Ok(label)
}
fn apply_labels(
    m: &mut Mutation<'_>,
    board: BoardId,
    kind: ItemKind,
    mut current: Vec<LabelId>,
    add: &[LabelRef],
    remove: &[LabelRef],
    create_missing: bool,
) -> Result<Vec<LabelId>> {
    for reference in remove {
        let id = queries::label(m.conn, board, reference)?;
        current.retain(|l| *l != id);
    }
    for reference in add {
        let id = match queries::label(m.conn, board, reference) {
            Ok(id) => id,
            Err(StoreError::NotFound { .. }) if create_missing => match reference {
                LabelRef::Name(name) => {
                    make_label(
                        m,
                        board,
                        NewLabel {
                            name: name.clone(),
                            color: None,
                            description: None,
                            group: None,
                            applies_to: LabelAppliesTo::Any,
                        },
                    )?
                    .id
                }
                LabelRef::Id(_) => return Err(StoreError::NotFound { what: "label" }),
            },
            Err(e) => return Err(e),
        };
        let label: Label = db::one(m.conn, "labels", id, "label")?;
        if !matches!(
            (label.applies_to, kind),
            (LabelAppliesTo::Any, _)
                | (LabelAppliesTo::Task, ItemKind::Task)
                | (LabelAppliesTo::Project, ItemKind::Project)
        ) {
            return Err(StoreError::Invalid(
                "label applies_to does not match item kind".into(),
            ));
        }
        if let Some(group) = label.group {
            let mut kept = Vec::with_capacity(current.len());
            for id in current {
                if db::one::<Label>(m.conn, "labels", id, "label")?.group != Some(group) {
                    kept.push(id);
                }
            }
            current = kept;
        }
        current.push(id);
    }
    current.sort();
    current.dedup();
    if current.len() > 32 {
        return Err(StoreError::Invalid("at most 32 labels per item".into()));
    }
    Ok(current)
}

impl SqliteStore {
    async fn read_event_page(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
        lookahead: bool,
    ) -> Result<board_store::EventScan> {
        #[cfg(feature = "test-support")]
        if let Some(error) = self
            .next_events_after_error
            .lock()
            .ok()
            .and_then(|mut next| next.take())
        {
            return Err(error);
        }
        let cursor = *cursor;
        let scope = crate::continuations::Scope::Poll(filter.clone());
        let scans = Arc::clone(&self.scan_continuations);
        // The progress handler stops the scan at the deadline: a selective
        // filter over an old cursor cannot hold a reader.
        self.read_budgeted(move |c, b, deadline| {
            let (cursor, durable_after) = scans.resolve(c, b, cursor, &scope)?;
            let crate::continuations::Scope::Poll(filter) = &scope else {
                return Err(StoreError::Internal("missing event filter".into()));
            };
            let mut page = queries::events(c, cursor, filter, limit, Some(deadline), lookahead)?;
            page.durable_after = durable_after;
            // Without a lookahead row the caller reports a continuation as a
            // deadline stop and never resumes it, so it takes no cache slot.
            if lookahead {
                page.continuation = page
                    .continuation
                    .map(|position| scans.issue(position, durable_after, scope))
                    .transpose()?;
            }
            Ok(page)
        })
        .await
    }

    /// A scoped read: the catalog of `scope`, then
    /// `resolve`, then `run` on the request that `resolve` returns. One read
    /// transaction and one time budget hold the three steps, so the request
    /// resolves against the snapshot that `run` reads. The budget includes
    /// the waits for a query permit and a connection ([`crate::budget`]).
    ///
    /// A resolver error other than [`board_store::ScopedQueryError::Store`]
    /// comes back as it is, and the read changes nothing.
    async fn read_in_scope<Q, T>(
        &self,
        scope: board_store::CatalogQuery,
        resolve: Box<
            dyn FnOnce(
                    board_store::ScopeCatalog,
                ) -> std::result::Result<Q, board_store::ScopedQueryError>
                + Send,
        >,
        run: impl FnOnce(&rusqlite::Connection, StoreId, &Q, &crate::budget::Deadline) -> Result<T>
        + Send
        + 'static,
    ) -> std::result::Result<T, board_store::ScopedQueryError>
    where
        Q: Send + 'static,
        T: Send + 'static,
    {
        use board_store::ScopedQueryError;
        scope.validate()?;
        self.read_budgeted(move |c, b, deadline| {
            let catalog = crate::query::filter_catalog(c, &scope)?;
            deadline.check(crate::budget::Step::Catalog, c)?;
            let request = match resolve(catalog) {
                Ok(request) => request,
                Err(ScopedQueryError::Store(error)) => return Err(error),
                Err(refused) => return Ok(Err(refused)),
            };
            run(c, b, &request, deadline).map(Ok)
        })
        .await?
    }
}

#[async_trait]
impl Store for SqliteStore {
    fn writer_stop(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        Some(self.writer_stop.clone())
    }

    fn supports_activity_filters(&self) -> bool {
        true
    }

    fn admin_grants_only(&self) -> bool {
        self.admin_grants_only.load(Ordering::Relaxed)
    }

    fn supports_resolve_items(&self) -> bool {
        true
    }

    fn supports_favorites(&self) -> bool {
        true
    }

    fn supports_board_order(&self) -> bool {
        true
    }

    async fn get_board_order(&self, actor: &board_core::ActorRef) -> Result<BoardOrder> {
        let agent = board_store::personal_owner(actor)?.to_string();
        let actor = actor.clone();
        let scoped = self.admin_grants_only();
        let clock = self.writer_clock.clone();
        self.read_budgeted(move |conn, _, _| {
            db::authorize_actor(conn, &actor, clock.now())?;
            let row: Option<(i64, String)> = conn.query_row(
                "SELECT revision, (SELECT json_group_array(b.id ORDER BY r.key)
                 FROM json_each(o.ids) r JOIN boards b ON b.id=r.value
                 WHERE NOT ?2 OR EXISTS (SELECT 1 FROM board_members WHERE board_id=b.id AND agent_id=?1))
                 FROM agent_board_order o WHERE agent_id=?1",
                params![agent, scoped], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional().map_err(db::error)?;
            let (revision, ids) = row.unwrap_or_else(|| (0, "[]".to_owned()));
            Ok(BoardOrder { revision, ids: db::decode(&ids)? })
        }).await
    }

    async fn set_board_order(
        &self,
        ctx: &WriteCtx,
        ids: Vec<BoardId>,
        if_revision: i64,
    ) -> Result<Written<i64>> {
        let agent = board_store::personal_owner(&ctx.actor)?.to_string();
        board_store::validate_board_order(&ids)?;
        let ids = db::encode(&ids)?;
        self.write(ctx, move |m| {
            let readable: bool = m.conn.query_row(
                "SELECT count(*)=json_array_length(?2) FROM json_each(?2) r JOIN boards b ON b.id=r.value
                 WHERE NOT ?3 OR EXISTS (SELECT 1 FROM board_members WHERE board_id=b.id AND agent_id=?1)",
                params![agent, ids, m.admin_grants_only], |r| r.get(0),
            ).map_err(db::error)?;
            if !readable { return Err(StoreError::NotFound { what: "board" }); }
            let (current, same) = m.conn.query_row(
                "SELECT revision, ids=?2 FROM agent_board_order WHERE agent_id=?1",
                params![agent, ids], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional().map_err(db::error)?.unwrap_or_default();
            let revision = board_store::board_order_revision(current, if_revision, same)?;
            if revision != current {
                m.conn.execute("INSERT INTO agent_board_order(agent_id,revision,ids) VALUES(?1,?2,?3)
                    ON CONFLICT(agent_id) DO UPDATE SET revision=excluded.revision, ids=excluded.ids",
                    params![agent, revision, ids]).map_err(db::error)?;
            }
            Ok(revision)
        }).await
    }

    async fn favorite(&self, ctx: &WriteCtx, item: ItemRef) -> Result<Written<()>> {
        self.set_favorite(ctx, item, true).await
    }

    async fn unfavorite(&self, ctx: &WriteCtx, item: ItemRef) -> Result<Written<()>> {
        self.set_favorite(ctx, item, false).await
    }

    async fn list_favorites(
        &self,
        actor: &board_core::ActorRef,
        members_only: bool,
        item: Option<ItemId>,
        page: Option<PageRequest>,
    ) -> Result<board_store::FavoritesPage> {
        self.favorite_page(actor, members_only, item, page).await
    }

    fn supports_milestones(&self) -> bool {
        true
    }
    async fn list_project_milestones(
        &self,
        p: ProjectId,
        m: Option<AgentId>,
    ) -> Result<Snapshot<MilestoneCatalog>> {
        self.read_budgeted(move |c, s, d| milestones::list(c, s, p, m, d))
            .await
    }
    async fn create_project_milestone(
        &self,
        ctx: &WriteCtx,
        p: ProjectId,
        name: MilestoneName,
    ) -> Result<Written<ProjectMilestone>> {
        self.write(ctx, move |m| milestones::create(m, p, name))
            .await
    }
    async fn rename_project_milestone(
        &self,
        ctx: &WriteCtx,
        p: ProjectId,
        id: MilestoneId,
        name: MilestoneName,
    ) -> Result<Written<ProjectMilestone>> {
        self.write(ctx, move |m| milestones::rename(m, p, id, name))
            .await
    }
    async fn reorder_project_milestones(
        &self,
        ctx: &WriteCtx,
        p: ProjectId,
        order: Vec<MilestoneId>,
        if_order: Option<Vec<MilestoneId>>,
    ) -> Result<Written<Vec<ProjectMilestone>>> {
        self.write(ctx, move |m| {
            milestones::reorder(m, p, order, if_order.as_deref())
        })
        .await
    }
    async fn delete_project_milestone(
        &self,
        ctx: &WriteCtx,
        p: ProjectId,
        id: MilestoneId,
        detach: bool,
    ) -> Result<Written<MilestoneId>> {
        self.write(ctx, move |m| milestones::delete(m, p, id, detach))
            .await
    }
    async fn set_task_milestone(
        &self,
        ctx: &WriteCtx,
        task: TaskId,
        project: ProjectId,
        milestone: Option<MilestoneId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            milestones::set_task(m, task, project, milestone, pre)
        })
        .await
    }

    fn set_admin_grants_only(&self, enabled: bool) {
        self.admin_grants_only.store(enabled, Ordering::Relaxed);
    }

    async fn claim_delivery(
        &self,
        now: Timestamp,
        excluded: &board_store::ChannelExclusion,
    ) -> Result<Option<board_store::DeliveryBatch>> {
        let excluded = serde_json::to_string(excluded).map_err(db::json_error)?;
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::claim(m, &excluded),
        )
        .await
        .map(|w| w.value)
    }
    async fn finish_delivery_with_failure(
        &self,
        batch: &board_store::DeliveryBatch,
        outcome: board_store::DeliveryOutcome,
        failure: Option<board_core::DeliveryFailure>,
        now: Timestamp,
    ) -> Result<()> {
        let batch = batch.clone();
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::finish(m, &batch, outcome, failure),
        )
        .await
        .map(|_| ())
    }
    async fn renew_delivery(
        &self,
        batch: &board_store::DeliveryBatch,
        now: Timestamp,
    ) -> Result<bool> {
        let batch = batch.clone();
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::renew(m, &batch),
        )
        .await
        .map(|written| written.value)
    }
    async fn delivery_is_current(&self, batch: &board_store::DeliveryBatch) -> Result<bool> {
        let batch = batch.clone();
        self.read(move |c, _| crate::delivery::current(c, &batch))
            .await
    }
    async fn delivery_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        self.read(|conn, _| {
            let mut statement = conn
                .prepare("SELECT state,count(*) FROM deliveries GROUP BY state")
                .map_err(db::error)?;
            statement
                .query_map([], |r| Ok((r.get::<_, String>(0)?, db::unsigned(r, 1)?)))
                .map_err(db::error)?
                .collect::<std::result::Result<_, _>>()
                .map_err(db::error)
        })
        .await
    }
    async fn next_delivery_due(
        &self,
        excluded: &board_store::ChannelExclusion,
    ) -> Result<Option<Timestamp>> {
        let excluded = serde_json::to_string(excluded).map_err(db::json_error)?;
        self.read(move |c, _| crate::delivery::next_due(c, &excluded))
            .await
    }
    async fn maintain_deliveries(&self, now: Timestamp) -> Result<()> {
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            crate::delivery::maintain,
        )
        .await
        .map(|_| ())
    }
    async fn claim_channel_probes(
        &self,
        now: Timestamp,
        agent: Option<board_core::AgentId>,
        limit: u32,
    ) -> Result<Vec<board_store::ChannelProbe>> {
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::claim_probes(m, agent, limit),
        )
        .await
        .map(|written| {
            written
                .value
                .into_iter()
                .map(|probe| board_store::ChannelProbe {
                    agent: probe.agent,
                    channel: probe.channel,
                    session: probe.session,
                })
                .collect()
        })
    }
    async fn test_delivery_succeeded(
        &self,
        agent: AgentId,
        channel: &str,
        now: Timestamp,
    ) -> Result<()> {
        let channel = channel.to_owned();
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::probe_success(m, agent, &channel),
        )
        .await
        .map(|_| ())
    }
    async fn delivery_probe_failed(
        &self,
        agent: AgentId,
        channel: &str,
        failure: board_core::DeliveryFailure,
        now: Timestamp,
    ) -> Result<()> {
        let channel = channel.to_owned();
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::probe_failed(m, agent, &channel, failure),
        )
        .await
        .map(|_| ())
    }
    async fn inbox_hook(
        &self,
        agent: AgentId,
        session: &str,
        limit: u32,
    ) -> Result<board_store::HookMessages> {
        let session = session.to_owned();
        self.read(move |c, _| crate::delivery::hook(c, agent, &session, limit))
            .await
    }
    async fn ack_inbox_hook(
        &self,
        ctx: &WriteCtx,
        session: String,
        through: board_core::Seq,
    ) -> Result<Written<board_core::Seq>> {
        self.write(ctx, move |m| crate::delivery::ack(m, session, through))
            .await
    }

    fn inbox_feed(&self) -> board_store::InboxFeed {
        board_store::InboxFeed::from_messages(self.inbox_feed.subscribe())
    }
    async fn inbox_head(&self, agent: board_core::AgentId) -> Result<Cursor> {
        self.read(move |c, b| crate::inbox::head(c, b, agent)).await
    }
    async fn send_message(
        &self,
        ctx: &WriteCtx,
        message: board_store::SendMessage,
    ) -> Result<Written<board_store::MessageSent>> {
        self.write(ctx, move |m| crate::inbox::send(m, message))
            .await
    }
    async fn list_inbox(
        &self,
        agent: board_core::AgentId,
        filter: board_store::InboxFilter,
        page: PageRequest,
    ) -> Result<board_store::InboxPage> {
        self.read(move |c, b| crate::inbox::list(c, b, agent, &filter, page))
            .await
    }
    async fn list_inbox_for_member(
        &self,
        agent: board_core::AgentId,
        board: BoardRef,
        mut filter: board_store::InboxFilter,
        page: PageRequest,
    ) -> Result<board_store::InboxPage> {
        self.read(move |c, b| {
            filter.board = Some(queries::hosted_board(c, &board, agent)?);
            crate::inbox::list(c, b, agent, &filter, page)
        })
        .await
    }
    async fn read_messages(
        &self,
        ctx: &WriteCtx,
        ids: Vec<board_core::MessageId>,
    ) -> Result<Written<Vec<board_core::Message>>> {
        self.write(ctx, move |m| crate::inbox::read(m, ids)).await
    }
    async fn mark_read(
        &self,
        ctx: &WriteCtx,
        ids: Option<Vec<board_core::MessageId>>,
    ) -> Result<Written<Vec<board_core::MessageId>>> {
        self.write(ctx, move |m| crate::inbox::mark(m, ids)).await
    }
    async fn unread_count(&self, agent: board_core::AgentId) -> Result<u64> {
        #[cfg(feature = "test-support")]
        {
            let delay = self
                .unread_delay_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        }
        self.read(move |c, _| crate::inbox::unread(c, agent)).await
    }
    async fn inbox_counts(&self, agent: board_core::AgentId) -> Result<board_store::InboxCounts> {
        self.read(move |c, _| crate::inbox::counts(c, agent)).await
    }
    async fn inbox_after(
        &self,
        agent: board_core::AgentId,
        cursor: &Cursor,
        limit: u32,
    ) -> Result<Vec<Arc<board_core::InboxEvent>>> {
        let cursor = *cursor;
        self.read(move |c, b| crate::inbox::after(c, b, agent, &cursor, limit))
            .await
    }
    async fn get_settings(&self) -> Result<Snapshot<board_core::Settings>> {
        self.read(move |c, b| {
            Ok(Snapshot {
                value: crate::inbox::settings(c)?,
                cursor: db::head(c, b)?,
            })
        })
        .await
    }
    async fn delivery_report(
        &self,
        board: Option<board_core::BoardId>,
        since: Option<board_core::Timestamp>,
    ) -> Result<board_core::DeliveryReport> {
        // A whole-history read: it shares the `query_items` budget and permits.
        self.read_budgeted(move |c, _, _| crate::delivery::report(c, board, since))
            .await
    }
    async fn set_settings(
        &self,
        ctx: &WriteCtx,
        patch: board_core::SettingsPatch,
    ) -> Result<Written<board_core::Settings>> {
        self.write(ctx,move |m| {
            if let Some(Some(target)) = &patch.delivery.escalate_to {
                crate::delivery::validate_escalate_to(
                    m.conn,
                    target,
                    "delivery.escalate_to",
                )?;
            }
            // The urgent allowlist grants a delivery privilege:
            // a human may not grant it to itself. The
            // daemon refuses first with a clearer message.
            if patch.delivery.urgent_senders.is_some() && !m.ctx.actor.is_local_admin() {
                return Err(StoreError::LocalAdminRequired);
            }
            let settings = patch.apply(&crate::inbox::settings(m.conn)?);
            settings.validate()?;
            if !m.ctx.actor.is_local_admin()
                && let Some(agent) = m.ctx.actor.id()
            {
                let identity:board_core::Agent=db::one(m.conn,"agents",agent,"agent")?;
                if identity.kind!=board_core::AgentKind::Human {return Err(StoreError::Invalid("set_settings requires a human or local administrator".into()));}
            }
            let old=crate::inbox::settings(m.conn)?;
            if old!=settings {
                m.conn.execute("INSERT INTO settings(key,value) VALUES('inbox',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[db::encode(&settings)?]).map_err(db::error)?;
                if old.inbox.read_retention!=settings.inbox.read_retention {
                    m.emit(None,None,EventBody::SettingsChanged{key:"inbox.read_retention".into(),value:serde_json::to_value(settings.inbox.read_retention).map_err(db::json_error)?})?;
                }
                if old.inbox.notify_self!=settings.inbox.notify_self {
                    m.emit(None,None,EventBody::SettingsChanged{key:"inbox.notify_self".into(),value:serde_json::Value::Bool(settings.inbox.notify_self)})?;
                }
                if old.delivery.escalate_to != settings.delivery.escalate_to {
                    m.emit(
                        None,
                        None,
                        EventBody::SettingsChanged {
                            key: "delivery.escalate_to".into(),
                            value: serde_json::to_value(&settings.delivery.escalate_to)
                                .map_err(db::json_error)?,
                        },
                    )?;
                }
                if old.delivery.urgent_senders != settings.delivery.urgent_senders {
                    m.emit(
                        None,
                        None,
                        EventBody::SettingsChanged {
                            key: "delivery.urgent_senders".into(),
                            value: serde_json::to_value(&settings.delivery.urgent_senders)
                                .map_err(db::json_error)?,
                        },
                    )?;
                }
                if old.subscription.creator_level != settings.subscription.creator_level {
                    m.emit(
                        None,
                        None,
                        EventBody::SettingsChanged {
                            key: "subscription.creator_level".into(),
                            value: serde_json::Value::String(
                                settings.subscription.creator_level.as_str().into(),
                            ),
                        },
                    )?;
                }
            }
            Ok(settings)
        }).await
    }
    async fn register_agent(
        &self,
        ctx: &WriteCtx,
        new: board_core::NewAgent,
        digest: board_core::TokenDigest,
    ) -> Result<Written<board_core::Agent>> {
        self.write(ctx, move |m| {
            let new = new.validate().map_err(db::invalid)?;
            if !new.delivery_channels.is_empty() && !m.ctx.actor.is_local_admin() {return Err(StoreError::Invalid("delivery channels require the local administrator".into()));}
            let parent = new
                .parent
                .as_ref()
                .map(|lookup| resolve_parent(m.conn, lookup, m.now_at_write))
                .transpose()?;
            let expires_at = new
                .ttl_secs
                .map(|ttl| {
                    let lifetime = i64::try_from(ttl)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                        .ok_or_else(|| StoreError::Invalid("ttl_secs is too large".into()))?;
                    m.ctx
                        .now
                        .0
                        .checked_add(lifetime)
                        .map(Timestamp)
                        .ok_or_else(|| StoreError::Invalid("expires_at is out of range".into()))
                })
                .transpose()?;
            let mut agent = board_core::Agent {
                id: board_core::AgentId::new(), parent: parent.as_ref().map(board_core::AgentRef::from), expires_at,
                name: new.name, kind: new.kind,
                display_name: new.display_name, harness: new.harness, harness_ref: new.harness_ref,
                state: board_core::AgentState::Active, created_at: m.ctx.now, last_seen_at: None, delivery_channels:Vec::new(), delivery: None, delivery_prefs: board_core::DeliveryPrefs::default(),
            };
            m.conn.execute("INSERT INTO agents(id,name,token_sha256,kind,display_name,harness,harness_ref,state,created_at,parent,expires_at,data) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",params![agent.id.to_string(),agent.name.as_str(),digest.as_bytes().as_slice(), db::enum_text(&agent.kind)?,agent.display_name,agent.harness.map(|h|db::enum_text(&h)).transpose()?,agent.harness_ref,db::enum_text(&agent.state)?,agent.created_at.0,agent.parent.as_ref().map(|parent|parent.id.to_string()),agent.expires_at.map(|at|at.0),db::encode(&agent)?]).map_err(|e| if e.sqlite_error_code()==Some(rusqlite::ErrorCode::ConstraintViolation) {StoreError::Conflict(ConflictReason::NameTaken)} else {db::error(e)})?;
            agent.delivery_channels=crate::delivery::replace(m,agent.id,new.delivery_channels)?;
            save_agent(m.conn,&agent)?;
            m.emit(None, None, EventBody::AgentRegistered {agent:agent.clone()})?;
            Ok(agent)
        }).await
    }
    async fn agent_by_token(
        &self,
        digest: &board_core::TokenDigest,
    ) -> Result<Option<board_core::Agent>> {
        let digest = *digest;
        self.read(move |c, _| {
            let data: Option<String> = c
                .query_row(
                    "SELECT data FROM agents WHERE token_sha256=?",
                    [digest.as_bytes().as_slice()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db::error)?;
            data.map(|s| db::decode(&s)).transpose()
        })
        .await
    }
    async fn get_agent(&self, agent: &board_core::AgentLookup) -> Result<board_core::Agent> {
        let reference = agent.clone();
        self.read(move |c, _| match reference {
            board_core::AgentLookup::Id(id) => db::one(c, "agents", id, "agent"),
            board_core::AgentLookup::Name(name) => {
                let data: Option<String> = c
                    .query_row(
                        "SELECT data FROM agents WHERE name=?",
                        [name.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db::error)?;
                db::decode(&data.ok_or(StoreError::NotFound { what: "agent" })?)
            }
        })
        .await
    }
    async fn list_agents(&self, request: PageRequest) -> Result<Page<board_core::Agent>> {
        self.read(move |c, b| {
            let after: String = queries::token(&request)?.unwrap_or_default();
            let agents = db::rows(
                c,
                "SELECT data FROM agents WHERE name COLLATE NOCASE>? ORDER BY name COLLATE NOCASE LIMIT ?",
                vec![after.into(), i64::from(request.limit + 1).into()],
            )?;
            queries::page(
                agents,
                &request,
                db::head(c, b)?,
                |a: &board_core::Agent| a.name.to_string(),
            )
        })
        .await
    }
    async fn list_agents_filtered(&self, query: AgentListQuery) -> Result<Page<board_core::Agent>> {
        self.list_agents_filtered_scoped(query, None).await
    }
    async fn list_agents_filtered_scoped(
        &self,
        query: AgentListQuery,
        member: Option<AgentId>,
    ) -> Result<Page<board_core::Agent>> {
        self.read(move |c, store| {
            if let (Some(board), Some(member)) = (query.board, member) {
                queries::require_hosted_board(c, board, member)?;
            }
            let presence = query
                .presence
                .map(distinct_presence_states)
                .transpose()?;
            let parent_id = query
                .parent
                .as_ref()
                .map(|lookup| resolve_agent_id(c, lookup))
                .transpose()?;
            let after: String = queries::token(&query.page)?.unwrap_or_default();
            let mut sql = String::from(
                "SELECT a.data FROM agents a WHERE a.name COLLATE NOCASE>? ",
            );
            let mut values = vec![Value::Text(after)];
            if let Some(parent) = parent_id {
                sql.push_str("AND a.parent=? ");
                values.push(Value::Text(parent.to_string()));
            }
            if let Some(board) = query.board {
                sql.push_str(
                    "AND EXISTS(SELECT 1 FROM board_members m WHERE m.agent_id=a.id AND m.board_id=?) ",
                );
                values.push(Value::Text(board.to_string()));
            }
            if let Some(states) = presence {
                let mut predicates = Vec::new();
                for state in states {
                    match state {
                        PresenceState::Active => {
                            let (recent, recent_values) = id_set_sql(&query.recent_agents, false);
                            let (connected, connected_values) =
                                id_set_sql(&query.connected_agents, false);
                            predicates.push(format!(
                                "(a.state!='disabled' AND (a.expires_at IS NULL OR a.expires_at>?) AND ({recent} OR {connected}))"
                            ));
                            values.push(Value::Integer(query.now.0));
                            values.extend(recent_values);
                            values.extend(connected_values);
                        }
                        PresenceState::Inactive => {
                            let (recent, recent_values) = id_set_sql(&query.recent_agents, true);
                            let (connected, connected_values) =
                                id_set_sql(&query.connected_agents, true);
                            predicates.push(format!(
                                "(a.state!='disabled' AND (a.expires_at IS NULL OR a.expires_at>?) AND {recent} AND {connected})"
                            ));
                            values.push(Value::Integer(query.now.0));
                            values.extend(recent_values);
                            values.extend(connected_values);
                        }
                        PresenceState::Disabled => {
                            predicates.push(
                                "(a.state='disabled' AND (a.expires_at IS NULL OR a.expires_at>?))"
                                    .into(),
                            );
                            values.push(Value::Integer(query.now.0));
                        }
                        PresenceState::Expired => {
                            predicates.push(
                                "(a.expires_at IS NOT NULL AND a.expires_at<=?)".into(),
                            );
                            values.push(Value::Integer(query.now.0));
                        }
                        PresenceState::Unknown => {
                            return Err(db::invalid("presence contains an unknown state"));
                        }
                    }
                }
                if predicates.is_empty() {
                    sql.push_str("AND 0 ");
                } else {
                    sql.push_str("AND (");
                    sql.push_str(&predicates.join(" OR "));
                    sql.push_str(") ");
                }
            }
            sql.push_str("ORDER BY a.name COLLATE NOCASE LIMIT ?");
            values.push(Value::Integer(i64::from(query.page.limit + 1)));
            let agents = db::rows(c, &sql, values)?;
            queries::page(agents, &query.page, db::head(c, store)?, |agent: &board_core::Agent| {
                agent.name.to_string()
            })
        })
        .await
    }
    async fn update_agent(
        &self,
        ctx: &WriteCtx,
        id: board_core::AgentId,
        patch: board_core::AgentPatch,
    ) -> Result<Written<board_core::Agent>> {
        self.write(ctx, move |m| {
            let patch = patch.validate().map_err(db::invalid)?;
            let mut agent: board_core::Agent = db::one(m.conn, "agents", id, "agent")?;
            let old = agent.clone();
            if let Some(channels) = patch.delivery_channels {
                if !m.ctx.actor.is_local_admin() {
                    return Err(StoreError::Invalid(
                        "delivery channels require the local administrator".into(),
                    ));
                }
                if agent
                    .delivery_channels
                    .iter()
                    .map(|c| &c.registration)
                    .ne(channels.iter())
                {
                    agent.delivery_channels = crate::delivery::replace(m, id, channels)?;
                }
            }
            if let Some(v) = patch.display_name {
                agent.display_name = v;
            }
            if let Some(v) = patch.harness {
                agent.harness = v;
            }
            if patch.harness_ref.is_some()
                && matches!(&m.ctx.actor, board_core::ActorRef::Agent { .. })
                && agent.delivery_channels.iter().any(|channel| {
                    matches!(
                        &channel.registration,
                        board_core::DeliveryChannelRegistration::Exec { argv, .. }
                            if argv.iter().any(|arg| arg.contains("{session}"))
                    )
                })
            {
                return Err(StoreError::LocalAdminRequired);
            }
            if let Some(v) = patch.harness_ref {
                agent.harness_ref = v;
            }
            // The agent itself or the local administrator (the daemon lets an
            // agent update only itself). Pending rows keep their lane
            // (delivery lanes); a new `digest_secs` only moves a pending
            // digest row earlier, to the next digest time (now when off).
            if let Some(prefs) = patch.delivery_prefs {
                agent.delivery_prefs = prefs.apply(&agent.delivery_prefs).map_err(db::invalid)?;
                if agent.delivery_prefs.digest_secs != old.delivery_prefs.digest_secs {
                    crate::delivery::lower_digest_rows(
                        m.conn,
                        id,
                        &agent.delivery_prefs,
                        m.ctx.now,
                    )?;
                }
            }
            if agent != old {
                save_agent(m.conn, &agent)?;
                m.emit(
                    None,
                    None,
                    EventBody::AgentUpdated {
                        agent: agent.clone(),
                    },
                )?;
            }
            Ok(agent)
        })
        .await
    }
    async fn rotate_agent_token(
        &self,
        ctx: &WriteCtx,
        id: board_core::AgentId,
        digest: board_core::TokenDigest,
    ) -> Result<Written<board_core::Agent>> {
        self.write(ctx, move |m| {
            let agent: board_core::Agent = db::one(m.conn, "agents", id, "agent")?;
            m.conn
                .execute(
                    "UPDATE agents SET token_sha256=? WHERE id=?",
                    params![digest.as_bytes().as_slice(), id.to_string()],
                )
                .map_err(db::error)?;
            m.revoked_agents.push(id);
            m.emit(
                None,
                None,
                EventBody::AgentUpdated {
                    agent: agent.clone(),
                },
            )?;
            Ok(agent)
        })
        .await
    }
    async fn disable_agent(
        &self,
        ctx: &WriteCtx,
        id: board_core::AgentId,
    ) -> Result<Written<board_core::Agent>> {
        self.write(ctx, move |m| disable_agent(m, id, None)).await
    }
    async fn expire_agents(
        &self,
        ctx: &WriteCtx,
        limit: u32,
    ) -> Result<Written<Vec<board_core::AgentId>>> {
        self.write(ctx, move |m| {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let ids: Vec<board_core::AgentId> = {
                let mut statement = m
                    .conn
                    .prepare("SELECT id FROM agents WHERE state='active' AND expires_at<=? ORDER BY expires_at,id LIMIT ?")
                    .map_err(db::error)?;
                let rows = statement
                    .query_map(params![m.ctx.now.0, i64::from(limit)], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(db::error)?;
                rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
                    .collect::<Result<Vec<_>>>()?
            };
            let mut skips = MarkSkips::default();
            for id in &ids {
                let agent = disable_agent(m, *id, Some(ReleaseDetail::Expired))?;
                remove_agent_memberships(m, &board_core::AgentRef::from(&agent))?;
                if agent.kind != board_core::AgentKind::Human {
                    mark_expired_waits(m, *id, &mut skips)?;
                }
            }
            skips.log();
            Ok(ids)
        })
        .await
    }
    async fn next_agent_expiry(&self) -> Result<Option<Timestamp>> {
        self.read(|conn, _| {
            conn.query_row(
                "SELECT MIN(expires_at) FROM agents WHERE state='active' AND expires_at IS NOT NULL",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map(|expiry| expiry.map(Timestamp))
            .map_err(db::error)
        })
        .await
    }
    async fn repoint_fleet_channel(
        &self,
        ctx: &WriteCtx,
        agent: board_core::AgentId,
        channel: String,
        session: String,
    ) -> Result<Written<board_core::Agent>> {
        self.write(ctx, move |m| {
            crate::delivery::request_repoint(m, agent, &channel, &session)
        })
        .await
    }
    async fn accept_fleet_repoint(
        &self,
        agent: board_core::AgentId,
        channel: String,
        pending_session: String,
        now: Timestamp,
    ) -> Result<bool> {
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| crate::delivery::settle_repoint(m, agent, &channel, &pending_session, None),
        )
        .await
        .map(|written| written.value)
    }
    async fn refuse_fleet_repoint(
        &self,
        agent: board_core::AgentId,
        channel: String,
        pending_session: String,
        reason: board_core::RepointRefusedReason,
        now: Timestamp,
    ) -> Result<bool> {
        self.write(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            move |m| {
                crate::delivery::settle_repoint(m, agent, &channel, &pending_session, Some(reason))
            },
        )
        .await
        .map(|written| written.value)
    }
    async fn touch_agent(&self, id: board_core::AgentId, now: Timestamp) -> Result<()> {
        let ctx = WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            now,
            idempotency: None,
            surface: None,
            client_session: None,
        };
        self.write(&ctx, move |m| {
            let mut agent: board_core::Agent = db::one(m.conn, "agents", id, "agent")?;
            if agent.last_seen_at.is_none_or(|t| t < now) {
                agent.last_seen_at = Some(now);
                save_agent(m.conn, &agent)?;
            }
            Ok(())
        })
        .await
        .map(|_| ())
    }
    fn store_id(&self) -> StoreId {
        self.store_id
    }
    fn feed(&self) -> EventFeed {
        EventFeed::from_messages(self.feed.subscribe())
    }
    fn redaction_generation(&self) -> board_store::RedactionGeneration {
        self.redaction.read()
    }

    fn redaction_settled(&self) -> tokio::sync::futures::Notified<'_> {
        self.redaction.settled.notified()
    }

    async fn watch_visibility(
        &self,
        scope: board_store::VisibilityScope,
    ) -> Result<Arc<board_store::ReadWatch>> {
        #[cfg(feature = "test-support")]
        if matches!(
            &scope,
            board_store::VisibilityScope::Hosted {
                items: board_store::ItemVisibility::WriteReply,
                ..
            }
        ) {
            self.write_watch_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        #[cfg(feature = "test-support")]
        if matches!(
            &scope,
            board_store::VisibilityScope::Hosted {
                boards,
                items: board_store::ItemVisibility::AllItemMoves,
                ..
            } if boards.is_empty()
        ) {
            use std::sync::atomic::Ordering::SeqCst;
            self.move_watch.calls.fetch_add(1, SeqCst);
            if self.move_watch.fail.swap(false, SeqCst) {
                return Err(StoreError::Unavailable(
                    "the watch registration fails (test)".to_owned(),
                ));
            }
        }
        let mut watches = self.read_watches.lock().await;
        watches.0.retain(|(_, watch)| watch.strong_count() > 0);
        let watch = Arc::new(board_store::ReadWatch::default());
        watches.0.push((scope, Arc::downgrade(&watch)));
        Ok(watch)
    }
    async fn scope_delivery_items(
        &self,
        agent: AgentId,
        mut payload: board_core::DeliveryPayload,
        content: board_core::DeliveryContent,
    ) -> Result<board_core::DeliveryPayload> {
        let summary_mode = content == board_core::DeliveryContent::Summary;
        self.read(move |conn, _| {
            crate::delivery::scope_item_names(conn, &mut payload, agent, summary_mode)?;
            Ok(payload)
        })
        .await
    }
    async fn scope_inbox_items(
        &self,
        agent: AgentId,
        mut messages: Vec<board_core::MessageSummary>,
    ) -> Result<Vec<board_core::MessageSummary>> {
        self.read_inbox_scope(move |conn, _, _| {
            crate::delivery::scope_inbox_names(conn, &mut messages, agent)?;
            Ok(messages)
        })
        .await
    }
    async fn delivery_batch(
        &self,
        channel: &str,
        key: &str,
    ) -> Result<Option<board_store::DeliveryBatch>> {
        let channel = channel.to_owned();
        let key = key.to_owned();
        self.read(move |conn, _| {
            let data: Option<String> = conn
                .query_row(
                    "SELECT batch_data FROM deliveries WHERE batch_key=? AND channel_id=? AND batch_data IS NOT NULL ORDER BY seq LIMIT 1",
                    params![key, channel],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db::error)?;
            data.map(|data| db::decode(&data)).transpose()
        })
        .await
    }
    async fn head(&self) -> Result<Cursor> {
        self.read(db::head).await
    }
    async fn check_cursor(&self, cursor: &Cursor) -> Result<()> {
        let cursor = *cursor;
        self.read(move |c, b| db::check_cursor(c, b, &cursor)).await
    }
    async fn lookup_idempotency(
        &self,
        agent: board_core::AgentId,
        key: &IdempotencyKey,
        method: &str,
        fingerprint: &Fingerprint,
        now: Timestamp,
    ) -> Result<Option<StoredResult>> {
        if self.admin_grants_only() {
            return Err(board_store::write_scope::missing_scope());
        }
        let key = key.clone();
        let method = method.to_owned();
        let fingerprint = fingerprint.clone();
        self.read(move |connection, _| {
            queries::lookup_idempotency(connection, agent, &key, &method, &fingerprint, now)
        })
        .await
    }
    async fn idempotency_method(
        &self,
        agent: board_core::AgentId,
        key: &IdempotencyKey,
        now: Timestamp,
    ) -> Result<Option<String>> {
        let key = key.clone();
        let scope = self
            .admin_grants_only()
            .then(|| {
                board_store::write_scope::capture()
                    .ok_or_else(board_store::write_scope::missing_scope)
            })
            .transpose()?;
        self.read(move |conn, _| {
            if let Some(scope) = scope {
                scope.check_agent(agent)?;
                crate::hosted::HostedGate::new(conn, agent).authorize(&scope)?;
            }
            queries::idempotency_method(conn, agent, &key, now)
        })
        .await
    }
    async fn lookup_scoped_idempotency(&self, ctx: &WriteCtx) -> Result<Option<StoredResult>> {
        let ctx = ctx.clone();
        let scope = board_store::write_scope::capture()
            .ok_or_else(board_store::write_scope::missing_scope)?;
        let clock = self.writer_clock.clone();
        self.read(move |conn, _| {
            db::authorize_write(conn, &ctx, ctx.now.max(clock.now()))?;
            let member = scope.replay_agent(&ctx.actor)?;
            crate::hosted::HostedGate::new(conn, member).replay(&ctx, &scope)
        })
        .await
    }
    async fn resolve_board(&self, r: &BoardRef) -> Result<BoardId> {
        let r = r.clone();
        if let Some(member) = board_store::write_scope::agent() {
            let reference = r.clone();
            let board = self
                .read(move |conn, _| queries::hosted_board(conn, &reference, member))
                .await?;
            board_store::write_scope::record_board(r, board);
            return Ok(board);
        }
        self.read(move |c, _| queries::resolve_board(c, &r)).await
    }
    async fn resolve_board_for_member(
        &self,
        reference: &BoardRef,
        member: AgentId,
    ) -> Result<BoardId> {
        let reference = reference.clone();
        self.read(move |conn, _| queries::hosted_board(conn, &reference, member))
            .await
    }
    async fn resolve_status(&self, p: BoardId, kind: ItemKind, r: &StatusRef) -> Result<StatusId> {
        use board_store::write_scope::Target;
        let r = r.clone();
        let scope = board_store::write_scope::capture();
        let member = board_store::write_scope::agent();
        self.read(move |conn, _| {
            if let Some((member, scope)) = member.zip(scope) {
                let gate = crate::hosted::HostedGate::new(conn, member);
                gate.authorize(&scope)?;
                if let Target::Item(item, _) | Target::Relation(item, _) = &scope.target
                    && gate.item_board(gate.item(item)?)? != p
                {
                    return Err(StoreError::NotFound { what: "item" });
                }
                gate.board(p)
                    .map_err(|error| queries::hosted_target_error(error, "board"))?;
            }
            queries::status(conn, p, kind, &r)
        })
        .await
    }
    async fn resolve_item(&self, r: &ItemRef) -> Result<ItemId> {
        #[cfg(feature = "test-support")]
        self.commit_probe.item_resolution(r);
        let r = r.clone();
        if let Some(member) = board_store::write_scope::agent() {
            let reference = r.clone();
            let item = self
                .read(move |conn, _| queries::hosted_item(conn, &reference, member))
                .await?;
            board_store::write_scope::record_item(r, item);
            return Ok(item);
        }
        self.read(move |c, _| queries::item(c, &r)).await
    }
    async fn resolve_item_for_member(&self, r: &ItemRef, member: AgentId) -> Result<ItemId> {
        #[cfg(feature = "test-support")]
        self.commit_probe.item_resolution(r);
        let r = r.clone();
        self.read(move |conn, _| queries::hosted_item(conn, &r, member))
            .await
    }
    async fn resolve_items(
        &self,
        refs: &[String],
        member: Option<AgentId>,
    ) -> Result<Snapshot<Vec<board_core::ResolvedRef>>> {
        if refs.is_empty() || refs.len() > board_core::limits::MAX_RESOLVE_REFS {
            return Err(StoreError::Invalid(format!(
                "resolve_items takes 1 to {} references",
                board_core::limits::MAX_RESOLVE_REFS
            )));
        }
        let refs = refs.to_vec();
        #[cfg(feature = "test-support")]
        let probe = crate::test_support::MEMBER_READ_PROBE
            .try_with(Arc::clone)
            .ok();
        self.read(move |conn, store| {
            queries::resolve_items(
                conn,
                store,
                &refs,
                member,
                #[cfg(feature = "test-support")]
                probe,
            )
        })
        .await
    }
    async fn get_board(&self, id: BoardId) -> Result<Snapshot<BoardWithStatuses>> {
        self.read(move |conn, store| queries::board_snapshot(conn, store, id, None))
            .await
    }
    async fn get_board_for_member(
        &self,
        id: BoardId,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>> {
        self.read(move |conn, store| queries::board_snapshot(conn, store, id, Some(member)))
            .await
    }
    async fn get_board_scoped(
        &self,
        board: &BoardRef,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>> {
        let board = board.clone();
        self.read(move |conn, store| {
            let id = queries::hosted_board(conn, &board, member)?;
            queries::board_snapshot(conn, store, id, Some(member))
        })
        .await
    }
    async fn list_boards(&self, page: PageRequest, member: Option<AgentId>) -> Result<Page<Board>> {
        self.read(move |c, b| queries::boards(c, b, &page, member))
            .await
    }
    async fn create_board(
        &self,
        ctx: &WriteCtx,
        new: NewBoard,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, move |m| {
            if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
                return Err(StoreError::LocalAdminRequired);
            }
            new.validate().map_err(db::invalid)?;
            let board = Board {
                estimate_scale: board_core::EstimateScale::default(),
                icon: new.icon,
                color: new.color.map(board_core::Color::into_rgb),
                id: BoardId::new(),
                slug: new.slug,
                name: new.name,
                description: new.description,
                instructions: new.instructions,
                move_policy: MovePolicy::Any,
                instructions_version: 1,
                version: 1,
                created_by: m
                    .ctx
                    .actor
                    .as_agent()
                    .cloned()
                    .ok_or(StoreError::Unauthorized)?,
                created_at: m.ctx.now,
                updated_at: m.ctx.now,
                deleted: false,
                viewer_role: None,
            };
            db::save_board(m.conn, &board)?;
            m.emit(
                board.id,
                None,
                EventBody::BoardCreated {
                    board: board.summary(),
                    fields: board.creation_fields(),
                    instructions_version: board.instructions_version,
                },
            )?;
            join(m, board.id, board.created_by.id, false)?;
            // The creator is admin by definition; its member_joined is the event.
            m.conn
                .execute(
                    "UPDATE board_members SET role='admin' WHERE board_id=? AND agent_id=?",
                    params![board.id.to_string(), board.created_by.id.to_string()],
                )
                .map_err(db::error)?;
            for (kind, initial) in [
                (ItemKind::Task, new.task_statuses),
                (ItemKind::Project, new.project_statuses),
            ] {
                let initial = initial.unwrap_or_else(|| {
                    board_core::status::default_statuses(kind)
                        .into_iter()
                        .map(|(name, category)| NewStatus {
                            name,
                            category,
                            color: None,
                        })
                        .collect()
                });
                for (position, new) in initial.into_iter().enumerate() {
                    let status = Status {
                        id: StatusId::new(),
                        board_id: board.id,
                        kind,
                        role: None,
                        name: new.name,
                        category: new.category,
                        color: new.color,
                        position: u32::try_from(position).map_err(db::invalid)?,
                    };
                    db::save_status(m.conn, &status)?;
                    m.emit(board.id, None, EventBody::StatusCreated { status })?;
                }
            }
            board_with_statuses(m.conn, board.id)
        })
        .await
    }
    async fn update_board(
        &self,
        ctx: &WriteCtx,
        id: BoardId,
        patch: BoardPatch,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, move |m| {
            let mut p: Board = db::one(m.conn, "boards", id, "board")?;
            let old = p.clone();
            // An append always changes the text (an empty one is invalid).
            let changes_instructions = patch.append_instructions.is_some()
                || patch
                    .instructions
                    .as_ref()
                    .is_some_and(|instructions| instructions != &old.instructions);
            let changes_move_policy = patch
                .move_policy
                .is_some_and(|policy| policy != old.move_policy);
            let changes_estimate_scale = patch
                .estimate_scale
                .is_some_and(|scale| scale != old.estimate_scale);
            if changes_instructions
                || changes_move_policy
                || changes_estimate_scale
                || patch.icon.is_some()
                || patch.color.is_some()
                || patch.slug.is_some()
                || patch.name.is_some()
                || patch.description.is_some()
            {
                m.require_admin(id)?;
            } else {
                db::member(m.conn, m.ctx, id)?;
            }
            patch.validate().map_err(db::invalid)?;
            patch.check_appearance(&old)?;
            if let Some(expected) = patch.if_instructions_version
                && expected != old.instructions_version
            {
                return Err(StoreError::Conflict(
                    ConflictReason::InstructionsVersionMismatch {
                        current_version: old.instructions_version,
                    },
                ));
            }
            if let Some(v) = patch.slug {
                p.slug = v;
            }
            if let Some(v) = patch.name {
                p.name = v;
            }
            if let Some(v) = patch.description {
                p.description = v;
            }
            if let Some(instructions) = patch.instructions {
                p.instructions = instructions;
            }
            if let Some(addition) = &patch.append_instructions {
                p.instructions = old.instructions.appended(addition).map_err(db::invalid)?;
            }
            if let Some(move_policy) = patch.move_policy {
                p.move_policy = move_policy;
            }
            // A scale change keeps every stored estimate: no item changes.
            if let Some(scale) = patch.estimate_scale {
                p.estimate_scale = scale;
            }
            if let Some(icon) = patch.icon {
                p.icon = icon;
            }
            if let Some(color) = patch.color {
                p.color = color.map(board_core::Color::into_rgb);
            }
            if p != old {
                let mut fields = Vec::new();
                if p.slug != old.slug {
                    fields.push("slug".into());
                }
                if p.name != old.name {
                    fields.push("name".into());
                }
                if p.description != old.description {
                    fields.push("description".into());
                }
                if p.instructions != old.instructions {
                    p.instructions_version += 1;
                    fields.push("instructions".into());
                }
                let mut changes = Vec::new();
                if p.move_policy != old.move_policy {
                    fields.push("move_policy".into());
                    changes.push(BoardChange::MovePolicy {
                        from: old.move_policy,
                        to: p.move_policy,
                    });
                }
                if p.estimate_scale != old.estimate_scale {
                    fields.push("estimate_scale".into());
                    changes.push(BoardChange::EstimateScale {
                        from: old.estimate_scale,
                        to: p.estimate_scale,
                    });
                }
                if p.icon != old.icon {
                    fields.push("icon".into());
                    changes.push(BoardChange::Icon { from: old.icon, to: p.icon.clone() });
                }
                if p.color != old.color {
                    fields.push("color".into());
                    changes.push(BoardChange::Color { from: old.color, to: p.color.clone() });
                }
                p.version += 1;
                p.updated_at = m.ctx.now;
                db::save_board(m.conn, &p)?;
                let previous_slug = if p.slug == old.slug {
                    None
                } else {
                    let aliases: u64 = m
                        .conn
                        .query_row(
                            "SELECT COUNT(*) FROM board_aliases WHERE board_id=?",
                            [id.to_string()],
                            |row| db::unsigned(row, 0),
                        )
                        .map_err(db::error)?;
                    let reclaims_own_alias: bool = m
                        .conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM board_aliases WHERE board_id=? AND slug=?)",
                            params![id.to_string(), p.slug.as_str()],
                            |row| row.get(0),
                        )
                        .map_err(db::error)?;
                    let aliases_after_rename = if reclaims_own_alias {
                        aliases
                    } else {
                        aliases.saturating_add(1)
                    };
                    if aliases_after_rename > board_core::limits::MAX_BOARD_ALIASES {
                        return Err(StoreError::Conflict(ConflictReason::TooManyAliases {
                            limit: board_core::limits::MAX_BOARD_ALIASES,
                        }));
                    }
                    // Reclaiming our own alias frees that row; the old current slug
                    // becomes an alias in the very same writer transaction.
                    m.conn
                        .execute(
                            "DELETE FROM board_aliases WHERE slug=? AND board_id=?",
                            params![p.slug.as_str(), id.to_string()],
                        )
                        .map_err(db::error)?;
                    db::insert_board_alias(m.conn, &old.slug, id)?;
                    Some(old.slug)
                };
                m.emit(
                    id,
                    None,
                    EventBody::BoardUpdated {
                        previous_slug,
                        released_alias: None,
                        board: p.summary(),
                        fields,
                        changes,
                        instructions_version: p.instructions_version,
                    },
                )?;
            }
            board_with_statuses(m.conn, id)
        })
        .await
    }
    async fn release_board_alias(
        &self,
        ctx: &WriteCtx,
        id: BoardId,
        alias: board_core::BoardSlug,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, move |m| {
            let mut board: Board = db::one(m.conn, "boards", id, "board")?;
            m.require_admin(id)?;
            let deleted = m
                .conn
                .execute(
                    "DELETE FROM board_aliases WHERE board_id=? AND slug=?",
                    params![id.to_string(), alias.as_str()],
                )
                .map_err(db::error)?;
            if deleted == 0 {
                return Err(StoreError::NotFound {
                    what: "board alias",
                });
            }
            board.version += 1;
            board.updated_at = m.ctx.now;
            db::save_board(m.conn, &board)?;
            m.emit(
                id,
                None,
                EventBody::BoardUpdated {
                    previous_slug: None,
                    released_alias: Some(alias),
                    board: board.summary(),
                    fields: vec!["aliases".into()],
                    changes: Vec::new(),
                    instructions_version: board.instructions_version,
                },
            )?;
            board_with_statuses(m.conn, id)
        })
        .await
    }
    async fn delete_board(&self, ctx: &WriteCtx, id: BoardId) -> Result<Written<u64>> {
        // A delete removes text: it runs alone in its
        // writer batch, as a comment delete does.
        self.write_alone(ctx, move |m| {
            let _: Board = db::one(m.conn, "boards", id, "board")?;
            m.require_admin(id)?;
            crate::wiki::require_empty(m.conn, id)?;
            let start = crate::item_redaction::Start::read(m.conn)?;
            let count = m
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE board_id=?",
                    [id.to_string()],
                    |r| db::unsigned(r, 0),
                )
                .map_err(db::error)?;
            let item_ids = db::rows::<ItemId>(
                m.conn,
                "SELECT json_quote(id) FROM items WHERE board_id=? ORDER BY id",
                vec![id.to_string().into()],
            )?;
            let deleted_items = item_ids.iter().copied().collect::<HashSet<_>>();
            crate::favorites::notify_delete(m, &deleted_items)?;
            let mut removed_by_dependent = BTreeMap::<TaskId, Vec<ItemSnapshot>>::new();
            let mut removed_by_dependency =
                BTreeMap::<TaskId, (Vec<ItemSnapshot>, Vec<ItemSnapshot>)>::new();
            for item in &item_ids {
                let ItemId::Task(deleted_task) = item else {
                    continue;
                };
                for source in dependency_ids(m.conn, *deleted_task)? {
                    if deleted_items.contains(&ItemId::Task(source)) {
                        continue;
                    }
                    let dependency: ItemDetail =
                        db::one(m.conn, "items", source, "dependency task")?;
                    let snapshot = item_snapshot_on_board(
                        m.conn,
                        ItemId::Task(*deleted_task),
                        dependency.card.board_id,
                    )?;
                    removed_by_dependency
                        .entry(source)
                        .or_default()
                        .1
                        .push(snapshot);
                }
                let dependents: Vec<ItemDetail> = db::rows(
                    m.conn,
                    "SELECT i.data FROM task_deps AS d INDEXED BY task_deps_reverse
                     JOIN items AS i ON i.id=d.task
                     WHERE d.depends_on=? ORDER BY i.number,i.id",
                    vec![deleted_task.to_string().into()],
                )?;
                for dependent in dependents {
                    if deleted_items.contains(&dependent.card.id) {
                        continue;
                    }
                    let ItemId::Task(task) = dependent.card.id else {
                        return Err(StoreError::Internal(
                            "task dependency references a project".into(),
                        ));
                    };
                    m.remember_blocker_boards(task)?;
                    removed_by_dependent
                        .entry(task)
                        .or_default()
                        .push(item_snapshot_on_board(
                            m.conn,
                            ItemId::Task(*deleted_task),
                            dependent.card.board_id,
                        )?);
                }
            }
            // Everything that the delete removes, read before any row goes.
            let removal = crate::item_redaction::Removal::collect(
                m.conn,
                &item_ids,
                Some(id),
                id.to_string(),
                start,
            )?;
            for item in item_ids.iter().copied() {
                cleanup_item_relations(m, item, &deleted_items)?;
            }
            // Remove leaves first to preserve parent foreign-key integrity.
            m.conn
                .execute(
                    "UPDATE items SET parent_id=NULL, milestone_id=NULL WHERE board_id=?",
                    [id.to_string()],
                )
                .map_err(db::error)?;
            m.conn
                .execute("DELETE FROM items WHERE board_id=?", [id.to_string()])
                .map_err(db::error)?;
            let dependents: Vec<_> = removed_by_dependent
                .keys()
                .map(|&id| (id, Vec::new()))
                .collect();
            refresh_dependent_items(m, dependents, removed_by_dependent, &[])?;
            emit_dependents_changes(m, removed_by_dependency)?;
            // A board delete cascades grants without emitting member events.
            for agent in db::rows::<AgentId>(
                m.conn,
                "SELECT json_quote(agent_id) FROM board_members WHERE board_id=?",
                vec![id.to_string().into()],
            )? {
                m.deleted_board_grants.push((agent, id));
                if m.admin_grants_only {
                    crate::inbox::emit(m, agent, board_core::InboxEventBody::BoardAccessEnded {})?;
                }
            }
            m.conn
                .execute("DELETE FROM boards WHERE id=?", [id.to_string()])
                .map_err(db::error)?;
            m.emit(id, None, EventBody::BoardDeleted { board_id: id })?;
            // Last, after the delete wrote its own events.
            removal.apply(m)?;
            Ok(count)
        })
        .await
    }
    async fn join_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, move |m| {
            join(
                m,
                board,
                m.ctx.actor.id().ok_or(StoreError::Unauthorized)?,
                false,
            )?;
            board_with_statuses(m.conn, board)
        })
        .await
    }
    async fn leave_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>> {
        self.write(ctx, move |m| {
            require_hosted_enrollment_admin(m)?;
            let _: Board = db::one(m.conn, "boards", board, "board")?;
            let agent = m
                .ctx
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?;
            let current_role: Option<String> = m
                .conn
                .query_row(
                    "SELECT role FROM board_members WHERE board_id=? AND agent_id=?",
                    params![board.to_string(), agent.id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db::error)?;
            if current_role.as_deref() == Some("admin") {
                guard_last_admin_change(m, board, agent.id, BoardRole::Admin)?;
            }
            remove_membership(m, board, agent, false, false)?;
            Ok(())
        })
        .await
    }
    async fn add_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        role: Option<BoardRole>,
    ) -> Result<Written<board_core::BoardMember>> {
        self.write(ctx, move |m| {
            m.require_admin(board)?;
            if role == Some(BoardRole::Unknown) {
                return Err(StoreError::Invalid("unknown board role".into()));
            }
            let agent_id = resolve_agent_id(m.conn, &agent)?;
            let exists: bool = m
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=?)",
                    params![board.to_string(), agent_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            if exists {
                // Without a role, re-adding an existing member keeps its role:
                // the `member` default applies only to a new member.
                let member = member_role(m, board, agent_id)?;
                let Some(role) = role.filter(|role| *role != member.role) else {
                    return Ok(member);
                };
                guard_last_admin_change(m, board, agent_id, member.role)?;
                return change_member_role(m, board, agent_id, role, false);
            }
            let role = role.unwrap_or(BoardRole::Member);

            let agent_record: board_core::Agent = db::one(m.conn, "agents", agent_id, "agent")?;
            if agent_record.state != board_core::AgentState::Active
                || agent_record
                    .expires_at
                    .is_some_and(|expires_at| expires_at <= m.now_at_write)
            {
                return Err(StoreError::Invalid(
                    "only active agents can be added".into(),
                ));
            }
            let identity = AgentRef::from(&agent_record);
            let count: u64 = m
                .conn
                .query_row(
                    "SELECT count(*) FROM board_members WHERE board_id=?",
                    [board.to_string()],
                    |row| db::unsigned(row, 0),
                )
                .map_err(db::error)?;
            let member_limit =
                u64::try_from(board_core::limits::MAX_BOARD_MEMBERS).map_err(db::invalid)?;
            if count >= member_limit {
                return Err(StoreError::Invalid(format!(
                    "at most {} members per board",
                    board_core::limits::MAX_BOARD_MEMBERS
                )));
            }
            m.conn
                .execute(
                    "INSERT INTO board_members(board_id,agent_id,joined_at,role) VALUES(?,?,?,?)",
                    params![
                        board.to_string(),
                        agent_id.to_string(),
                        m.ctx.now.0,
                        db::enum_text(&role)?
                    ],
                )
                .map_err(db::error)?;
            m.emit(
                board,
                None,
                EventBody::MemberJoined {
                    board_id: board,
                    agent: identity,
                    auto: false,
                    admin: true,
                    role: Some(role),
                },
            )?;
            member_role(m, board, agent_id)
        })
        .await
    }
    async fn remove_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        release: bool,
    ) -> Result<Written<()>> {
        self.write(ctx, move |m| {
            m.require_admin(board)?;
            let agent_id = resolve_agent_id(m.conn, &agent)?;
            let is_member: bool = m
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=?)",
                    params![board.to_string(), agent_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            if !is_member {
                return Ok(());
            }
            let member = member_role(m, board, agent_id)?;
            guard_last_admin_change(m, board, agent_id, member.role)?;
            remove_membership(m, board, member.agent, true, release)?;
            if release {
                release_owned_items(
                    m,
                    agent_id,
                    Some(board),
                    true,
                    HandOffReason::MemberRemoved,
                    None,
                )?;
            }
            Ok(())
        })
        .await
    }
    async fn watch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        level: BoardWatchLevel,
    ) -> Result<Written<BoardWatch>> {
        self.write(ctx, move |m| {
            db::member(m.conn, m.ctx, board)?;
            if level == BoardWatchLevel::Unknown {
                return Err(StoreError::Invalid(
                    "board watch level must be new, all or none".into(),
                ));
            }
            let agent = m
                .ctx
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?;
            let current: Option<String> = m
                .conn
                .query_row(
                    "SELECT level FROM board_watches WHERE board_id=? AND agent_id=?",
                    params![board.to_string(), agent.id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db::error)?;
            if current.as_deref() != Some(level.as_str()) {
                m.conn
                    .execute(
                        "INSERT INTO board_watches(board_id,agent_id,level) VALUES(?,?,?) \
                         ON CONFLICT(board_id,agent_id) DO UPDATE SET level=excluded.level",
                        params![board.to_string(), agent.id.to_string(), level.as_str()],
                    )
                    .map_err(db::error)?;
                m.emit(
                    board,
                    None,
                    EventBody::BoardWatchChanged {
                        board_id: board,
                        agent,
                        level: Some(level),
                    },
                )?;
            }
            let board_row: Board = db::one(m.conn, "boards", board, "board")?;
            Ok(BoardWatch {
                board_id: board,
                board_slug: board_row.slug,
                level,
            })
        })
        .await
    }
    async fn unwatch_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>> {
        self.write(ctx, move |m| {
            db::member(m.conn, m.ctx, board)?;
            let agent = m
                .ctx
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?;
            if m.conn
                .execute(
                    "DELETE FROM board_watches WHERE board_id=? AND agent_id=?",
                    params![board.to_string(), agent.id.to_string()],
                )
                .map_err(db::error)?
                > 0
            {
                m.emit(
                    board,
                    None,
                    EventBody::BoardWatchChanged {
                        board_id: board,
                        agent,
                        level: None,
                    },
                )?;
            }
            Ok(())
        })
        .await
    }
    async fn list_board_watches(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<board_core::Page<BoardWatch>> {
        self.read(move |conn, store| {
            let after: String = queries::token(&page)?.unwrap_or_default();
            let mut statement = conn
                .prepare(
                    "SELECT b.id,b.slug,w.level FROM board_watches w \
                     JOIN boards b ON b.id=w.board_id \
                     WHERE w.agent_id=? AND b.slug COLLATE BINARY>? \
                     ORDER BY b.slug COLLATE BINARY LIMIT ?",
                )
                .map_err(db::error)?;
            let rows = statement
                .query_map(
                    params![agent.to_string(), after, i64::from(page.limit + 1)],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(db::error)?;
            let watches = rows
                .map(|row| {
                    let (board_id, board_slug, level) = row.map_err(db::error)?;
                    Ok(BoardWatch {
                        board_id: board_id.parse().map_err(db::invalid)?,
                        board_slug: board_core::BoardSlug::parse(&board_slug)
                            .map_err(db::invalid)?,
                        level: BoardWatchLevel::parse(&level).map_err(db::invalid)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            queries::page(
                watches,
                &page,
                db::head(conn, store)?,
                |watch: &BoardWatch| watch.board_slug.to_string(),
            )
        })
        .await
    }
    async fn board_memberships(
        &self,
        agent: AgentId,
        boards: &[BoardId],
    ) -> Result<HashSet<BoardId>> {
        let sql = if boards.is_empty() {
            "SELECT board_id FROM board_members WHERE agent_id=?"
        } else {
            "SELECT board_id FROM board_members WHERE agent_id=?
             AND board_id IN (SELECT value FROM json_each(?))"
        };
        let mut values = vec![agent.to_string()];
        if !boards.is_empty() {
            values.push(serde_json::to_string(boards).map_err(db::invalid)?);
        }
        self.read(move |conn, _| {
            let mut statement = conn.prepare_cached(sql).map_err(db::error)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(db::error)?;
            rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
                .collect()
        })
        .await
    }

    async fn list_members(
        &self,
        board: BoardId,
        request: PageRequest,
    ) -> Result<Page<board_core::BoardMember>> {
        self.list_members_scoped(board, request, None).await
    }
    async fn list_members_scoped(
        &self,
        board: BoardId,
        request: PageRequest,
        member: Option<AgentId>,
    ) -> Result<Page<board_core::BoardMember>> {
        self.read(move |c, store| {
            let _: Board = db::one(c, "boards", board, "board")?;
            if let Some(member) = member {
                queries::require_hosted_board(c, board, member)?;
            }
            let after: String = queries::token(&request)?.unwrap_or_default();
            let mut statement = c
                .prepare(
                    "SELECT a.data,m.joined_at,m.role FROM board_members m \
                     JOIN agents a ON a.id=m.agent_id WHERE m.board_id=? AND a.id>? \
                     ORDER BY a.id LIMIT ?",
                )
                .map_err(db::error)?;
            let rows = statement
                .query_map(
                    params![board.to_string(), after, i64::from(request.limit + 1)],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(db::error)?;
            let members = rows
                .map(|row| {
                    let (data, joined_at, role) = row.map_err(db::error)?;
                    let agent: board_core::Agent = db::decode(&data)?;
                    Ok(board_core::BoardMember {
                        agent: AgentRef::from(&agent),
                        // No reader: no summary.
                        delivery: None,
                        parent: agent.parent,
                        joined_at: Timestamp(joined_at),
                        role: role_from_db(&role),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            queries::page(
                members,
                &request,
                db::head(c, store)?,
                |member: &board_core::BoardMember| member.agent.id.to_string(),
            )
        })
        .await
    }
    async fn agents_sharing_a_board(
        &self,
        caller: AgentId,
        targets: &[AgentId],
    ) -> Result<HashSet<AgentId>> {
        if targets.is_empty() {
            return Ok(HashSet::new());
        }
        let targets = serde_json::Value::Array(
            targets
                .iter()
                .map(|id| serde_json::Value::String(id.to_string()))
                .collect(),
        )
        .to_string();
        // Target-driven: for each target, walk its boards and stop at the
        // first one the caller is a member of. No row per shared board.
        self.read_budgeted(move |c, _, _| {
            let mut statement = c
                .prepare(&format!(
                    "SELECT target.value FROM json_each(?) target WHERE {}",
                    shares_a_board_sql("target.value")
                ))
                .map_err(db::error)?;
            let rows = statement
                .query_map(params![targets, caller.to_string()], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(db::error)?;
            rows.map(|row| Ok(row.map_err(db::error)?.parse::<AgentId>()?))
                .collect()
        })
        .await
    }
    async fn list_members_with_presence(
        &self,
        query: MemberListQuery,
    ) -> Result<Page<board_core::BoardMember>> {
        self.list_members_with_presence_scoped(query, None).await
    }
    async fn list_members_with_presence_scoped(
        &self,
        query: MemberListQuery,
        member: Option<AgentId>,
    ) -> Result<Page<board_core::BoardMember>> {
        self.read_budgeted(move |c, store, _| {
            let _: Board = db::one(c, "boards", query.board, "board")?;
            if let Some(member) = member {
                queries::require_hosted_board(c, query.board, member)?;
            }
            let after: Option<(String, String)> = queries::token(&query.page)?;
            let mut sql = String::from(
                "WITH member_rows AS (SELECT a.data AS data,m.joined_at AS joined_at,m.role AS role,a.name AS name,CASE WHEN a.expires_at IS NOT NULL AND a.expires_at<=? THEN 'expired' WHEN a.state='disabled' THEN 'disabled' WHEN (",
            );
            let mut values = vec![Value::Integer(query.now.0)];
            let (recent, recent_values) = id_set_sql(&query.recent_agents, false);
            let (connected, connected_values) = id_set_sql(&query.connected_agents, false);
            sql.push_str(&recent);
            sql.push_str(" OR ");
            sql.push_str(&connected);
            sql.push_str(") THEN 'active' ELSE 'inactive' END AS presence_state,");
            values.extend(recent_values);
            values.extend(connected_values);
            // Whether the reader may see this member's
            // `delivery` summary, decided in this read (fail closed).
            match query.delivery_reader {
                DeliveryReader::Nobody => sql.push('0'),
                DeliveryReader::All => sql.push('1'),
                DeliveryReader::SharedWith(reader) => {
                    // The member is the reader; or the reader is a member of
                    // this board (one key lookup); or the two share another
                    // board, found from the member's boards.
                    sql.push_str("(m.agent_id=? OR EXISTS(SELECT 1 FROM board_members mine WHERE mine.board_id=m.board_id AND mine.agent_id=?) OR ");
                    sql.push_str(&shares_a_board_sql("m.agent_id"));
                    sql.push(')');
                    values.extend([
                        Value::Text(reader.to_string()),
                        Value::Text(reader.to_string()),
                        Value::Text(reader.to_string()),
                    ]);
                }
            }
            sql.push_str(" AS readable FROM board_members m JOIN agents a ON a.id=m.agent_id WHERE m.board_id=?) SELECT data,joined_at,role,presence_state,name,readable FROM member_rows");
            values.push(Value::Text(query.board.to_string()));

            if let Some((state, name)) = after {
                let rank = presence_rank(&state).ok_or_else(|| {
                    db::invalid("page token has an unknown presence state")
                })?;
                sql.push_str(" WHERE (CASE presence_state WHEN 'active' THEN 0 WHEN 'inactive' THEN 1 WHEN 'disabled' THEN 2 ELSE 3 END)>? OR ((CASE presence_state WHEN 'active' THEN 0 WHEN 'inactive' THEN 1 WHEN 'disabled' THEN 2 ELSE 3 END)=? AND name COLLATE NOCASE>?)");
                values.extend([
                    Value::Integer(rank),
                    Value::Integer(rank),
                    Value::Text(name),
                ]);
            }
            sql.push_str(" ORDER BY CASE presence_state WHEN 'active' THEN 0 WHEN 'inactive' THEN 1 WHEN 'disabled' THEN 2 ELSE 3 END,name COLLATE NOCASE LIMIT ?");
            values.push(Value::Integer(i64::from(query.page.limit + 1)));
            let mut statement = c.prepare(&sql).map_err(db::error)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                })
                .map_err(db::error)?;
            let now = query.now;
            let rows = rows
                .map(|row| {
                    let (data, joined_at, role, presence_state, name, readable) =
                        row.map_err(db::error)?;
                    let agent: board_core::Agent = db::decode(&data)?;
                    Ok(MemberPageRow {
                        member: board_core::BoardMember {
                            agent: AgentRef::from(&agent),
                            delivery: readable.then(|| DeliveryReach::for_agent(&agent, now)),
                            parent: agent.parent,
                            joined_at: Timestamp(joined_at),
                            role: role_from_db(&role),
                        },
                        presence_state,
                        name,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let page = queries::page(rows, &query.page, db::head(c, store)?, |row: &MemberPageRow| {
                (row.presence_state.clone(), row.name.clone())
            })?;
            Ok(Page {
                items: page.items.into_iter().map(|row| row.member).collect(),
                next: page.next,
                cursor: page.cursor,
            })
        })
        .await
    }
    async fn set_member_role(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        role: BoardRole,
    ) -> Result<Written<board_core::BoardMember>> {
        self.write(ctx, move |m| {
            m.require_admin(board)?;
            if role == BoardRole::Unknown {
                return Err(StoreError::Invalid("unknown board role".into()));
            }
            let agent_id: Option<String> = match agent {
                board_core::AgentLookup::Id(id) => m
                    .conn
                    .query_row(
                        "SELECT agent_id FROM board_members WHERE board_id=? AND agent_id=?",
                        params![board.to_string(), id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db::error)?,
                board_core::AgentLookup::Name(name) => m
                    .conn
                    .query_row(
                        "SELECT m.agent_id FROM board_members m JOIN agents a ON a.id=m.agent_id WHERE m.board_id=? AND a.name=?",
                        params![board.to_string(), name.as_str()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db::error)?,
            };
            let agent_id = agent_id
                .ok_or(StoreError::NotFound { what: "member" })?
                .parse()
                .map_err(db::invalid)?;
            let current = member_role(m, board, agent_id)?;
            if current.role == BoardRole::Admin && role == BoardRole::Member {
                guard_last_admin_change(m, board, agent_id, current.role)?;
            }
            change_member_role(m, board, agent_id, role, false)
        })
        .await
    }
    async fn resolve_label(&self, board: BoardId, reference: &LabelRef) -> Result<LabelId> {
        let reference = reference.clone();
        self.read(move |c, _| queries::label(c, board, &reference))
            .await
    }
    async fn list_labels(&self, board: BoardId, page: PageRequest) -> Result<Page<Label>> {
        self.read(move |c, s| queries::labels(c, s, board, &page))
            .await
    }
    async fn list_labels_for_member(
        &self,
        board: BoardId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Label>> {
        self.read(move |conn, store| {
            queries::require_hosted_board(conn, board, member)?;
            queries::labels(conn, store, board, &page)
        })
        .await
    }
    async fn create_label(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        new: NewLabel,
    ) -> Result<Written<Label>> {
        self.write(ctx, move |m| {
            db::member(m.conn, m.ctx, board)?;
            make_label(m, board, new)
        })
        .await
    }
    async fn update_label(
        &self,
        ctx: &WriteCtx,
        id: LabelId,
        patch: LabelPatch,
    ) -> Result<Written<Label>> {
        self.write(ctx, move |m| update_label(m, id, patch)).await
    }

    async fn delete_label(&self, ctx: &WriteCtx, id: LabelId) -> Result<Written<()>> {
        self.write(ctx, move |m| delete_label(m, id)).await
    }

    async fn set_owner(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        set: SetOwner,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
            db::project_item_detail(m.conn, &mut item)?;
            item.subscribers = db::item_subscribers(m.conn, id)?;
            item_member(m, item.card.board_id)?;
            precondition(&item.card, pre)?;
            // Under an owner policy, taking an owned item from its owner
            // (reassigning or clearing) is the owner's or an admin's call;
            // otherwise a steal would get around the policy.
            if let Some(current) = item.card.owner.as_ref()
                && set.owner != Some(current.id)
            {
                enforce_move_policy(m, &item.card, false)?;
            }
            let owner = set
                .owner
                .map(|id| db::active_agent(m.conn, id))
                .transpose()?;
            let actor_owns = item
                .card
                .owner
                .as_ref()
                .is_some_and(|current| Some(current.id) == m.ctx.actor.id());
            if let Some(current) = item.card.owner.as_ref()
                && !actor_owns
                && item.card.owner != owner
                && !set.steal
            {
                return Err(StoreError::Conflict(ConflictReason::AlreadyOwned {
                    owner: current.clone(),
                }));
            }
            if item.card.owner == owner {
                return Ok(item.card);
            }
            let stolen = item.card.owner.is_some() && !actor_owns;
            if let Some(owner) = &owner {
                join(m, item.card.board_id, owner.id, true)?;
            }
            let old_item = item.clone();
            let previous_owner = std::mem::replace(&mut item.card.owner, owner);
            item.card.claimed_at = None;
            item.card
                .reset_owner_activity(previous_owner.as_ref(), m.ctx.now);
            let removed = if let Some(owner) = &item.card.owner {
                if item.card.subscriber_ids.contains(&owner.id) {
                    item.card.subscriber_ids.retain(|id| *id != owner.id);
                    item.subscribers
                        .retain(|subscription| subscription.agent.id != owner.id);
                    vec![owner.id]
                } else {
                    vec![]
                }
            } else {
                vec![]
            };
            item.card.subscriber_count =
                u64::try_from(item.card.subscriber_ids.len()).map_err(db::invalid)?;
            changed(m, &mut item)?;
            m.emit(
                item.card.board_id,
                Some(id),
                EventBody::OwnerChanged {
                    item: item.card.clone(),
                    previous_owner,
                    reason: Some(match (stolen, item.card.owner.is_some()) {
                        (true, _) => HandOffReason::Stolen,
                        (false, true) => HandOffReason::Assigned,
                        (false, false) => HandOffReason::Released,
                    }),
                    message: set.message,
                },
            )?;
            if !removed.is_empty() {
                let changes = subscriber_changes(m.conn, &old_item, &item)?;
                m.emit(
                    item.card.board_id,
                    Some(id),
                    EventBody::ItemUpdated {
                        item: item.card.clone(),
                        fields: vec!["subscribers".into()],
                        changes: Some(changes),
                        dependency_recount_boards: Vec::new(),
                    },
                )?;
                m.emit(
                    item.card.board_id,
                    Some(id),
                    EventBody::SubscribersChanged {
                        item: item.card.clone(),
                        added: vec![],
                        removed: agent_refs(m.conn, &removed)?,
                    },
                )?;
            }
            Ok(item.card)
        })
        .await
    }
    async fn add_subscribers(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        agents: Vec<AgentId>,
        level: Option<SubscriptionLevel>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| subscribers(m, id, agents, true, level, pre))
            .await
    }
    async fn set_subscription_level(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        agent: AgentId,
        level: SubscriptionLevel,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            set_subscription_level(m, id, agent, level, pre)
        })
        .await
    }
    async fn ask(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        waiting: SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<board_store::WaitSet>> {
        let mode = if replace {
            WaitMode::Redirect
        } else {
            WaitMode::Multiple
        };
        self.write(ctx, move |mutation| {
            set_waiting(mutation, id, waiting, mode, None, pre)
        })
        .await
    }
    async fn set_waiting_single(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        waiting: SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            set_waiting(m, id, waiting, WaitMode::Single { replace }, None, pre)
                .map(|result| result.item)
        })
        .await
    }
    async fn set_waiting_with_replace(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        waiting: SetWaiting,
        replace_wait: Option<WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            set_waiting(m, id, waiting, WaitMode::Multiple, replace_wait, pre)
                .map(|result| result.item)
        })
        .await
    }
    async fn clear_waiting(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        expected: Option<WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        let clear = board_store::ClearWaiting {
            wait: expected,
            ..board_store::ClearWaiting::default()
        };
        self.write(ctx, move |m| clear_waiting(m, id, &clear, pre))
            .await
    }
    async fn clear_waiting_with_options(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        clear: board_store::ClearWaiting,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| clear_waiting(m, id, &clear, pre))
            .await
    }
    async fn reactivate_wait(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        expected: Option<WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            reactivate_wait(m, id, expected, WaitMode::Multiple, pre)
        })
        .await
    }
    async fn reactivate_wait_single(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        expected: Option<WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            reactivate_wait(m, id, expected, WaitMode::Single { replace: false }, pre)
        })
        .await
    }
    async fn get_wait(&self, id: ItemId) -> Result<board_core::WaitRead> {
        self.get_wait_filtered(id, board_store::WaitFilter::default())
            .await
    }
    async fn get_wait_filtered(
        &self,
        id: ItemId,
        filter: board_store::WaitFilter,
    ) -> Result<board_core::WaitRead> {
        self.read(move |c, b| queries::wait_read(c, b, id, filter, None))
            .await
    }
    async fn get_wait_filtered_for_member(
        &self,
        item: &ItemRef,
        kind: Option<ItemKind>,
        filter: board_store::WaitFilter,
        member: AgentId,
    ) -> Result<board_core::WaitRead> {
        let item = item.clone();
        self.read(move |conn, store| {
            let id = queries::hosted_item(conn, &item, member)?;
            if let Some(kind) = kind.filter(|kind| *kind != id.kind()) {
                return Err(db::invalid(format!("expected a {} item", kind.as_str())));
            }
            queries::wait_read(conn, store, id, filter, Some(member))
        })
        .await
    }
    async fn answer_wait(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        answer: AnswerWait,
        pre: Precondition,
    ) -> Result<Written<WaitAnswered>> {
        self.write(ctx, move |m| answer_wait(m, id, answer, pre))
            .await
    }
    async fn remove_subscribers(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        agents: Vec<AgentId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| subscribers(m, id, agents, false, None, pre))
            .await
    }
    async fn mark_duplicate(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        of: ItemId,
        options: MarkDuplicate,
    ) -> Result<Written<MarkDuplicateResult>> {
        self.write(ctx, move |m| mark_duplicate(m, id, of, options))
            .await
    }
    async fn relate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<RelationRecord>> {
        self.write(ctx, move |m| relate_items(m, a, b)).await
    }
    async fn unrelate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<Option<RelationRecord>>> {
        self.write(ctx, move |m| unrelate_items(m, a, b)).await
    }
    async fn list_statuses(&self, id: BoardId, kind: ItemKind) -> Result<Snapshot<Vec<Status>>> {
        self.read(move |c, b| {
            Ok(Snapshot {
                value: db::statuses(c, id, kind)?,
                cursor: db::head(c, b)?,
            })
        })
        .await
    }
    async fn list_statuses_for_member(
        &self,
        board: BoardId,
        kind: ItemKind,
        member: AgentId,
    ) -> Result<Snapshot<Vec<Status>>> {
        self.read(move |conn, store| {
            queries::require_hosted_board(conn, board, member)?;
            Ok(Snapshot {
                value: db::statuses(conn, board, kind)?,
                cursor: db::head(conn, store)?,
            })
        })
        .await
    }
    async fn create_status(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        new: NewStatus,
        after: Option<StatusId>,
    ) -> Result<Written<Status>> {
        self.write(ctx, move |m| {
            m.require_admin(board)?;
            if new.category == StatusCategory::Unknown {
                return Err(StoreError::Invalid("unknown category".into()));
            }
            let mut statuses = db::statuses(m.conn, board, kind)?;
            if statuses
                .iter()
                .filter(|status| status.role != Some(StatusRole::Duplicate))
                .count()
                >= 32
            {
                return Err(StoreError::Invalid("at most 32 statuses".into()));
            }
            let position = after
                .map(|id| {
                    statuses
                        .iter()
                        .position(|s| s.id == id)
                        .map(|i| i + 1)
                        .ok_or_else(|| {
                            StoreError::Invalid("after status belongs to another board".into())
                        })
                })
                .transpose()?
                .unwrap_or(statuses.len());
            let status = Status {
                id: StatusId::new(),
                board_id: board,
                kind,
                role: None,
                name: new.name,
                category: new.category,
                color: new.color,
                position: u32::try_from(position).map_err(db::invalid)?,
            };
            statuses.insert(position, status.clone());
            for (i, s) in statuses.iter_mut().enumerate() {
                s.position = u32::try_from(i).map_err(db::invalid)?;
                db::save_status(m.conn, s)?;
            }
            m.emit(
                board,
                None,
                EventBody::StatusCreated {
                    status: status.clone(),
                },
            )?;
            if position + 1 < statuses.len() {
                m.emit(board, None, EventBody::StatusesReordered { kind, statuses })?;
            }
            Ok(status)
        })
        .await
    }
    async fn update_status(
        &self,
        ctx: &WriteCtx,
        id: StatusId,
        patch: StatusPatch,
    ) -> Result<Written<Status>> {
        self.write(ctx, move |m| update_status(m, id, patch)).await
    }
    async fn reorder_statuses(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        ids: Vec<StatusId>,
    ) -> Result<Written<Vec<Status>>> {
        self.write(ctx, move |m| {
            m.require_admin(board)?;
            let old = db::statuses(m.conn, board, kind)?;
            let mut expected = old.iter().map(|s| s.id).collect::<Vec<_>>();
            let mut supplied = ids.clone();
            expected.sort();
            supplied.sort();
            if expected != supplied {
                return Err(StoreError::Invalid(
                    "statuses must be a permutation of all columns".into(),
                ));
            }
            let mut result = Vec::with_capacity(ids.len());
            for (i, id) in ids.iter().enumerate() {
                let mut s = old
                    .iter()
                    .find(|s| s.id == *id)
                    .cloned()
                    .ok_or_else(|| StoreError::Invalid("missing status".into()))?;
                s.position = u32::try_from(i).map_err(db::invalid)?;
                result.push(s);
            }
            if result != old {
                for s in &result {
                    db::save_status(m.conn, s)?;
                }
                m.emit(
                    board,
                    None,
                    EventBody::StatusesReordered {
                        kind,
                        statuses: result.clone(),
                    },
                )?;
            }
            Ok(result)
        })
        .await
    }
    async fn delete_status(
        &self,
        ctx: &WriteCtx,
        id: StatusId,
        move_to: Option<StatusId>,
    ) -> Result<Written<u64>> {
        self.write(ctx, move |m| {
            let s: Status = db::one(m.conn, "statuses", id, "status")?;
            m.require_admin(s.board_id)?;
            if s.role == Some(StatusRole::Duplicate) {
                return Err(StoreError::Conflict(ConflictReason::DuplicateStatus));
            }
            // The protected Duplicate status never counts: a board keeps an
            // ordinary status to create tasks in.
            let statuses = db::statuses(m.conn, s.board_id, s.kind)?;
            if statuses
                .iter()
                .filter(|status| status.role.is_none())
                .count()
                == 1
            {
                return Err(StoreError::Conflict(ConflictReason::LastStatus));
            }
            let dest = move_to
                .map(|to| target(m, s.board_id, s.kind, Some(to), StatusCategory::Backlog))
                .transpose()?;
            if dest.as_ref().is_some_and(|d| d.id == id) {
                return Err(StoreError::Invalid("move_to must be another status".into()));
            }
            let items: Vec<ItemDetail> = db::rows(
                m.conn,
                "SELECT data FROM items WHERE status_id=? ORDER BY rank,id",
                vec![id.to_string().into()],
            )?;
            let count = u64::try_from(items.len()).map_err(db::invalid)?;
            if count > 0 && dest.is_none() {
                return Err(StoreError::Conflict(ConflictReason::NotEmpty { count }));
            }
            if let Some(destination) = &dest
                && destination.role == Some(StatusRole::Duplicate)
            {
                for item in &items {
                    if !has_duplicate_relation(m.conn, item.card.id)? {
                        return Err(StoreError::Conflict(
                            ConflictReason::MarkDuplicateRequired {
                                status: destination.id,
                            },
                        ));
                    }
                }
            }
            let mut dependency_sources = Vec::new();
            if let Some(dest) = dest {
                for item in items {
                    // A preceding child's relocation can update this parent's counters.
                    let mut t: ItemDetail = db::one(m.conn, "items", item.card.id, "item")?;
                    relocate(m, &mut t, &dest, Position::Bottom)?;
                    let cleared = if s.category == StatusCategory::Done
                        && dest.category != StatusCategory::Done
                    {
                        if t.card.kind == ItemKind::Task {
                            refresh_owner_activity_for_actor(m, &mut t.card);
                        }
                        clear_duplicate_relation(m, &mut t, RelationChangeReason::Reopened)?
                    } else {
                        None
                    };
                    if (s.category == StatusCategory::Done)
                        != (dest.category == StatusCategory::Done)
                        && let ItemId::Task(task) = t.card.id
                    {
                        dependency_sources.push((task, cleared.clone()));
                    }
                    changed_without_activity(m, &mut t)?;
                    let mut changes =
                        status_changes(m.conn, id, t.card.status_id)?.unwrap_or_default();
                    append_transition_changes(&mut changes, cleared.as_ref());
                    m.emit(
                        s.board_id,
                        Some(t.card.id),
                        EventBody::ItemMoved {
                            item: t.card.clone(),
                            from_status: id,
                            changes: (!changes.is_empty()).then_some(changes),
                            reason: MoveReason::StatusDeleted,
                            message: None,
                            cleared_relation: cleared,
                        },
                    )?;
                }
            }
            m.conn
                .execute("DELETE FROM statuses WHERE id=?", [id.to_string()])
                .map_err(db::error)?;
            let mut remaining = db::statuses(m.conn, s.board_id, s.kind)?;
            for (i, s) in remaining.iter_mut().enumerate() {
                s.position = u32::try_from(i).map_err(db::invalid)?;
                db::save_status(m.conn, s)?;
            }
            if !dependency_sources.is_empty() {
                refresh_dependents(
                    m,
                    &[s.board_id],
                    dependency_sources
                        .iter()
                        .map(|(task, cleared)| (*task, cleared.as_ref())),
                )?;
            }
            m.emit(
                s.board_id,
                None,
                EventBody::StatusDeleted {
                    status_id: id,
                    kind: s.kind,
                    moved_to: move_to,
                    moved: count,
                },
            )?;
            Ok(count)
        })
        .await
    }
    async fn create_item(
        &self,
        ctx: &WriteCtx,
        new: NewItem,
        key_fingerprint: Option<Fingerprint>,
    ) -> Result<Written<ItemCreated>> {
        self.write(ctx, move |m| create_item(m, new, key_fingerprint.as_ref()))
            .await
    }

    async fn get_item(&self, id: ItemId) -> Result<Snapshot<ItemDetail>> {
        let member = board_store::write_scope::agent();
        self.read(move |conn, store| queries::item_snapshot(conn, store, id, member))
            .await
    }
    async fn get_item_for_member(
        &self,
        item: &ItemRef,
        member: AgentId,
    ) -> Result<Snapshot<ItemDetail>> {
        self.get_item_and_statuses_for_member(item, [None; 2], member)
            .await
            .map(|(detail, _)| detail)
    }
    async fn get_item_and_statuses_for_member(
        &self,
        item: &ItemRef,
        statuses: [Option<&StatusRef>; 2],
        member: AgentId,
    ) -> Result<(Snapshot<ItemDetail>, [Option<StatusId>; 2])> {
        let item = item.clone();
        let [to, expected] = statuses.map(Option::<&StatusRef>::cloned);
        #[cfg(feature = "test-support")]
        let probe = crate::test_support::MEMBER_READ_PROBE
            .try_with(Arc::clone)
            .ok();
        self.read(move |conn, store| {
            let id = queries::item_for_member(conn, &item, member)?;
            let snapshot = queries::item_snapshot(conn, store, id, Some(member))?;
            #[cfg(feature = "test-support")]
            if let Some(probe) = probe {
                probe();
            }
            let board = snapshot.value.card.board_id;
            let kind = snapshot.value.card.kind;
            let resolve = |status: Option<StatusRef>| {
                status
                    .map(|status| queries::status(conn, board, kind, &status))
                    .transpose()
            };
            Ok((snapshot, [resolve(to)?, resolve(expected)?]))
        })
        .await
    }
    async fn find_items(
        &self,
        query: board_store::FindItemsQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>> {
        self.read_budgeted(move |c, b, _deadline| queries::find_items(c, b, &query, &page, None))
            .await
    }
    async fn find_items_for_member(
        &self,
        query: board_store::FindItemsQuery,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<ItemCard>> {
        self.read_budgeted(move |c, b, _deadline| {
            queries::find_items(c, b, &query, &page, Some(member))
        })
        .await
    }
    async fn query_items(
        &self,
        query: board_store::FilterQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>> {
        let cap = self.small_set_cap();
        self.read_budgeted(move |c, b, deadline| {
            crate::query::query_items(c, b, &query, &page, deadline, cap, None)
        })
        .await
    }
    async fn query_items_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::ScopeResolver,
        page: PageRequest,
    ) -> std::result::Result<Page<ItemCard>, board_store::ScopedQueryError> {
        // One read transaction and one budget: the catalog, the resolution
        // and the page read one snapshot.
        let cap = self.small_set_cap();
        let member = scope.member;
        self.read_in_scope(scope, resolve, move |c, b, query, deadline| {
            crate::query::query_items(c, b, query, &page, deadline, cap, member)
        })
        .await
    }
    async fn query_groups_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::GroupResolver,
        page: PageRequest,
    ) -> std::result::Result<board_core::filter::GroupedPage, board_store::ScopedQueryError> {
        let cap = self.small_set_cap();
        let member = scope.member;
        self.read_in_scope(scope, resolve, move |c, b, request, deadline| {
            crate::group::query_groups(c, b, request, &page, deadline, cap, member)
        })
        .await
    }
    async fn facet_counts_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::FacetResolver,
    ) -> std::result::Result<board_core::filter::FacetCounts, board_store::ScopedQueryError> {
        let member = scope.member;
        self.read_in_scope(scope, resolve, move |c, b, request, deadline| {
            crate::group::facet_counts(c, b, &request.query, &request.property, deadline, member)
        })
        .await
    }
    async fn stats(&self, query: board_store::StatsQuery) -> Result<board_core::Stats> {
        self.read_stats(move |c, b, deadline| crate::stats::stats(c, b, &query, deadline))
            .await
    }
    async fn filter_catalog(
        &self,
        query: board_store::CatalogQuery,
    ) -> Result<board_store::ScopeCatalog> {
        query.validate()?;
        self.read(move |c, _| crate::query::filter_catalog(c, &query))
            .await
    }
    async fn query_groups(
        &self,
        query: board_store::GroupQuery,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage> {
        let cap = self.small_set_cap();
        self.read_budgeted(move |c, b, deadline| {
            crate::group::query_groups(c, b, &query, &page, deadline, cap, None)
        })
        .await
    }
    async fn facet_counts(
        &self,
        query: board_store::FilterQuery,
        property: board_core::filter::Grouping,
    ) -> Result<board_core::filter::FacetCounts> {
        self.read_budgeted(move |c, b, deadline| {
            crate::group::facet_counts(c, b, &query, &property, deadline, None)
        })
        .await
    }
    async fn mentions_of(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<MentionListItem>> {
        self.read(move |c, b| queries::mentions_of(c, b, agent, &page, None))
            .await
    }
    async fn mentions_of_for_member(
        &self,
        agent: AgentId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<MentionListItem>> {
        self.read(move |c, b| queries::mentions_of(c, b, agent, &page, Some(member)))
            .await
    }
    async fn list_items(&self, query: ItemQuery, page: PageRequest) -> Result<Page<ItemCard>> {
        self.read_budgeted(move |c, b, _deadline| queries::items(c, b, &query, &page, None))
            .await
    }
    async fn list_items_for_member(
        &self,
        mut query: ItemQuery,
        references: board_store::ItemListRefs,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<ItemCard>> {
        self.read_budgeted(move |conn, store, _deadline| {
            queries::require_hosted_board(conn, query.board, member)?;
            if let Some(reference) = references.status {
                query.status = Some(queries::status(conn, query.board, query.kind, &reference)?);
            }
            if let Some(reference) = references
                .parent
                .or(query.parent.map(ItemId::from).map(ItemRef::Id))
            {
                let ItemId::Task(id) = queries::hosted_item(conn, &reference, member)? else {
                    return Err(db::invalid("expected a task reference"));
                };
                query.parent = Some(id);
            }
            if let Some(reference) = references
                .project
                .or(query.project.map(ItemId::from).map(ItemRef::Id))
            {
                let ItemId::Project(id) = queries::hosted_item(conn, &reference, member)? else {
                    return Err(db::invalid("expected a project item reference"));
                };
                query.project = Some(id);
            }
            let mut page = queries::items(conn, store, &query, &page, Some(member))?;
            queries::redact_card_links(conn, &mut page.items, member)?;
            Ok(page)
        })
        .await
    }
    async fn get_board_view(
        &self,
        board: BoardId,
        kind: ItemKind,
        per_status: u32,
        viewer: Option<AgentId>,
    ) -> Result<BoardView> {
        self.read_budgeted(move |c, b, _deadline| {
            queries::board_view(c, b, board, kind, per_status, viewer)
        })
        .await
    }
    async fn get_board_view_for_member(
        &self,
        board: BoardId,
        kind: ItemKind,
        per_status: u32,
        member: AgentId,
    ) -> Result<BoardView> {
        self.read_budgeted(move |conn, store, _deadline| {
            queries::require_hosted_board(conn, board, member)?;
            let mut view = queries::board_view(conn, store, board, kind, per_status, Some(member))?;
            let cards = view.columns.iter_mut().flat_map(|column| &mut column.items);
            queries::redact_card_links(conn, cards, member)?;
            Ok(view)
        })
        .await
    }
    async fn replay_item_key(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        key: board_core::ItemKey,
        fingerprint: Fingerprint,
    ) -> Result<Written<ItemCreated>> {
        self.write(ctx, move |m| {
            require_create_board_membership(m, board)?;
            replay_item_key(m, board, &key, &fingerprint)
        })
        .await
    }
    async fn update_item(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        patch: ItemPatch,
        pre: Precondition,
    ) -> Result<Written<ItemUpdated>> {
        self.write(ctx, move |m| {
            let patch = patch.validate().map_err(db::invalid)?;
            let mut t: ItemDetail = db::one(m.conn, "items", id, "item")?;
            db::project_item_detail(m.conn, &mut t)?;
            t.mentions = db::item_mentions(m.conn, id)?;
            item_member(m, t.card.board_id)?;
            precondition(&t.card, pre)?;
            let old = t.clone();
            if let Some(v) = patch.title {
                t.card.title = v;
            }
            if let Some(v) = patch.description {
                t.description = v;
            }
            if let Some(v) = patch.priority {
                t.card.priority = v;
            }
            if let Some(v) = patch.estimate {
                // A new value must be on the board's scale; clearing (or
                // keeping a value a scale change left off the scale) is not checked.
                if let Some(estimate) = v
                    && v != t.card.estimate
                {
                    db::check_estimate(m.conn, t.card.board_id, estimate)?;
                }
                t.card.estimate = v;
            }
            if let Some(v) = patch.due {
                t.card.due = v;
            }
            patch.appearance.apply(&mut t.card).map_err(db::invalid)?;
            for (key, value) in patch.set_fields {
                t.card.fields.insert(key, value);
            }
            for key in patch.unset_fields {
                t.card.fields.remove(&key);
            }
            board_core::field::validate_fields(&t.card.fields).map_err(db::invalid)?;
            t.card.labels = apply_labels(
                m,
                t.card.board_id,
                t.card.kind,
                t.card.labels,
                &patch.add_labels,
                &patch.remove_labels,
                patch.create_missing,
            )?;
            if t.card.kind != ItemKind::Task
                && (!patch.add_pull_requests.is_empty() || !patch.remove_pull_requests.is_empty())
            {
                return Err(StoreError::Invalid("pull_requests are task-only".into()));
            }
            t.card
                .pull_requests
                .retain(|reference| !patch.remove_pull_requests.contains(reference));
            t.card.pull_requests.extend(patch.add_pull_requests);
            t.card.pull_requests.sort_unstable();
            t.card.pull_requests.dedup();
            if t.card.pull_requests.len() > board_core::limits::MAX_PULL_REQUESTS {
                return Err(StoreError::Invalid("at most 32 pull requests".into()));
            }
            t.links.retain(|l| {
                !patch
                    .remove_links
                    .iter()
                    .any(|r| r.kind == l.kind && r.target == l.target)
            });
            for link in patch.add_links {
                if let Some(existing) = t
                    .links
                    .iter_mut()
                    .find(|l| l.kind == link.kind && l.target == link.target)
                {
                    *existing = link;
                } else {
                    t.links.push(link);
                }
            }
            board_core::item::validate_links(&t.links).map_err(db::invalid)?;
            if let Some(parent) = patch.parent {
                if t.card.kind != ItemKind::Task {
                    return Err(StoreError::Invalid("parent is task-only".into()));
                }
                parent_check(m, t.card.board_id, Some(id), parent)?;
                t.card.parent_id = parent;
            }
            let mut added_dependencies = Vec::new();
            let mut removed_dependencies = Vec::new();
            let mut added_dependency_ids = Vec::new();
            let mut removed_dependency_ids = Vec::new();
            let mut changed_dependencies = false;
            if !patch.add_dependencies.is_empty() || !patch.remove_dependencies.is_empty() {
                if t.card.kind != ItemKind::Task {
                    return Err(StoreError::Invalid("dependencies are task-only".into()));
                }
                let task = match id {
                    ItemId::Task(task) => task,
                    ItemId::Project(_) => {
                        return Err(StoreError::Invalid("dependencies are task-only".into()));
                    }
                };
                for dependency in patch
                    .add_dependencies
                    .iter()
                    .chain(patch.remove_dependencies.iter())
                {
                    validate_dependency_task(m, *dependency)?;
                }
                let current_dependencies = dependency_ids(m.conn, task)?;
                let removals = patch
                    .remove_dependencies
                    .iter()
                    .copied()
                    .filter(|dependency| current_dependencies.contains(dependency))
                    .collect::<Vec<_>>();
                let additions = patch
                    .add_dependencies
                    .iter()
                    .copied()
                    .filter(|dependency| !current_dependencies.contains(dependency))
                    .collect::<Vec<_>>();
                let final_count = current_dependencies.len() - removals.len() + additions.len();
                if final_count > board_core::limits::MAX_DEPENDENCIES {
                    return Err(StoreError::Invalid("at most 64 dependencies".into()));
                }
                if !removals.is_empty() {
                    m.remember_blocker_boards(task)?;
                }
                for dependency in removals {
                    removed_dependencies.push(dependency_snapshot(
                        m.conn,
                        dependency,
                        t.card.board_id,
                    )?);
                    removed_dependency_ids.push(dependency);
                    m.conn
                        .execute(
                            "DELETE FROM task_deps WHERE task=? AND depends_on=?",
                            params![task.to_string(), dependency.to_string()],
                        )
                        .map_err(db::error)?;
                }
                for dependency in additions {
                    if dependency_would_cycle(m, task, dependency)? {
                        return Err(StoreError::Conflict(ConflictReason::DependencyCycle {
                            dependency,
                        }));
                    }
                    ensure_dependent_capacity(m, dependency, 1)?;
                    added_dependencies.push(dependency_snapshot(
                        m.conn,
                        dependency,
                        t.card.board_id,
                    )?);
                    added_dependency_ids.push(dependency);
                    m.conn
                        .execute(
                            "INSERT INTO task_deps(task,depends_on) VALUES(?,?)",
                            params![task.to_string(), dependency.to_string()],
                        )
                        .map_err(db::error)?;
                }
                changed_dependencies =
                    !added_dependencies.is_empty() || !removed_dependencies.is_empty();
                if changed_dependencies {
                    added_dependencies.sort_by_key(|snapshot| (snapshot.number, snapshot.id));
                    removed_dependencies.sort_by_key(|snapshot| (snapshot.number, snapshot.id));
                    let (dep_count, open_deps) = dependency_counts(m.conn, task)?;
                    set_dependency_counts(&mut t.card, dep_count, open_deps);
                }
            }
            let appearance = t.card.appearance.changes(&old.card.appearance);
            let mut fields = Vec::new();
            if t.card.title != old.card.title {
                fields.push("title".into());
            }
            if t.description != old.description {
                fields.push("description".into());
            }
            if t.card.priority != old.card.priority {
                fields.push("priority".into());
            }
            if t.card.estimate != old.card.estimate {
                fields.push("estimate".into());
            }
            if t.card.due != old.card.due {
                fields.push("due".into());
            }
            if t.card.labels != old.card.labels {
                fields.push("labels".into());
            }
            if t.card.pull_requests != old.card.pull_requests {
                fields.push("pull_requests".into());
            }
            if t.links != old.links {
                fields.push("links".into());
            }
            if t.card.fields != old.card.fields {
                fields.push("fields".into());
            }
            if t.card.parent_id != old.card.parent_id {
                fields.push("parent".into());
            }
            fields.extend(
                appearance
                    .iter()
                    .flatten()
                    .map(|(name, _)| (*name).to_owned()),
            );
            if changed_dependencies {
                fields.push("dependencies".into());
            }
            if old.card.open_deps.unwrap_or(0) != t.card.open_deps.unwrap_or(0) {
                fields.push("open_deps".into());
            }
            if old.card.dep_count.unwrap_or(0) != t.card.dep_count.unwrap_or(0) {
                fields.push("dep_count".into());
            }
            let mut cleared_milestone = None;
            if let Some(project) = patch.project {
                if t.card.kind != ItemKind::Task {
                    return Err(StoreError::Invalid("project is task-only".into()));
                }
                project_check(m, t.card.board_id, project)?;
                t.card.project_id = project;
                if t.card.project_id != old.card.project_id {
                    fields.push("project".into());
                    cleared_milestone = milestones::clear_task_milestone(m.conn, id)?;
                    if cleared_milestone.is_some() {
                        fields.push("milestone".into());
                    }
                }
            }
            let mut mention_outcome = board_core::MentionOutcome::default();
            let mut mention_changes = Vec::new();
            let source_id = id.to_string();
            if t.card.title != old.card.title {
                let old_occurrences = source_baseline(m, id, "title", old.card.title.as_str())?;
                let reconciled = reconcile_mentions(m, t.card.title.as_str(), &old_occurrences)?;
                persist_source_mentions(m, id, "title", &source_id, &reconciled.occurrences)?;
                record_source_saver(m, id, "title")?;
                merge_mention_outcome(&mut mention_outcome, &reconciled);
                t.mentions
                    .retain(|mention| mention.source != board_core::MentionSource::Title);
                t.mentions
                    .extend(reconciled.occurrences.iter().map(|occurrence| {
                        board_core::ItemMention {
                            source: board_core::MentionSource::Title,
                            agent: occurrence.agent.clone(),
                            start: occurrence.start,
                            len: occurrence.len,
                        }
                    }));
                if let Some(change) = mention_change(board_core::MentionSource::Title, &reconciled)
                {
                    if !fields.iter().any(|field| field == "mentions") {
                        fields.push("mentions".into());
                    }
                    mention_changes.push(change);
                }
                apply_mention_subscriptions(m, &mut t, &reconciled.added, &mut mention_outcome)?;
            }
            if t.description != old.description {
                let old_occurrences =
                    source_baseline(m, id, "description", old.description.as_str())?;
                let reconciled = reconcile_mentions(m, t.description.as_str(), &old_occurrences)?;
                persist_source_mentions(m, id, "description", &source_id, &reconciled.occurrences)?;
                record_source_saver(m, id, "description")?;
                merge_mention_outcome(&mut mention_outcome, &reconciled);
                t.mentions
                    .retain(|mention| mention.source != board_core::MentionSource::Description);
                t.mentions
                    .extend(reconciled.occurrences.iter().map(|occurrence| {
                        board_core::ItemMention {
                            source: board_core::MentionSource::Description,
                            agent: occurrence.agent.clone(),
                            start: occurrence.start,
                            len: occurrence.len,
                        }
                    }));
                if let Some(change) =
                    mention_change(board_core::MentionSource::Description, &reconciled)
                {
                    if !fields.iter().any(|field| field == "mentions") {
                        fields.push("mentions".into());
                    }
                    mention_changes.push(change);
                }
                apply_mention_subscriptions(m, &mut t, &reconciled.added, &mut mention_outcome)?;
            }
            let subscriber_changes = subscriber_changes(m.conn, &old, &t)?;
            if !subscriber_changes.is_empty() {
                fields.push("subscribers".into());
            }
            let (added_subscribers, removed_subscribers) =
                subscriber_event_changes(&subscriber_changes);
            if !fields.is_empty() {
                let description_revision = if t.description == old.description {
                    None
                } else {
                    Some(save_description_revision(
                        m,
                        id,
                        &t.description,
                        m.ctx.actor.id(),
                        m.ctx.now,
                    )?)
                };
                // `item_changes` already records the subscriber changes.
                let mut changes = item_changes(m.conn, &old, &t, description_revision)?;
                changes.extend(appearance.into_iter().flatten().map(|(_, change)| change));
                changes.extend(mention_changes);
                if changed_dependencies {
                    changes.push(ItemChange::Dependencies {
                        added: added_dependencies,
                        removed: removed_dependencies,
                    });
                }
                if let Some(from) = cleared_milestone {
                    changes.push(ItemChange::MilestoneId {
                        from: Some(from),
                        to: None,
                    });
                }
                changed(m, &mut t)?;
                let notice_start = m.mention_notices.len();
                m.emit_with_before(
                    t.card.board_id,
                    Some(id),
                    EventBody::ItemUpdated {
                        item: t.card.clone(),
                        fields,
                        changes: Some(changes),
                        dependency_recount_boards: Vec::new(),
                    },
                    old.clone(),
                )?;
                if changed_dependencies {
                    emit_dependency_edge_changes(
                        m,
                        &t.card,
                        &added_dependency_ids,
                        &removed_dependency_ids,
                    )?;
                }
                mention_outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
                if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
                    let suppressed = added_subscribers
                        .iter()
                        .map(|agent| agent.id)
                        .collect::<Vec<_>>();
                    m.emit_suppressing_recipients(
                        t.card.board_id,
                        Some(id),
                        EventBody::SubscribersChanged {
                            item: t.card.clone(),
                            added: added_subscribers,
                            removed: removed_subscribers,
                        },
                        &suppressed,
                    )?;
                }
                if t.card.project_id != old.card.project_id {
                    let open = i64::from(is_open(m.conn, t.card.status_id)?);
                    if let Some(project) = old.card.project_id {
                        project_counter(m, project, -1, -open)?;
                    }
                    if let Some(project) = t.card.project_id {
                        project_counter(m, project, 1, open)?;
                    }
                }
                if t.card.parent_id != old.card.parent_id {
                    if let Some(parent) = old.card.parent_id {
                        m.counter(parent, -1, -i64::from(is_open(m.conn, t.card.status_id)?))?;
                    }
                    if let Some(parent) = t.card.parent_id {
                        m.counter(parent, 1, i64::from(is_open(m.conn, t.card.status_id)?))?;
                    }
                }
            }
            Ok(board_store::ItemUpdated {
                item: t.card,
                mentions: mention_outcome.reported(),
            })
        })
        .await
    }
    async fn move_item(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        to: MoveTo,
        message: Option<StatusMessage>,
        pre: Precondition,
    ) -> Result<Written<ItemTransition>> {
        self.write(ctx, move |m| move_one(m, id, to, message, pre))
            .await
    }
    async fn move_item_board(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        to_board: BoardId,
        status: Option<StatusRef>,
        project: Option<ProjectId>,
        message: Option<StatusMessage>,
        pre: Precondition,
        attachment_quota_bytes: u64,
    ) -> Result<Written<ItemBoardMoved>> {
        self.write(ctx, move |m| {
            move_item_board(
                m,
                id,
                to_board,
                status,
                project,
                message,
                pre,
                attachment_quota_bytes,
            )
        })
        .await
    }
    async fn claim_item(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        claim: ClaimItem,
        pre: Precondition,
    ) -> Result<Written<ItemTransition>> {
        self.write(ctx, move |m| claim_one(m, id, claim, pre)).await
    }
    async fn claim_next_task(
        &self,
        ctx: &WriteCtx,
        claim: ClaimNext,
    ) -> Result<Written<Option<ItemTransition>>> {
        self.write(ctx, move |m| {
            let claim=claim.validate().map_err(db::invalid)?;
            db::member(m.conn,m.ctx,claim.board)?;
            let owner = match claim.owner {
                ClaimNextOwner::Unowned(owner) => owner,
                ClaimNextOwner::Mine => match &m.ctx.actor {
                    board_core::ActorRef::Agent { agent, .. } => agent.id,
                    _ => return Err(StoreError::Unauthorized),
                },
            };
            let mine = claim.owner == ClaimNextOwner::Mine;
            db::active_agent(m.conn,owner)?;
            if !mine && m.admin_grants_only {
                db::require_board_member(m.conn, claim.board, owner).map_err(|err| match err {
                    StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                        StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember {
                            board: claim.board,
                        })
                    }
                    other => other,
                })?;
            }
            project_check(m,claim.board,claim.project)?;
            let statuses = db::statuses(m.conn, claim.board, ItemKind::Task)?;
            let labels = &claim.labels;
            for id in labels {
                let label:Label=db::one(m.conn,"labels",*id,"label")?;
                if label.board_id!=claim.board || !label.applies_to.accepts(ItemKind::Task) { return Err(StoreError::Invalid("claim labels must apply to tasks on this board".into())); }
            }
            if claim.min_priority==Some(board_core::Priority::Unknown) { return Err(StoreError::Invalid("unknown priority".into())); }
            let from = if claim.from.is_empty() {
                let mut ids = statuses.iter().filter(|status| status.category == StatusCategory::Queued).map(|status| status.id).collect::<Vec<_>>();
                if ids.is_empty() {
                    let backlog = statuses.iter().find(|status| {
                        status.category == StatusCategory::Backlog && status.name.as_str().eq_ignore_ascii_case("Backlog")
                    }).ok_or_else(|| StoreError::Invalid("board has no queued task status or Backlog-category task status named Backlog; specify --from".into()))?;
                    ids.push(backlog.id);
                }
                ids
            } else { claim.from };
            if from.iter().any(|id| !statuses.iter().any(|s| s.id == *id)) {
                return Err(StoreError::Invalid("from status belongs to another board".into()));
            }
            let to = target(m, claim.board, ItemKind::Task, claim.to_status, StatusCategory::Active)?;
            let mut best: Option<ItemCard> = None;
            // Each column contributes at most one candidate in column order,
            // so equal priorities retain the earliest column.
            for status in statuses.iter().filter(|s| {
                from.contains(&s.id)
                    && (!mine || s.id != to.id)
                    && (claim.reopen || s.category != StatusCategory::Done)
            }) {
                let mut sql = String::from("SELECT card FROM items WHERE board_id=? AND status_id=? AND kind='task' AND open_deps=0");
                let mut values = vec![rusqlite::types::Value::Text(claim.board.to_string()),status.id.to_string().into()];
                if mine { sql.push_str(" AND owner=?"); values.push(owner.to_string().into()); }
                else { sql.push_str(" AND owner IS NULL"); }
                if let Some(priority) = claim.min_priority { sql.push_str(" AND priority>=?"); values.push(priority.level().into()); }
                for label in labels {
                    sql.push_str(" AND EXISTS(SELECT 1 FROM item_labels l WHERE l.item_id=items.id AND l.label_id=?)");
                    values.push(label.to_string().into());
                }
                if let Some(project)=claim.project { sql.push_str(" AND project_id=?"); values.push(project.to_string().into()); }
                sql.push_str(" ORDER BY priority DESC,rank,id LIMIT 1");
                if let Some(candidate) = db::rows::<ItemCard>(m.conn,&sql,values)?.into_iter().next()
                    && best.as_ref().is_none_or(|best| candidate.priority > best.priority) {
                    best = Some(candidate);
                }
            }
            best.map(|item| {
                if mine {
                    move_one(m,item.id,MoveTo { status:to.id,position:Position::Bottom },claim.message,Precondition::default())
                } else {
                    claim_one(m,item.id,ClaimItem { owner,to_status:Some(to.id),steal:false,reopen:claim.reopen,message:claim.message },Precondition::default())
                }
            }).transpose()
        }).await
    }

    async fn release_item(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        release: ReleaseItem,
        pre: Precondition,
    ) -> Result<Written<ItemTransition>> {
        self.write(ctx, move |m| {
            let mut t: ItemDetail = db::one(m.conn, "items", id, "item")?;
            db::project_item_detail(m.conn, &mut t)?;
            item_member(m, t.card.board_id)?;
            precondition(&t.card, pre)?;
            enforce_move_policy(m, &t.card, false)?;
            let old = t.card.clone();
            let old_open = is_open(m.conn, old.status_id)?;
            let actor_owns = old
                .owner
                .as_ref()
                .is_some_and(|current| Some(current.id) == m.ctx.actor.id());
            if let Some(current) = old.owner.as_ref()
                && !actor_owns
                && !release.steal
            {
                return Err(StoreError::Conflict(ConflictReason::AlreadyOwned {
                    owner: current.clone(),
                }));
            }
            if let Some(status) = release.to_status {
                let status = target(
                    m,
                    t.card.board_id,
                    t.card.kind,
                    Some(status),
                    StatusCategory::Backlog,
                )?;
                guard_duplicate_entry(m, &t.card, old.status_id, &status)?;
                if status.id != t.card.status_id {
                    relocate(m, &mut t, &status, Position::Bottom)?;
                }
            }
            let cleared_relation = if !old_open && is_open(m.conn, t.card.status_id)? {
                clear_duplicate_relation(m, &mut t, RelationChangeReason::Reopened)?
            } else {
                None
            };
            t.card.owner = None;
            t.card.claimed_at = None;
            t.card.owner_active_at = None;
            t.card.owner_assigned_at = None;
            if old.owner.is_some() || t.card.status_id != old.status_id {
                changed(m, &mut t)?;
                let mut changes =
                    status_changes(m.conn, old.status_id, t.card.status_id)?.unwrap_or_default();
                append_transition_changes(&mut changes, cleared_relation.as_ref());
                m.emit(
                    t.card.board_id,
                    Some(id),
                    match old.owner {
                        Some(previous_owner) => EventBody::ItemReleased {
                            item: t.card.clone(),
                            from_status: old.status_id,
                            changes: (!changes.is_empty()).then_some(changes),
                            previous_owner,
                            message: release.message,
                            reason: Some(if actor_owns {
                                HandOffReason::Released
                            } else {
                                HandOffReason::Stolen
                            }),
                            detail: None,
                            cleared_relation: cleared_relation.clone(),
                        },
                        None => EventBody::ItemMoved {
                            item: t.card.clone(),
                            from_status: old.status_id,
                            changes: (!changes.is_empty()).then_some(changes),
                            reason: MoveReason::Move,
                            message: release.message,
                            cleared_relation: cleared_relation.clone(),
                        },
                    },
                )?;
                if old_open != is_open(m.conn, t.card.status_id)?
                    && let ItemId::Task(task) = id
                {
                    refresh_dependents(m, &[t.card.board_id], [(task, cleared_relation.as_ref())])?;
                }
            }
            Ok(ItemTransition {
                item: t.card,
                cleared_relation,
            })
        })
        .await
    }
    async fn heartbeat_item(&self, ctx: &WriteCtx, id: ItemId) -> Result<Written<ItemCard>> {
        self.write(ctx, move |m| {
            let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
            if item
                .card
                .owner
                .as_ref()
                .is_none_or(|owner| Some(owner.id) != m.ctx.actor.id())
            {
                return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
                    owner: item.card.owner.clone(),
                }));
            }
            item_member(m, item.card.board_id)?;
            if let Some(owner) = refresh_owner_activity_for_actor(m, &mut item.card) {
                db::save_item(m.conn, &item, None)?;
                emit_owner_activity(m, &item.card, owner)?;
            }
            db::project_status_category(m.conn, &mut item.card)?;
            Ok(item.card)
        })
        .await
    }
    async fn delete_item(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        cascade: bool,
        detach: bool,
        pre: Precondition,
    ) -> Result<Written<u64>> {
        // A delete removes text: it runs alone in its
        // writer batch, as a comment delete does.
        self.write_alone(ctx, move |m| {
            let t: ItemDetail = db::one(m.conn, "items", id, "item")?;
            item_member(m, t.card.board_id)?;
            precondition(&t.card, pre)?;
            // Read before the detach below writes its events: they are this
            // delete's own, and the project's tasks stay linked to it.
            let start = crate::item_redaction::Start::read(m.conn)?;
            let mut detached = Vec::new();
            if t.card.kind == ItemKind::Project {
                let tasks: Vec<ItemDetail> = db::rows(
                    m.conn,
                    "SELECT data FROM items WHERE project_id=? ORDER BY id",
                    vec![id.to_string().into()],
                )?;
                if !tasks.is_empty() && !detach {
                    return Err(StoreError::Conflict(ConflictReason::HasTasks {
                        count: u64::try_from(tasks.len()).map_err(db::invalid)?,
                    }));
                }
                for mut task in tasks {
                    detached.push(task.card.id.to_string());
                    let before = task.clone();
                    task.card.project_id = None;
                    let mut fields = vec!["project".into()];
                    let mut changes = item_changes(m.conn, &before, &task, None)?;
                    if let Some(from) = milestones::clear_task_milestone(m.conn, task.card.id)? {
                        fields.push("milestone".into());
                        changes.push(ItemChange::MilestoneId {
                            from: Some(from),
                            to: None,
                        });
                    }
                    changed_without_activity(m, &mut task)?;
                    m.emit(
                        task.card.board_id,
                        Some(task.card.id),
                        EventBody::ItemUpdated {
                            item: task.card.clone(),
                            fields,
                            changes: Some(changes),
                            dependency_recount_boards: Vec::new(),
                        },
                    )?;
                }
            }
            if t.card.child_count.unwrap_or(0) > 0 && !cascade {
                return Err(StoreError::Conflict(ConflictReason::HasChildren {
                    count: t.card.child_count.unwrap_or(0),
                }));
            }
            delete_tree(m, t, start.with_linked(detached))
        })
        .await
    }
    async fn item_history(&self, id: ItemId, page: PageRequest) -> Result<Page<Event>> {
        self.read(move |c, b| queries::history(c, b, id, &page))
            .await
    }
    async fn item_history_since(
        &self,
        id: ItemId,
        since: Option<board_core::ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>> {
        self.read(move |c, b| queries::history_since(c, b, id, since, &page))
            .await
    }
    async fn item_history_newest_first(
        &self,
        id: ItemId,
        since: Option<board_core::ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>> {
        self.read(move |c, b| queries::history_newest_first(c, b, id, since, &page))
            .await
    }
    async fn item_history_for_member(
        &self,
        item: ItemId,
        since: Option<board_core::ActivitySince>,
        page: PageRequest,
        newest_first: bool,
        member: AgentId,
    ) -> Result<Page<Event>> {
        let scans = Arc::clone(&self.scan_continuations);
        self.read_budgeted(move |conn, timeline, deadline| {
            queries::history_page(
                conn,
                timeline,
                item,
                since,
                &page,
                newest_first,
                Some((member, deadline, &scans)),
            )
        })
        .await
    }
    async fn activity(
        &self,
        query: board_core::ActivityQuery,
        page: PageRequest,
    ) -> Result<Page<Event>> {
        let scans = Arc::clone(&self.scan_continuations);
        self.read(move |conn, timeline| {
            queries::activity(conn, timeline, query, &page, None, &scans)
        })
        .await
    }
    async fn activity_for_member(
        &self,
        query: board_core::ActivityQuery,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Event>> {
        if query.scope == board_core::ActivityScope::AllBoards
            || query.filters != board_core::ActivityFilters::default()
        {
            return Err(StoreError::Unavailable(
                "activity filters are unavailable".into(),
            ));
        }
        let scans = Arc::clone(&self.scan_continuations);
        self.read_budgeted(move |conn, timeline, deadline| {
            queries::activity(
                conn,
                timeline,
                query,
                &page,
                Some((member, deadline)),
                &scans,
            )
        })
        .await
    }
    async fn activity_hosted(
        &self,
        request: HostedActivityRequest,
        page: PageRequest,
    ) -> Result<Page<Event>> {
        let scans = Arc::clone(&self.scan_continuations);
        self.read_budgeted(move |conn, timeline, deadline| {
            queries::activity_hosted(conn, timeline, &request, &page, deadline, &scans)
        })
        .await
    }
    async fn get_description_revision(
        &self,
        id: ItemId,
        revision: u64,
    ) -> Result<Snapshot<board_core::DescriptionRevision>> {
        self.read(move |c, b| queries::description_revision(c, b, id, revision))
            .await
    }
    async fn get_description_revision_for_member(
        &self,
        item: &ItemRef,
        revision: u64,
        member: AgentId,
    ) -> Result<Snapshot<board_core::DescriptionRevision>> {
        let item = item.clone();
        self.read(move |conn, store| {
            let item = queries::hosted_item(conn, &item, member)?;
            queries::description_revision(conn, store, item, revision)
        })
        .await
    }
    async fn purge_description_revisions(&self, ctx: &WriteCtx, id: ItemId) -> Result<Written<()>> {
        self.write_alone(ctx, move |m| {
            let item: ItemDetail = db::one(m.conn, "items", id, "item")?;
            m.require_admin(item.card.board_id)?;
            let removed = m
                .conn
                .execute(
                    "DELETE FROM item_description_revisions WHERE item=? AND revision<(SELECT MAX(revision) FROM item_description_revisions WHERE item=?)",
                    params![id.to_string(), id.to_string()],
                )
                .map_err(db::error)?;
            let redacted =
                crate::comment_edits::redact_keyed_results(m.conn, &id.to_string(), |v| {
                    board_store::strip_item_text_siblings(v, &id.to_string())
                })?;
            if removed > 0 || redacted > 0 {
                m.checkpoint = true;
                m.emit(
                    item.card.board_id,
                    Some(id),
                    EventBody::DescriptionRevisionsPurged {
                        item: item.card,
                    },
                )?;
            }
            Ok(())
        })
        .await
    }
    async fn add_comment_with_options(
        &self,
        ctx: &WriteCtx,
        id: ItemId,
        body: CommentBody,
        options: board_store::CommentOptions,
    ) -> Result<Written<CommentAdded>> {
        self.write(ctx, move |m| {
            let board_store::CommentOptions {
                kind,
                reply_to,
                precondition: pre,
                mentions_members_only,
                clear_wait,
            } = options;
            let mut t: ItemDetail = db::one(m.conn, "items", id, "item")?;
            t.mentions = db::item_mentions(m.conn, id)?;
            t.subscribers = db::item_subscribers(m.conn, id)?;
            item_member(m, t.card.board_id)?;
            let author = m
                .ctx
                .actor
                .as_agent()
                .cloned()
                .ok_or_else(|| StoreError::Invalid("an agent is required".into()))?;
            let cleared_wait = if let Some(wait_id) = clear_wait {
                let row = crate::waits::get_by_id(m.conn, id, wait_id)?
                    .filter(crate::waits::WaitRow::is_active)
                    .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?;
                if row.agent_id != author.id {
                    return Err(StoreError::Forbidden(board_store::ForbiddenReason::WaitTargetOnly));
                }
                Some(row)
            } else {
                crate::waits::active_for_key(m.conn, id, author.id)?
            };
            precondition(&t.card, pre)?;
            let quoted_root = if let Some(reply_to) = reply_to {
                let target: Comment = db::one(m.conn, "comments", reply_to, "comment")?;
                if let Some(root) = target.reply_to {
                    return Err(StoreError::Invalid(format!(
                        "reply_to must name a root comment; root is {root}"
                    )));
                }
                if target.item_id != id {
                    return Err(StoreError::Invalid(format!(
                        "root comment {reply_to} belongs to another item"
                    )));
                }
                Some(target.body)
            } else {
                None
            };
            let before = t.clone();
            let mut mention_outcome = board_core::MentionOutcome::default();
            let mut reconciled = reconcile_mentions(m, body.as_str(), &[])?;
            if let Some(root_body) = quoted_root {
                // A copied root quotation is context, not a fresh mention.
                // An explicit mention outside that quotation still notifies.
                reconciled.added.retain(|agent| {
                    reconciled.occurrences.iter().any(|occurrence| {
                        occurrence.agent.id == agent.id
                            && !quotes_root_line(body.as_str(), occurrence.start, root_body.as_str())
                    })
                });
            }
            let comment_id = CommentId::new();
            let mention_change = mention_change(
                board_core::MentionSource::Comment { comment_id },
                &reconciled,
            );
            let source_id = comment_id.to_string();
            persist_source_mentions(m, id, "comment", &source_id, &reconciled.occurrences)?;
            merge_mention_outcome(&mut mention_outcome, &reconciled);
            let mut suppressed_mentions = Vec::new();
            if mentions_members_only {
                for agent in &reconciled.added {
                    if !board_has_member(m.conn, t.card.board_id, agent.id)? {
                        suppressed_mentions.push(agent.id);
                    }
                }
                reconciled.added.retain(|agent| !suppressed_mentions.contains(&agent.id));
            }
            apply_mention_subscriptions(m, &mut t, &reconciled.added, &mut mention_outcome)?;
            let subscriber_changes = subscriber_changes(m.conn, &before, &t)?;
            let (added_subscribers, removed_subscribers) =
                subscriber_event_changes(&subscriber_changes);
            let comment = Comment {
                id: comment_id,
                item_id: id,
                author,
                body,
                kind,
                mentions: reconciled.occurrences,
                created_at: m.ctx.now,
                reply_to,
                resolved_at: None,
                resolved_by: None,
                resolved_by_comment: None,
                attachments: Vec::new(),
                structured: None,
                surface: m.ctx.stored_surface(),
                client_session: m.ctx.stored_client_session().map(str::to_owned),
                revision: 0,
                edited_at: None,
                deleted_at: None,
                deleted_by: None,
                redacted: false,
                reactions: Vec::new(),
            };
            m.conn
                .execute(
                    "INSERT INTO comments(id,item_id,created_at,author,author_name,reply_to,data) VALUES(?,?,?,?,?,?,?)",
                    params![
                        comment.id.to_string(),
                        id.to_string(),
                        comment.created_at.0,
                        comment.author.id.to_string(),
                        comment.author.name.as_str(),
                        reply_to.map(|reply_to| reply_to.to_string()),
                        db::encode(&comment)?
                    ],
                )
                .map_err(db::error)?;
            persist_thread_participants(m, &comment)?;
            t.card.comment_count += 1;
            let owner_activity = refresh_owner_activity_for_actor(m, &mut t.card);
            let waiting_change = if let Some(row) = cleared_wait {
                let from = Some(row.to_snapshot());
                crate::waits::mark_ended(
                    m.conn,
                    &row,
                    "cleared",
                    m.ctx.now,
                    Some(comment.author.id),
                    Some(comment.id),
                    board_core::WaitClearKind::Commented,
                    None,
                )?;
                crate::waits::sync_projection(m.conn, &mut t)?;
                changed_without_activity(m, &mut t)?;
                Some(ItemChange::WaitingOn {
                    from,
                    to: None,
                    comment: Some(comment.id),
                    answers: None,
                    reactivated: false,
                    target_expired: false,
                    clear_kind: Some(board_core::WaitClearKind::Commented),
                    forced: false,
                    reason: None,
                })
            } else if subscriber_changes.is_empty() {
                db::save_item(m.conn, &t, None)?;
                None
            } else {
                changed_without_activity(m, &mut t)?;
                None
            };
            // Only the mentions change (R15): `subscribers_changed`, emitted
            // below in the same transaction, records the auto-subscription.
            let changes = mention_change.map(|change| vec![change]);
            let notice_start = m.mention_notices.len();
            m.emit_suppressing_mentions(
                t.card.board_id,
                Some(id),
                EventBody::CommentAdded {
                    comment: comment.clone(),
                    comment_count: t.card.comment_count,
                    reply_to,
                    changes,
                },
                &suppressed_mentions,
            )?;
            mention_outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
            if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
                let suppressed = added_subscribers
                    .iter()
                    .map(|agent| agent.id)
                    .collect::<Vec<_>>();
                m.emit_suppressing_recipients(
                    t.card.board_id,
                    Some(id),
                    EventBody::SubscribersChanged {
                        item: t.card.clone(),
                        added: added_subscribers,
                        removed: removed_subscribers,
                    },
                    &suppressed,
                )?;
            }
            if let Some(change) = waiting_change {
                m.emit_with_before(
                    t.card.board_id,
                    Some(id),
                    EventBody::ItemUpdated {
                        item: t.card.clone(),
                        fields: vec!["waiting_on".into()],
                        changes: Some(vec![change]),
                        dependency_recount_boards: Vec::new(),
                    },
                    before,
                )?;
            }
            if let Some(owner) = owner_activity {
                emit_owner_activity(m, &t.card, owner)?;
            }
            Ok(CommentAdded {
                comment,
                comment_count: t.card.comment_count,
                mentions: mention_outcome.reported(),
            })
        })
        .await
    }
    async fn get_comment(&self, id: CommentId) -> Result<Comment> {
        self.read(move |conn, _| queries::comment(conn, id)).await
    }

    async fn get_comment_for_member(&self, id: CommentId, member: AgentId) -> Result<Comment> {
        self.read(move |conn, _| {
            let mut comment = queries::comment(conn, id)?;
            crate::hosted::HostedGate::new(conn, member)
                .comment(&mut comment)
                .map_err(|error| queries::hosted_target_error(error, "comment"))?;
            Ok(comment)
        })
        .await
    }

    async fn get_live_comment_body(&self, id: CommentId) -> Result<Option<CommentBody>> {
        self.read(move |conn, _| {
            let comment: Comment = db::one(conn, "comments", id, "comment")?;
            Ok((!comment.is_deleted() && !comment.redacted).then_some(comment.body))
        })
        .await
    }

    async fn list_comments(&self, id: ItemId, page: PageRequest) -> Result<Page<Comment>> {
        self.read_budgeted(move |c, b, _deadline| queries::comments(c, b, id, &page, None))
            .await
    }
    async fn list_comments_newest_first(
        &self,
        id: ItemId,
        page: PageRequest,
    ) -> Result<Page<Comment>> {
        self.read_budgeted(move |c, b, _deadline| {
            queries::comments_newest_first(c, b, id, &page, None)
        })
        .await
    }
    async fn list_comments_for_member(
        &self,
        item: &ItemRef,
        page: PageRequest,
        newest_first: bool,
        member: AgentId,
    ) -> Result<Page<Comment>> {
        let item = item.clone();
        #[cfg(feature = "test-support")]
        let probe = crate::test_support::MEMBER_READ_PROBE
            .try_with(Arc::clone)
            .ok();
        self.read_budgeted(move |conn, store, _deadline| {
            let id = queries::item_for_member(conn, &item, member)?;
            #[cfg(feature = "test-support")]
            if let Some(probe) = probe {
                probe();
            }
            if newest_first {
                queries::comments_newest_first(conn, store, id, &page, Some(member))
            } else {
                queries::comments(conn, store, id, &page, Some(member))
            }
        })
        .await
    }
    async fn edit_comment(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
        body: CommentBody,
        if_revision: Option<u64>,
    ) -> Result<Written<board_store::CommentEdited>> {
        self.write(ctx, move |m| {
            crate::comment_edits::edit(m, comment, body, if_revision)
        })
        .await
    }
    async fn list_comment_revisions(
        &self,
        comment: CommentId,
    ) -> Result<Snapshot<Vec<board_core::CommentRevision>>> {
        self.read(move |conn, store_id| {
            crate::comment_edits::list_revisions(conn, store_id, comment)
        })
        .await
    }
    async fn list_comment_revisions_for_member(
        &self,
        comment: CommentId,
        member: AgentId,
    ) -> Result<Snapshot<Vec<board_core::CommentRevision>>> {
        self.read(move |conn, store| {
            let row: Comment =
                db::one(conn, "comments", comment, "comment").map_err(|e| match e {
                    StoreError::NotFound { .. } => StoreError::NotFound { what: "item" },
                    e => e,
                })?;
            queries::hosted_item(conn, &ItemRef::Id(row.item_id), member)?;
            crate::comment_edits::list_revisions(conn, store, comment)
        })
        .await
    }
    async fn delete_comment(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
    ) -> Result<Written<board_store::CommentDeleted>> {
        self.write_alone(ctx, move |m| crate::comment_edits::delete(m, comment))
            .await
    }
    async fn purge_comment_revisions(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
    ) -> Result<Written<u64>> {
        self.write_alone(ctx, move |m| {
            crate::comment_edits::purge_revisions(m, comment)
        })
        .await
    }
    async fn react(
        &self,
        ctx: &WriteCtx,
        target: board_store::ReactionTarget,
        name: board_core::ReactionName,
    ) -> Result<Written<Vec<board_core::ReactionSummary>>> {
        self.write(ctx, move |m| {
            crate::comment_edits::react(m, target, name, true)
        })
        .await
    }
    async fn unreact(
        &self,
        ctx: &WriteCtx,
        target: board_store::ReactionTarget,
        name: board_core::ReactionName,
    ) -> Result<Written<Vec<board_core::ReactionSummary>>> {
        self.write(ctx, move |m| {
            crate::comment_edits::react(m, target, name, false)
        })
        .await
    }
    async fn list_reactions(
        &self,
        target: board_store::ReactionTarget,
    ) -> Result<Snapshot<Vec<board_core::ReactionSummary>>> {
        self.read(move |conn, store_id| {
            crate::comment_edits::list_reactions(conn, store_id, target, false)
        })
        .await
    }
    async fn list_reactions_for_member(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        member: AgentId,
    ) -> Result<Snapshot<Vec<board_core::ReactionSummary>>> {
        let item = item.clone();
        self.read(move |conn, store| {
            let item = queries::hosted_item(conn, &item, member)?;
            crate::comment_edits::list_reactions(
                conn,
                store,
                board_store::ReactionTarget { item, comment },
                true,
            )
        })
        .await
    }
    async fn list_thread(&self, root: CommentId, page: PageRequest) -> Result<Page<Comment>> {
        self.read(move |conn, store_id| queries::thread(conn, store_id, root, &page, None))
            .await
    }
    async fn list_thread_for_member(
        &self,
        root: CommentId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Comment>> {
        self.read(move |conn, store_id| queries::thread(conn, store_id, root, &page, Some(member)))
            .await
    }
    async fn resolve_thread(
        &self,
        ctx: &WriteCtx,
        root_id: CommentId,
        answer: Option<CommentId>,
    ) -> Result<Written<board_store::ThreadChanged>> {
        self.write(ctx, move |m| {
            let mut root: Comment = db::one(m.conn, "comments", root_id, "comment")?;
            if let Some(actual_root) = root.reply_to {
                return Err(StoreError::Invalid(format!(
                    "thread id must name a root comment; root is {actual_root}"
                )));
            }
            let item: ItemDetail = db::one(m.conn, "items", root.item_id, "item")?;
            item_member(m, item.card.board_id)?;
            if let Some(answer) = answer {
                let answer_comment: Comment = db::one(m.conn, "comments", answer, "comment")?;
                if answer_comment.item_id != root.item_id
                    || answer_comment.reply_to != Some(root.id)
                {
                    return Err(StoreError::Invalid(format!(
                        "answer comment {answer} is not a reply in thread {}",
                        root.id
                    )));
                }
            }
            if root.resolved_at.is_some() {
                attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut root))?;
                return Ok(board_store::ThreadChanged { root, changed: Some(false) });
            }
            root.resolved_at = Some(m.ctx.now);
            // db::member requires an actor id, which ActorRef::id derives from as_agent.
            root.resolved_by = m.ctx.actor.as_agent().cloned();
            root.resolved_by_comment = answer;
            m.conn
                .execute(
                    "UPDATE comments SET resolved_at=?,resolved_by=?,resolved_by_comment=?,data=? WHERE id=?",
                    params![
                        m.ctx.now.0,
                        root.resolved_by.as_ref().map(|agent| agent.id.to_string()),
                        answer.map(|answer| answer.to_string()),
                        db::encode(&root)?,
                        root.id.to_string(),
                    ],
                )
                .map_err(db::error)?;
            // The comment projection keeps attachments empty. Hydrate the result and event.
            attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut root))?;
            m.emit(
                item.card.board_id,
                Some(root.item_id),
                EventBody::ThreadResolved { root: root.clone() },
            )?;
            Ok(board_store::ThreadChanged { root, changed: Some(true) })
        })
        .await
    }
    async fn reopen_thread(
        &self,
        ctx: &WriteCtx,
        root_id: CommentId,
    ) -> Result<Written<board_store::ThreadChanged>> {
        self.write(ctx, move |m| {
            let mut root: Comment = db::one(m.conn, "comments", root_id, "comment")?;
            if let Some(actual_root) = root.reply_to {
                return Err(StoreError::Invalid(format!(
                    "thread id must name a root comment; root is {actual_root}"
                )));
            }
            let item: ItemDetail = db::one(m.conn, "items", root.item_id, "item")?;
            item_member(m, item.card.board_id)?;
            if root.resolved_at.is_none() {
                attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut root))?;
                return Ok(board_store::ThreadChanged { root, changed: Some(false) });
            }
            root.resolved_at = None;
            root.resolved_by = None;
            root.resolved_by_comment = None;
            m.conn
                .execute(
                    "UPDATE comments SET resolved_at=NULL,resolved_by=NULL,resolved_by_comment=NULL,data=? WHERE id=?",
                    params![db::encode(&root)?, root.id.to_string()],
                )
                .map_err(db::error)?;
            // The comment projection keeps attachments empty. Hydrate the result and event.
            attachments::hydrate_comments(m.conn, std::slice::from_mut(&mut root))?;
            m.emit(
                item.card.board_id,
                Some(root.item_id),
                EventBody::ThreadReopened { root: root.clone() },
            )?;
            Ok(board_store::ThreadChanged { root, changed: Some(true) })
        })
        .await
    }
    async fn add_attachment(
        &self,
        ctx: &WriteCtx,
        new: board_store::NewAttachment,
    ) -> Result<Written<board_core::Attachment>> {
        self.write(ctx, move |mutation| {
            if new.blob.key != format!("sha256/{}", new.blob.sha256) {
                return Err(StoreError::Invalid(
                    "attachment blob key must match sha256/<digest>".into(),
                ));
            }
            attachments::add(mutation, new)
        })
        .await
    }
    async fn delete_attachment(
        &self,
        ctx: &WriteCtx,
        attachment: board_core::AttachmentId,
        if_owner: Option<Option<AgentId>>,
    ) -> Result<Written<board_core::Attachment>> {
        self.write(ctx, move |mutation| {
            attachments::delete(mutation, attachment, if_owner)
        })
        .await
    }
    async fn attachment_parent_deleted(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
    ) -> Result<bool> {
        self.read(move |conn, _| {
            conn.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM items WHERE id=?1)
                     OR (?2 IS NOT NULL AND NOT EXISTS(
                         SELECT 1 FROM comments WHERE id=?2 AND item_id=?1 AND deleted_at IS NULL))",
                params![item.to_string(), comment.map(|id| id.to_string())],
                |row| row.get(0),
            )
            .map_err(db::error)
        })
        .await
    }
    async fn list_attachments(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        page: PageRequest,
    ) -> Result<Page<board_core::Attachment>> {
        self.read(move |conn, store_id| {
            attachments::list(conn, store_id, item, comment, &page, None)
        })
        .await
    }
    async fn list_attachments_for_member(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<board_core::Attachment>> {
        let item = item.clone();
        self.read(move |conn, store_id| {
            let item = queries::hosted_item(conn, &item, member)?;
            attachments::list(conn, store_id, item, comment, &page, Some(member))
        })
        .await
    }
    async fn get_attachment(
        &self,
        attachment: board_core::AttachmentId,
    ) -> Result<Snapshot<board_core::Attachment>> {
        self.read(move |conn, store_id| attachments::get(conn, store_id, attachment))
            .await
    }
    async fn attachment_blob(
        &self,
        attachment: board_core::AttachmentId,
    ) -> Result<Snapshot<(board_core::Attachment, String)>> {
        self.read(move |conn, store_id| attachments::blob(conn, store_id, attachment))
            .await
    }
    async fn attachment_blob_for_member(
        &self,
        attachment: board_core::AttachmentId,
        member: AgentId,
    ) -> Result<Snapshot<(board_core::Attachment, String)>> {
        self.read(move |conn, store| {
            let snapshot = attachments::blob(conn, store, attachment)?;
            db::require_board_member(conn, snapshot.value.0.board_id, member)
                .map_err(|error| queries::hosted_target_error(error, "attachment"))?;
            Ok(snapshot)
        })
        .await
    }
    async fn pending_blob_erasures(&self) -> Result<Vec<String>> {
        self.read(|conn, _| {
            let mut statement = conn
                .prepare("SELECT key FROM blob_erasures ORDER BY at,key")
                .map_err(db::error)?;
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)
        })
        .await
    }
    async fn checked_blob_erasures(&self) -> Result<Vec<(String, bool)>> {
        let wal = Arc::clone(&self.wal);
        self.read(move |conn, _| {
            // Read the records and check their use in one snapshot.
            let mut statement = conn
                .prepare(
                    "SELECT e.key, EXISTS(SELECT 1 FROM attachments a WHERE a.blob_key=e.key) \
                     FROM blob_erasures e ORDER BY e.at,e.key",
                )
                .map_err(db::error)?;
            let records = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                })
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)?;
            // Sync after the read to cover each removal in the snapshot.
            if !records.is_empty() {
                wal.sync().map_err(|error| {
                    tracing::error!(error_kind = ?error.kind(), "sqlite.wal_sync.failed");
                    StoreError::Unavailable("the erasure records are not on disk yet".into())
                })?;
            }
            Ok(records)
        })
        .await
    }
    async fn finish_blob_erasures(&self, done: Vec<board_store::BlobErasure>) -> Result<()> {
        let ctx = WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            now: board_core::Timestamp::now(),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        self.write(&ctx, move |m| {
            for erasure in &done {
                match erasure {
                    board_store::BlobErasure::Erased(key)
                    | board_store::BlobErasure::ErasedAt { key, .. } => m
                        .conn
                        .prepare_cached("DELETE FROM blob_erasures WHERE key=?")
                        .map_err(db::error)?
                        .execute([key])
                        .map_err(db::error)?,
                    // Conditional on the current state: a delete that removed
                    // the last use after the daemon's check keeps its record.
                    board_store::BlobErasure::InUse(key) => m
                        .conn
                        .prepare_cached(
                            "DELETE FROM blob_erasures WHERE key=?1 \
                             AND EXISTS(SELECT 1 FROM attachments WHERE blob_key=?1)",
                        )
                        .map_err(db::error)?
                        .execute([key])
                        .map_err(db::error)?,
                };
            }
            Ok(())
        })
        .await
        .map(|_| ())
    }
    async fn comment_blob_erasures(&self, comment: CommentId) -> Result<Vec<String>> {
        self.read(move |conn, _| {
            let mut statement = conn
                .prepare_cached(
                    "SELECT key FROM blob_erasure_sources WHERE comment_id=? ORDER BY key",
                )
                .map_err(db::error)?;
            statement
                .query_map([comment.to_string()], |row| row.get::<_, String>(0))
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)
        })
        .await
    }
    async fn delete_blob_erasures(
        &self,
        source: board_store::ErasureSource,
    ) -> Result<Vec<String>> {
        #[cfg(feature = "test-support")]
        if self
            .next_delete_blob_erasures_error
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable(
                "the delete erasure lookup fails (test)".to_owned(),
            ));
        }
        // `blob_erasure_sources.comment_id` holds the id of the deleted object.
        let id = match source {
            board_store::ErasureSource::Comment(comment) => comment.to_string(),
            board_store::ErasureSource::Item(item) => item.to_string(),
            board_store::ErasureSource::Board(board) => board.to_string(),
            board_store::ErasureSource::Attachment(attachment) => attachment.to_string(),
        };
        self.read(move |conn, _| {
            let mut statement = conn
                .prepare_cached(
                    "SELECT key FROM blob_erasure_sources WHERE comment_id=? ORDER BY key",
                )
                .map_err(db::error)?;
            statement
                .query_map([id], |row| row.get::<_, String>(0))
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)
        })
        .await
    }
    async fn deleted_at(
        &self,
        cursor: &Cursor,
        kind: board_store::DeletedKind,
    ) -> Result<Option<board_store::ErasureSource>> {
        let cursor = *cursor;
        self.read(move |conn, store_id| {
            match db::check_cursor(conn, store_id, &cursor) {
                Ok(()) => {}
                Err(StoreError::SnapshotRequired) => return Ok(None),
                Err(error) => return Err(error),
            }
            let (event, column) = match kind {
                board_store::DeletedKind::Item => (board_core::EventKind::ItemDeleted, "item_id"),
                board_store::DeletedKind::Board => {
                    (board_core::EventKind::BoardDeleted, "board_id")
                }
            };
            // A backward scan of the primary key: it stops at the delete's
            // own event, inside the same write as the cursor's event.
            let id: Option<String> = conn
                .prepare_cached(&format!(
                    "SELECT {column} FROM events WHERE seq<=? AND kind=? ORDER BY seq DESC LIMIT 1"
                ))
                .map_err(db::error)?
                .query_row(params![db::integer(cursor.seq.0)?, event.as_str()], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(db::error)?
                .flatten();
            id.map(|id| match kind {
                board_store::DeletedKind::Item => id
                    .parse()
                    .map(board_store::ErasureSource::Item)
                    .map_err(db::invalid),
                board_store::DeletedKind::Board => id
                    .parse()
                    .map(board_store::ErasureSource::Board)
                    .map_err(db::invalid),
            })
            .transpose()
        })
        .await
    }
    async fn record_blob_erasure(&self, key: String) -> Result<()> {
        let ctx = WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            now: board_core::Timestamp::now(),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        self.write(&ctx, move |m| {
            m.conn
                .prepare_cached("INSERT OR IGNORE INTO blob_erasures(key,at) VALUES(?,?)")
                .map_err(db::error)?
                .execute(params![key, m.ctx.now.0])
                .map_err(db::error)?;
            Ok(())
        })
        .await
        .map(|_| ())
    }
    async fn attachment_keys_referenced(
        &self,
        keys: &[String],
    ) -> Result<std::collections::BTreeSet<String>> {
        let keys = keys.to_vec();
        self.read(move |conn, _| attachments::keys_referenced(conn, &keys))
            .await
    }
    async fn recorded_blob_erasures(
        &self,
        keys: &[String],
    ) -> Result<std::collections::BTreeSet<String>> {
        let keys = keys.to_vec();
        self.read(move |conn, _| attachments::recorded_blob_erasures(conn, &keys))
            .await
    }
    async fn attachment_admission(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        agent: AgentId,
    ) -> Result<board_store::AttachmentAdmission> {
        self.read(move |conn, _| attachments::admission(conn, item, comment, agent))
            .await
    }
    async fn attachment_bytes_total(&self) -> Result<u64> {
        self.read(|connection, _| attachments::total_bytes(connection))
            .await
    }
    async fn create_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        path: board_core::WikiPath,
        markdown: String,
        limits: board_core::WikiLimits,
    ) -> Result<Written<board_store::WikiPageHead>> {
        let ctx = crate::wiki::bind_key(
            ctx,
            board,
            crate::wiki::ReplayTarget::Create(&path),
            &markdown,
        );
        self.write_job(
            ctx,
            false,
            move |m| crate::wiki::create(m, board, path, &markdown, limits),
            Some((board, "wiki.create")),
        )
        .await
    }
    async fn update_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: board_core::id::WikiPageId,
        expected_revision: u64,
        markdown: String,
        limits: board_core::WikiLimits,
    ) -> Result<Written<board_store::WikiPageHead>> {
        let ctx = crate::wiki::bind_key(
            ctx,
            board,
            crate::wiki::ReplayTarget::Update(page, expected_revision),
            &markdown,
        );
        self.write_job(
            ctx,
            false,
            move |mutation| {
                crate::wiki::edit(
                    mutation,
                    board,
                    page,
                    expected_revision,
                    crate::wiki::Edit::Replace(&markdown),
                    limits,
                )
            },
            Some((board, "wiki.update")),
        )
        .await
    }
    async fn append_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: board_core::id::WikiPageId,
        expected_revision: u64,
        suffix: String,
        limits: board_core::WikiLimits,
    ) -> Result<Written<board_store::WikiPageHead>> {
        let ctx = crate::wiki::bind_key(
            ctx,
            board,
            crate::wiki::ReplayTarget::Append(page, expected_revision),
            &suffix,
        );
        self.write_job(
            ctx,
            false,
            move |mutation| {
                crate::wiki::edit(
                    mutation,
                    board,
                    page,
                    expected_revision,
                    crate::wiki::Edit::Append(&suffix),
                    limits,
                )
            },
            Some((board, "wiki.append")),
        )
        .await
    }
    async fn read_wiki_page(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        path: &board_core::WikiPath,
        now: Timestamp,
    ) -> Result<Snapshot<board_store::WikiPage>> {
        let (actor, path) = (actor.clone(), path.clone());
        let clock = self.writer_clock.clone();
        let require_member = self.admin_grants_only();
        self.read(move |conn, store| {
            crate::wiki::authorize_page_read(
                conn,
                &actor,
                board,
                now.max(clock.now()),
                require_member,
            )?;
            Ok(Snapshot {
                value: crate::wiki::read(conn, board, path)?,
                cursor: db::head(conn, store)?,
            })
        })
        .await
    }
    async fn list_wiki_pages(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        page: PageRequest,
        now: Timestamp,
    ) -> Result<Page<board_store::WikiPageHead>> {
        let actor = actor.clone();
        let clock = self.writer_clock.clone();
        let require_member = self.admin_grants_only();
        self.read(move |conn, store| {
            crate::wiki::authorize_page_read(
                conn,
                &actor,
                board,
                now.max(clock.now()),
                require_member,
            )?;
            crate::wiki::list(conn, board, &page, db::head(conn, store)?)
        })
        .await
    }
    async fn list_wiki_revisions(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        page: board_core::id::WikiPageId,
        now: Timestamp,
    ) -> Result<Snapshot<Vec<board_store::WikiRevision>>> {
        let actor = actor.clone();
        let clock = self.writer_clock.clone();
        let require_member = self.admin_grants_only();
        self.read(move |conn, store| {
            crate::wiki::authorize_page_read(
                conn,
                &actor,
                board,
                now.max(clock.now()),
                require_member,
            )?;
            Ok(Snapshot {
                value: crate::wiki::history(conn, board, page)?,
                cursor: db::head(conn, store)?,
            })
        })
        .await
    }
    async fn backup(&self, dest: &std::path::Path) -> Result<Vec<board_core::BlobDigest>> {
        let path = self.path.clone();
        let dest = dest.to_owned();
        tokio::task::spawn_blocking(move || attachments::backup(&path, &dest))
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))?
    }
    async fn events_after(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>> {
        if filter.member.is_some() {
            return self.events_after_budgeted(cursor, filter, limit).await;
        }
        let cursor = *cursor;
        let filter = filter.clone();
        self.read(move |c, b| {
            db::check_cursor(c, b, &cursor)?;
            Ok(queries::events(c, cursor, &filter, limit, None, false)?.events)
        })
        .await
    }
    async fn events_after_budgeted(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>> {
        // Without a lookahead row, a continuation means the scan stopped at its deadline.
        let page = self.read_event_page(cursor, filter, limit, false).await?;
        if page.continuation.is_some() {
            return Err(StoreError::QueryBudget(
                "hosted event replay stopped at its deadline".into(),
            ));
        }
        Ok(page.events)
    }
    async fn events_after_page(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<board_store::EventScan> {
        self.read_event_page(cursor, filter, limit, true).await
    }
    fn event_delivery_cursor(
        &self,
        continuation: Cursor,
        filter: &EventFilter,
        delivered: Cursor,
    ) -> Result<Cursor> {
        self.scan_continuations
            .delivered_token(continuation, filter, delivered)
    }
}
fn move_one(
    m: &mut Mutation<'_>,
    id: ItemId,
    to: MoveTo,
    message: Option<StatusMessage>,
    pre: Precondition,
) -> Result<ItemTransition> {
    let mut t: ItemDetail = db::one(m.conn, "items", id, "item")?;
    db::project_item_detail(m.conn, &mut t)?;
    item_member(m, t.card.board_id)?;
    precondition(&t.card, pre)?;
    enforce_move_policy(m, &t.card, false)?;
    let old = t.card.clone();
    let old_open = is_open(m.conn, old.status_id)?;
    let status = target(
        m,
        t.card.board_id,
        t.card.kind,
        Some(to.status),
        StatusCategory::Backlog,
    )?;
    guard_duplicate_entry(m, &t.card, old.status_id, &status)?;
    relocate(m, &mut t, &status, to.position)?;
    let cleared_relation = if old_open && !is_open(m.conn, t.card.status_id)? {
        None
    } else if !old_open && is_open(m.conn, t.card.status_id)? {
        clear_duplicate_relation(m, &mut t, RelationChangeReason::Reopened)?
    } else {
        None
    };
    // Rank generation can re-space the column, including this item.
    // Compare with that persisted state rather than its stale old rank.
    let persisted: ItemDetail = db::one(m.conn, "items", id, "item")?;
    if t.card.status_id != persisted.card.status_id || t.card.rank != persisted.card.rank {
        changed(m, &mut t)?;
        let mut changes =
            status_changes(m.conn, old.status_id, t.card.status_id)?.unwrap_or_default();
        append_transition_changes(&mut changes, cleared_relation.as_ref());
        m.emit(
            t.card.board_id,
            Some(id),
            EventBody::ItemMoved {
                item: t.card.clone(),
                from_status: old.status_id,
                changes: (!changes.is_empty()).then_some(changes),
                reason: MoveReason::Move,
                message,
                cleared_relation: cleared_relation.clone(),
            },
        )?;
        if old_open != is_open(m.conn, t.card.status_id)?
            && let ItemId::Task(task) = id
        {
            refresh_dependents(m, &[t.card.board_id], [(task, cleared_relation.as_ref())])?;
        }
    }
    Ok(ItemTransition {
        item: t.card,
        cleared_relation,
    })
}

fn claim_one(
    m: &mut Mutation<'_>,
    id: ItemId,
    claim: ClaimItem,
    pre: Precondition,
) -> Result<ItemTransition> {
    let mut t: ItemDetail = db::one(m.conn, "items", id, "item")?;
    db::project_item_detail(m.conn, &mut t)?;
    t.subscribers = db::item_subscribers(m.conn, id)?;
    item_member(m, t.card.board_id)?;
    precondition(&t.card, pre)?;
    enforce_move_policy(m, &t.card, true)?;
    let was_open = is_open(m.conn, t.card.status_id)?;
    let was_done = !was_open;
    if was_done && !claim.reopen {
        return Err(StoreError::Conflict(ConflictReason::ItemDone));
    }
    let owner = db::active_agent(m.conn, claim.owner)?;
    if !was_done && t.card.owner.as_ref().map(|o| o.id) == Some(claim.owner) {
        if m.admin_grants_only && !db::is_board_member(m.conn, t.card.board_id, claim.owner)? {
            return Err(StoreError::Forbidden(
                ForbiddenReason::ProposedOwnerNotMember {
                    board: t.card.board_id,
                },
            ));
        }
        return Ok(ItemTransition {
            item: t.card,
            cleared_relation: None,
        });
    }
    if let Some(owner) = &t.card.owner
        && owner.id != claim.owner
        && !claim.steal
    {
        return Err(StoreError::Conflict(ConflictReason::AlreadyOwned {
            owner: owner.clone(),
        }));
    }
    let status = target(
        m,
        t.card.board_id,
        t.card.kind,
        claim.to_status,
        StatusCategory::Active,
    )?;
    guard_duplicate_entry(m, &t.card, t.card.status_id, &status)?;
    let before = t.clone();
    let old = t.card.clone();
    if t.card.status_id != status.id {
        relocate(m, &mut t, &status, Position::Bottom)?;
    }
    let cleared_relation = if was_done && is_open(m.conn, t.card.status_id)? {
        clear_duplicate_relation(m, &mut t, RelationChangeReason::Reopened)?
    } else {
        None
    };
    if m.admin_grants_only {
        db::require_board_member(m.conn, t.card.board_id, owner.id).map_err(|err| match err {
            StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
                StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember {
                    board: t.card.board_id,
                })
            }
            other => other,
        })?;
    } else {
        join(m, t.card.board_id, owner.id, true)?;
    }
    let removed = if t.card.subscriber_ids.contains(&owner.id) {
        t.card.subscriber_ids.retain(|id| *id != owner.id);
        t.subscribers
            .retain(|subscription| subscription.agent.id != owner.id);
        vec![owner.id]
    } else {
        vec![]
    };
    t.card.subscriber_count = u64::try_from(t.card.subscriber_ids.len()).map_err(db::invalid)?;
    t.card.owner = Some(owner);
    t.card.claimed_at = Some(m.ctx.now);
    t.card.reset_owner_activity(old.owner.as_ref(), m.ctx.now);
    t.card.owner_assigned_at = Some(m.ctx.now);
    changed(m, &mut t)?;
    let reason = if was_done {
        HandOffReason::Reopened
    } else if old.owner.is_some() {
        HandOffReason::Stolen
    } else {
        HandOffReason::Claimed
    };
    let mut changes = status_changes(m.conn, old.status_id, t.card.status_id)?.unwrap_or_default();
    append_transition_changes(&mut changes, cleared_relation.as_ref());
    m.emit(
        t.card.board_id,
        Some(id),
        EventBody::ItemClaimed {
            item: t.card.clone(),
            from_status: old.status_id,
            changes: (!changes.is_empty()).then_some(changes),
            previous_owner: old.owner,
            message: claim.message,
            reason: Some(reason),
            cleared_relation: cleared_relation.clone(),
        },
    )?;
    if !removed.is_empty() {
        let changes = subscriber_changes(m.conn, &before, &t)?;
        m.emit(
            t.card.board_id,
            Some(id),
            EventBody::ItemUpdated {
                item: t.card.clone(),
                fields: vec!["subscribers".into()],
                changes: Some(changes),
                dependency_recount_boards: Vec::new(),
            },
        )?;
        m.emit(
            t.card.board_id,
            Some(id),
            EventBody::SubscribersChanged {
                item: t.card.clone(),
                added: vec![],
                removed: agent_refs(m.conn, &removed)?,
            },
        )?;
    }
    if was_open != is_open(m.conn, t.card.status_id)?
        && let ItemId::Task(task) = id
    {
        refresh_dependents(m, &[t.card.board_id], [(task, cleared_relation.as_ref())])?;
    }
    Ok(ItemTransition {
        item: t.card,
        cleared_relation,
    })
}
fn delete_tree(
    m: &mut Mutation<'_>,
    item: ItemDetail,
    start: crate::item_redaction::Start,
) -> Result<u64> {
    let source = item.card.id.to_string();
    let mut stack = vec![(item, false)];
    let mut postorder = Vec::new();
    let mut deleted_ids = HashSet::new();
    // Explicit postorder traversal keeps arbitrarily deep domain trees off
    // the writer thread's call stack while deleting children before parents.
    while let Some((item, visited)) = stack.pop() {
        if visited {
            postorder.push(item);
            continue;
        }
        deleted_ids.insert(item.card.id);
        let children: Vec<ItemDetail> = db::rows(
            m.conn,
            "SELECT data FROM items WHERE parent_id=? ORDER BY id",
            vec![item.card.id.to_string().into()],
        )?;
        stack.push((item.clone(), true));
        stack.extend(children.into_iter().rev().map(|child| (child, false)));
    }

    crate::favorites::notify_delete(m, &deleted_ids)?;
    let mut removed_by_dependent: BTreeMap<TaskId, Vec<ItemSnapshot>> = BTreeMap::new();
    let mut removed_by_dependency =
        BTreeMap::<TaskId, (Vec<ItemSnapshot>, Vec<ItemSnapshot>)>::new();
    for deleted in &postorder {
        let ItemId::Task(dependency) = deleted.card.id else {
            continue;
        };
        for source in dependency_ids(m.conn, dependency)? {
            if deleted_ids.contains(&ItemId::Task(source)) {
                continue;
            }
            let dependency_item: ItemDetail = db::one(m.conn, "items", source, "dependency task")?;
            let snapshot =
                item_snapshot_from_card(m.conn, &deleted.card, dependency_item.card.board_id)?;
            removed_by_dependency
                .entry(source)
                .or_default()
                .1
                .push(snapshot);
        }
        let dependents: Vec<ItemDetail> = db::rows(
            m.conn,
            "SELECT i.data FROM task_deps AS d INDEXED BY task_deps_reverse
             JOIN items AS i ON i.id=d.task
             WHERE d.depends_on=? ORDER BY i.number,i.id",
            vec![dependency.to_string().into()],
        )?;
        for dependent in dependents {
            if deleted_ids.contains(&dependent.card.id) {
                continue;
            }
            let ItemId::Task(task) = dependent.card.id else {
                return Err(StoreError::Internal(
                    "task dependency references a project".into(),
                ));
            };
            m.remember_blocker_boards(task)?;
            let snapshot =
                item_snapshot_on_board(m.conn, deleted.card.id, dependent.card.board_id)?;
            removed_by_dependent.entry(task).or_default().push(snapshot);
        }
    }
    for snapshots in removed_by_dependent.values_mut() {
        snapshots.sort_by_key(|snapshot| (snapshot.number, snapshot.id));
    }
    // Everything that the delete removes, read before any row goes.
    let deleted = postorder
        .iter()
        .map(|item| item.card.id)
        .collect::<Vec<_>>();
    let removal = crate::item_redaction::Removal::collect(m.conn, &deleted, None, source, start)?;

    let mut count = 0;
    for deleted in postorder {
        // Parent counters may have been updated by an earlier child deletion.
        let item: ItemDetail = db::one(m.conn, "items", deleted.card.id, "item")?;
        let card = item.card;
        cleanup_item_relations(m, card.id, &deleted_ids)?;
        attachments::subtract_item_quota(m.conn, card.board_id, card.id)?;
        m.conn
            .execute("DELETE FROM items WHERE id=?", [card.id.to_string()])
            .map_err(db::error)?;
        m.emit(
            card.board_id,
            Some(card.id),
            EventBody::ItemDeleted {
                item_id: card.id,
                kind: card.kind,
                project_id: card.project_id,
                status_id: card.status_id,
                version: card.version,
                parent_id: card.parent_id,
            },
        )?;
        if let Some(project) = card.project_id {
            project_counter(m, project, -1, -i64::from(is_open(m.conn, card.status_id)?))?;
        }
        if let Some(parent) = card.parent_id {
            m.counter(parent, -1, -i64::from(is_open(m.conn, card.status_id)?))?;
        }
        count += 1;
    }
    let dependents: Vec<_> = removed_by_dependent
        .keys()
        .map(|&id| (id, Vec::new()))
        .collect();
    refresh_dependent_items(m, dependents, removed_by_dependent, &[])?;
    emit_dependents_changes(m, removed_by_dependency)?;
    // Last, after the delete wrote its own events.
    removal.apply(m)?;
    Ok(count)
}

fn cleanup_item_relations(
    m: &mut Mutation<'_>,
    deleting: ItemId,
    deleted_items: &HashSet<ItemId>,
) -> Result<()> {
    let rows = {
        let mut statement = m
            .conn
            // One indexed search per endpoint (the primary key, then the
            // reverse index): `a=? OR b=?` scans the table, once per deleted
            // item inside the writer transaction.
            .prepare(
                "SELECT kind,a,b FROM item_relations WHERE kind IN ('duplicates','related') AND a=?1
                 UNION ALL SELECT kind,a,b FROM item_relations WHERE b=?1
                 ORDER BY 1,2,3",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(params![deleting.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(db::error)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db::error)?
    };
    for (kind, raw_a, raw_b) in rows {
        let a: ItemId = raw_a.parse().map_err(db::invalid)?;
        let b: ItemId = raw_b.parse().map_err(db::invalid)?;
        let survivor = if a == deleting { b } else { a };
        if deleted_items.contains(&survivor) {
            m.conn
                .execute(
                    "DELETE FROM item_relations WHERE kind=? AND a=? AND b=?",
                    params![kind, a.to_string(), b.to_string()],
                )
                .map_err(db::error)?;
            continue;
        }
        match kind.as_str() {
            "duplicates" if b == deleting => {
                let canonical_ref = related_item_ref(m.conn, deleting)?;
                let mut duplicate: ItemDetail =
                    db::one(m.conn, "items", survivor, "duplicate task")?;
                m.conn
                    .execute(
                        "DELETE FROM item_relations WHERE kind='duplicates' AND a=? AND b=?",
                        params![a.to_string(), b.to_string()],
                    )
                    .map_err(db::error)?;
                duplicate.card.duplicate_of = None;
                changed_without_activity(m, &mut duplicate)?;
                emit_relations_changed(
                    m,
                    survivor,
                    Vec::new(),
                    vec![relation_to(canonical_ref, RelationKind::Duplicates)],
                    RelationChangeReason::Deleted,
                    true,
                    true,
                )?;
            }
            "duplicates" => {
                let duplicate_ref = related_item_ref(m.conn, deleting)?;
                m.conn
                    .execute(
                        "DELETE FROM item_relations WHERE kind='duplicates' AND a=? AND b=?",
                        params![a.to_string(), b.to_string()],
                    )
                    .map_err(db::error)?;
                emit_relations_changed(
                    m,
                    survivor,
                    Vec::new(),
                    vec![relation_to(duplicate_ref, RelationKind::DuplicatedBy)],
                    RelationChangeReason::Deleted,
                    true,
                    false,
                )?;
            }
            "related" => {
                let related_ref = related_item_ref(m.conn, deleting)?;
                m.conn
                    .execute(
                        "DELETE FROM item_relations WHERE kind='related' AND a=? AND b=?",
                        params![a.to_string(), b.to_string()],
                    )
                    .map_err(db::error)?;
                emit_relations_changed(
                    m,
                    survivor,
                    Vec::new(),
                    vec![relation_to(related_ref, RelationKind::Related)],
                    RelationChangeReason::Deleted,
                    true,
                    false,
                )?;
            }
            _ => return Err(StoreError::Internal("unknown stored relation kind".into())),
        }
    }
    Ok(())
}

pub(crate) fn save_agent(conn: &rusqlite::Connection, agent: &board_core::Agent) -> Result<()> {
    conn.execute("UPDATE agents SET display_name=?,harness=?,harness_ref=?,state=?,last_seen_at=?,parent=?,expires_at=?,data=? WHERE id=?",params![agent.display_name,agent.harness.map(|h|db::enum_text(&h)).transpose()?,agent.harness_ref,db::enum_text(&agent.state)?,agent.last_seen_at.map(|t|t.0),agent.parent.as_ref().map(|parent|parent.id.to_string()),agent.expires_at.map(|at|at.0),db::encode(agent)?,agent.id.to_string()]).map_err(db::error)?;
    Ok(())
}

fn resolve_agent_id(
    conn: &rusqlite::Connection,
    lookup: &board_core::AgentLookup,
) -> Result<board_core::AgentId> {
    let id = match lookup {
        board_core::AgentLookup::Id(id) => *id,
        board_core::AgentLookup::Name(name) => conn
            .query_row(
                "SELECT id FROM agents WHERE name=?",
                [name.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db::error)?
            .ok_or(StoreError::NotFound { what: "agent" })?
            .parse()
            .map_err(db::invalid)?,
    };
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id=?)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    if exists {
        Ok(id)
    } else {
        Err(StoreError::NotFound { what: "agent" })
    }
}

fn resolve_parent(
    conn: &rusqlite::Connection,
    lookup: &board_core::AgentLookup,
    now: Timestamp,
) -> Result<board_core::Agent> {
    let id = match resolve_agent_id(conn, lookup) {
        Ok(id) => id,
        Err(StoreError::NotFound { .. }) => {
            return Err(StoreError::Invalid(
                "parent must name an existing active agent".into(),
            ));
        }
        Err(error) => return Err(error),
    };
    let parent: board_core::Agent = db::one(conn, "agents", id, "agent")?;
    if parent.state != board_core::AgentState::Active
        || parent
            .expires_at
            .is_some_and(|expires_at| expires_at <= now)
    {
        return Err(StoreError::Invalid(
            "parent must name an existing active agent".into(),
        ));
    }
    Ok(parent)
}

fn release_owned_items(
    m: &mut Mutation<'_>,
    owner: AgentId,
    board: Option<BoardId>,
    open_only: bool,
    reason: HandOffReason,
    detail: Option<ReleaseDetail>,
) -> Result<()> {
    let mut sql = String::from("SELECT i.data FROM items i WHERE i.owner=?");
    let mut values = vec![Value::Text(owner.to_string())];
    if open_only {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM statuses s WHERE s.id=i.status_id AND s.category!='done')",
        );
    }
    if let Some(board) = board {
        sql.push_str(" AND i.board_id=?");
        values.push(Value::Text(board.to_string()));
    }
    sql.push_str(" ORDER BY i.id");
    let owned: Vec<ItemDetail> = db::rows(m.conn, &sql, values)?;
    for mut item in owned {
        let previous_owner =
            item.card.owner.clone().ok_or_else(|| {
                StoreError::Internal("owner index returned an unowned item".into())
            })?;
        let from_status = item.card.status_id;
        item.card.owner = None;
        item.card.claimed_at = None;
        item.card.owner_active_at = None;
        item.card.owner_assigned_at = None;
        changed_without_activity(m, &mut item)?;
        m.emit(
            item.card.board_id,
            Some(item.card.id),
            EventBody::ItemReleased {
                item: item.card.clone(),
                from_status,
                changes: None,
                previous_owner,
                message: None,
                reason: Some(reason),
                detail,
                cleared_relation: None,
            },
        )?;
    }
    Ok(())
}

fn disable_agent(
    m: &mut Mutation<'_>,
    id: board_core::AgentId,
    detail: Option<ReleaseDetail>,
) -> Result<board_core::Agent> {
    let mut agent: board_core::Agent = db::one(m.conn, "agents", id, "agent")?;
    if agent.state == board_core::AgentState::Disabled {
        return Ok(agent);
    }
    agent.state = board_core::AgentState::Disabled;
    save_agent(m.conn, &agent)?;
    m.revoked_agents.push(id);
    crate::delivery::cancel_agent(m.conn, id, m.ctx.now)?;
    release_owned_items(m, id, None, false, HandOffReason::AgentDisabled, detail)?;
    // Phase 10: a board left without an active admin promotes its
    // longest-standing active member in this transaction (disable or expiry).
    promote_admins_after_disable(m, id)?;
    m.emit(
        None,
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

fn remove_agent_memberships(m: &mut Mutation<'_>, agent: &board_core::AgentRef) -> Result<()> {
    let boards: Vec<board_core::BoardId> = {
        let mut statement = m
            .conn
            .prepare("SELECT board_id FROM board_members WHERE agent_id=? ORDER BY board_id")
            .map_err(db::error)?;
        let rows = statement
            .query_map([agent.id.to_string()], |row| row.get::<_, String>(0))
            .map_err(db::error)?;
        rows.map(|row| row.map_err(db::error)?.parse().map_err(db::invalid))
            .collect::<Result<Vec<_>>>()?
    };
    for board in boards {
        remove_membership(m, board, agent.clone(), false, false)?;
    }
    Ok(())
}

/// Whether the guard refuses any key or string of `card`.
fn card_holds_token(card: &ItemCard) -> bool {
    let Ok(value) = serde_json::to_value(card) else {
        return true;
    };
    crate::token_pass::json_holds_token(&value)
}

/// The waits that one sweep did not mark, by class. Only the counts are
/// logged: never the text of a wait, an id or an error.
#[derive(Default)]
struct MarkSkips {
    /// A wait whose text or card the guard refuses.
    refused: u64,
    /// A wait whose card cannot be read.
    unreadable_card: u64,
    /// A wait whose event or notice cannot be written.
    emit_failed: u64,
}

impl MarkSkips {
    fn log(&self) {
        if self.refused + self.unreadable_card + self.emit_failed > 0 {
            tracing::warn!(
                refused = self.refused,
                unreadable_card = self.unreadable_card,
                emit_failed = self.emit_failed,
                "expiry.marker.rows_skipped"
            );
        }
    }
}

/// Why one wait got no marker.
enum Skip {
    Refused,
    UnreadableCard,
    EmitFailed,
}

/// Writes one `target_expired` event for each active wait on an expired
/// non-human agent, in the order the waits began, without changing the item
/// cards or their versions. It reads the wait ids first and then one stored
/// card at a time. No step of a marker fails the sweep: each wait runs in its
/// own savepoint, and a wait that cannot be marked is rolled back, counted in
/// `skips` and left as it is, so the disable of the agent still commits.
fn mark_expired_waits(m: &mut Mutation<'_>, agent: AgentId, skips: &mut MarkSkips) -> Result<()> {
    stop_outside_a_transaction(m)?;
    let Ok(ids) = active_wait_ids(m, agent) else {
        stop_outside_a_transaction(m)?;
        skips.unreadable_card += 1;
        return Ok(());
    };
    for (wait_id, item_id) in ids {
        stop_outside_a_transaction(m)?;
        let inbox_events = m.inbox_events.len();
        m.conn
            .execute_batch("SAVEPOINT marker")
            .map_err(db::error)?;
        match wait_id
            .zip(item_id)
            .ok_or(Skip::UnreadableCard)
            .and_then(|(wid, iid)| {
                let wid = wid.parse::<WaitId>().map_err(|_| Skip::UnreadableCard)?;
                let iid = iid.parse::<ItemId>().map_err(|_| Skip::UnreadableCard)?;
                mark_wait(m, agent, iid, wid)
            }) {
            Ok(()) => m.conn.execute_batch("RELEASE marker").map_err(db::error)?,
            Err(skip) => {
                m.inbox_events.truncate(inbox_events);
                m.conn
                    .execute_batch("ROLLBACK TO marker; RELEASE marker")
                    .map_err(db::error)?;
                match skip {
                    Skip::Refused => skips.refused += 1,
                    Skip::UnreadableCard => skips.unreadable_card += 1,
                    Skip::EmitFailed => skips.emit_failed += 1,
                }
            }
        }
    }
    Ok(())
}

/// A marker needs the transaction of the write. When the connection is in
/// autocommit, the pass stops with an error.
fn stop_outside_a_transaction(m: &Mutation<'_>) -> Result<()> {
    if m.conn.is_autocommit() {
        return Err(StoreError::Internal(
            "the expiry marker pass has no transaction".into(),
        ));
    }
    Ok(())
}

/// Active `(wait_id, item_id)` rows waiting on `agent`, oldest first.
fn active_wait_ids(
    m: &Mutation<'_>,
    agent: AgentId,
) -> Result<Vec<(Option<String>, Option<String>)>> {
    let mut statement = m
        .conn
        .prepare(
            "SELECT w.wait_id,w.item_id FROM item_waits w INDEXED BY item_waits_active_agent_since \
             WHERE w.agent_id=?1 AND w.state='active' ORDER BY w.since,w.item_id,w.wait_id",
        )
        .map_err(db::error)?;
    let rows = statement
        .query_map([agent.to_string()], |row| {
            let text = |idx| -> rusqlite::Result<Option<String>> {
                match row.get::<_, rusqlite::types::Value>(idx)? {
                    rusqlite::types::Value::Text(value) => Ok(Some(value)),
                    _ => Ok(None),
                }
            };
            Ok((text(0)?, text(1)?))
        })
        .map_err(db::error)?;
    rows.map(|row| row.map_err(db::error)).collect()
}

/// Marks one wait expired without bumping `items.version` or `updated_at`.
fn mark_wait(
    m: &mut Mutation<'_>,
    agent: AgentId,
    item_id: ItemId,
    wait_id: WaitId,
) -> std::result::Result<(), Skip> {
    struct MarkWaitRow {
        card_json: String,
        data_json: String,
        board_column: String,
        on_col: Option<String>,
        by_col: Option<String>,
        q_col: Option<String>,
        since_col: Option<i64>,
    }
    let row = crate::waits::get_by_id(m.conn, item_id, wait_id)
        .map_err(|_| Skip::UnreadableCard)?
        .filter(|w| w.is_active() && w.agent_id == agent)
        .ok_or(Skip::UnreadableCard)?;
    let stored = m
        .conn
        .query_row(
            "SELECT card,data,board_id,waiting_on,waiting_by,waiting_question,waiting_since FROM items WHERE id=?1",
            [item_id.to_string()],
            |r| {
                Ok(MarkWaitRow {
                    card_json: r.get(0)?,
                    data_json: r.get(1)?,
                    board_column: r.get(2)?,
                    on_col: r.get(3)?,
                    by_col: r.get(4)?,
                    q_col: r.get(5)?,
                    since_col: r.get(6)?,
                })
            },
        )
        .map_err(|_| Skip::UnreadableCard)?;
    let mut card: ItemCard = db::decode(&stored.card_json).map_err(|_| Skip::UnreadableCard)?;
    let card_matches_single = card.waiting_on.as_ref().map(|a| a.id.to_string()) == stored.on_col
        && card.waiting_by.as_ref().map(|a| a.id.to_string()) == stored.by_col
        && card.waiting_question == stored.q_col
        && card.waiting_since.map(|t| t.0) == stored.since_col;
    let wait_on_card = card
        .waits
        .iter()
        .any(|w| w.wait_id == wait_id && w.agent.id == agent);
    if card.id != item_id
        || card.board_id != row.board_id
        || card.board_id.to_string() != stored.board_column
        || !card_matches_single
        || !wait_on_card
    {
        return Err(Skip::UnreadableCard);
    }
    let snapshot = row.to_snapshot();
    if wait_text_is_refused(m, Some(&snapshot), &card).map_err(|_| Skip::UnreadableCard)?
        || card_holds_token(&card)
    {
        return Err(Skip::Refused);
    }
    m.conn
        .execute(
            "UPDATE item_waits SET target_expired=1 WHERE wait_id=?1 AND state='active'",
            [wait_id.to_string()],
        )
        .map_err(|_| Skip::EmitFailed)?;
    for entry in &mut card.waits {
        if entry.wait_id == wait_id {
            entry.target_expired = true;
        }
    }
    let encoded_card = db::encode(&card).map_err(|_| Skip::EmitFailed)?;
    if let Ok(mut detail) = db::decode::<ItemDetail>(&stored.data_json) {
        detail.card.waits.clone_from(&card.waits);
        let encoded_detail = db::encode(&detail).map_err(|_| Skip::EmitFailed)?;
        m.conn
            .execute(
                "UPDATE items SET card=?1,data=?2 WHERE id=?3",
                params![encoded_card, encoded_detail, item_id.to_string()],
            )
            .map_err(|_| Skip::EmitFailed)?;
    } else {
        m.conn
            .execute(
                "UPDATE items SET card=?1 WHERE id=?2",
                params![encoded_card, item_id.to_string()],
            )
            .map_err(|_| Skip::EmitFailed)?;
    }
    let board_id = card.board_id;
    m.emit_marker(
        board_id,
        item_id,
        EventBody::ItemUpdated {
            item: card,
            fields: vec!["waiting_on".into()],
            changes: Some(vec![ItemChange::WaitingOn {
                from: Some(snapshot.clone()),
                to: Some(snapshot),
                comment: None,
                answers: None,
                reactivated: false,
                target_expired: true,
                clear_kind: None,
                forced: false,
                reason: None,
            }]),
            dependency_recount_boards: Vec::new(),
        },
    )
    .map_err(|_| Skip::EmitFailed)
}

pub(crate) fn waiting_snapshot(card: &ItemCard) -> Option<WaitingSnapshot> {
    Some(WaitingSnapshot {
        agent: card.waiting_on.clone()?,
        question: card.waiting_question.clone()?,
        wait_id: card.wait_id,
        questions: card.waiting_questions.clone().map(Vec::into_boxed_slice),
        asker: card.waiting_by.clone().map(Box::new),
    })
}

pub(crate) const WAIT_TEXT_REFUSED: &str = "the stored wait text cannot be used again";

fn text_is_refused(text: &str) -> bool {
    board_core::holds_token(text.trim())
}

fn snapshot_text_is_refused(snapshot: &WaitingSnapshot) -> bool {
    let asker_name = snapshot.asker.as_deref().map(|a| a.name.as_str());
    if text_is_refused(&snapshot.question)
        || text_is_refused(snapshot.agent.name.as_str())
        || asker_name.is_some_and(text_is_refused)
    {
        return true;
    }
    snapshot
        .questions
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|question| {
            text_is_refused(&question.id)
                || text_is_refused(&question.header)
                || text_is_refused(&question.question)
                || question.context.as_deref().is_some_and(text_is_refused)
                || question.options.iter().any(|option| {
                    text_is_refused(&option.label)
                        || option.description.as_deref().is_some_and(text_is_refused)
                })
        })
}

fn card_text_is_refused(card: &ItemCard) -> bool {
    text_is_refused(card.title.as_str())
        || card
            .key
            .as_ref()
            .map(board_core::ItemKey::as_str)
            .is_some_and(text_is_refused)
        || card
            .owner
            .as_ref()
            .map(|owner| owner.name.as_str())
            .is_some_and(text_is_refused)
}

/// Whether any text that the operation restores or emits is text that a new wait would refuse.
fn wait_text_is_refused(
    m: &Mutation<'_>,
    snapshot: Option<&WaitingSnapshot>,
    card: &ItemCard,
) -> Result<bool> {
    let board_slug: String = m
        .conn
        .query_row(
            "SELECT slug FROM boards WHERE id=?",
            [card.board_id.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    Ok(snapshot.is_some_and(snapshot_text_is_refused)
        || card_text_is_refused(card)
        || text_is_refused(&board_slug)
        || text_is_refused(m.ctx.actor.name()))
}

/// Whether any text that a replayed `answer_wait` result emits is text that a new wait would
/// refuse.
pub(crate) fn replayed_answer_is_refused(answered: &WaitAnswered) -> bool {
    let structured_refused = answered.comment.structured.as_ref().is_some_and(|group| {
        group.answers.iter().any(|answer| {
            text_is_refused(&answer.question_id)
                || answer
                    .selected
                    .iter()
                    .any(|option| text_is_refused(&option.label))
                || answer.freeform.as_deref().is_some_and(text_is_refused)
        })
    });
    text_is_refused(answered.comment.body.as_str())
        || text_is_refused(answered.comment.author.name.as_str())
        || structured_refused
        || card_text_is_refused(&answered.item)
        || waiting_snapshot(&answered.item)
            .as_ref()
            .is_some_and(snapshot_text_is_refused)
}

/// Refuses any structured question whose attachment context does not belong to
/// the item's current board.
fn check_wait_question_contexts(
    conn: &rusqlite::Connection,
    board: BoardId,
    questions: &[board_core::WaitQuestion],
) -> Result<()> {
    for question in questions {
        if let Some(attachment) = question
            .context
            .as_deref()
            .and_then(|context| context.parse::<board_core::AttachmentId>().ok())
        {
            let on_board: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM attachments WHERE id=? AND board_id=?)",
                    params![attachment.to_string(), board.to_string()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            if !on_board {
                return Err(StoreError::Invalid(
                    "question.context must name an attachment on the item's board".into(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum WaitMode {
    Single { replace: bool },
    Redirect,
    Multiple,
}

fn check_wait_slot(blocking: Option<&crate::waits::WaitRow>) -> Result<()> {
    if let Some(wait) = blocking {
        return Err(StoreError::Conflict(ConflictReason::WaitExists {
            wait_id: wait.wait_id,
            agent: Box::new(wait.data.agent.clone()),
            asker: wait.data.asker.clone().map(Box::new),
        }));
    }
    Ok(())
}

fn set_waiting(
    m: &mut Mutation<'_>,
    id: ItemId,
    waiting: SetWaiting,
    mode: WaitMode,
    replace_wait: Option<WaitId>,
    pre: Precondition,
) -> Result<board_store::WaitSet> {
    let waiting = waiting.validate()?;
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    item_member(m, item.card.board_id)?;
    if let Some(questions) = waiting.questions.as_deref() {
        check_wait_question_contexts(m.conn, item.card.board_id, questions)?;
    }
    if m.ctx.actor.id() == Some(waiting.agent) {
        return Err(StoreError::Invalid("cannot wait on yourself".into()));
    }
    let asker_id = m.ctx.actor.id();
    let existing = match mode {
        WaitMode::Multiple => {
            let current = crate::waits::active_for_key(m.conn, id, waiting.agent)?;
            check_wait_slot(current.as_ref().filter(|row| row.asker_id != asker_id))?;
            current
        }
        WaitMode::Redirect => {
            let rows = crate::waits::active_for_item(m.conn, id)?;
            let mine = rows.iter().filter(|row| row.asker_id == asker_id);
            let count = mine.clone().count();
            if count > 1 {
                let choices = mine
                    .map(|row| format!("{} ({})", row.data.agent, row.wait_id))
                    .collect::<Vec<_>>();
                return Err(ConflictReason::AmbiguousWait {
                    count: u64::try_from(count).map_err(db::invalid)?,
                    hint: Some(format!("your waits: {}", choices.join(", "))),
                }
                .into());
            }
            check_wait_slot(rows.iter().find(|row| row.agent_id == waiting.agent))?;
            rows.into_iter().find(|row| row.asker_id == asker_id)
        }
        WaitMode::Single { replace } => {
            let mut rows = crate::waits::active_for_item(m.conn, id)?;
            check_wait_slot(rows.iter().find(|row| row.asker_id != asker_id))?;
            if rows.len() > 1 {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    hint: None,
                    count: u64::try_from(rows.len()).map_err(db::invalid)?,
                }));
            }
            if !replace {
                check_wait_slot(rows.first().filter(|row| row.agent_id != waiting.agent))?;
            }
            rows.pop()
        }
    };
    if let Some(expected_wid) = replace_wait
        && existing
            .as_ref()
            .is_none_or(|row| row.wait_id != expected_wid)
    {
        return Err(StoreError::Conflict(ConflictReason::WaitCleared));
    }
    if existing.is_none() {
        let active_count = crate::waits::active_for_item(m.conn, id)?.len();
        if active_count >= board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM {
            return Err(StoreError::Conflict(ConflictReason::TooManyWaits {
                limit: u64::try_from(board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM)
                    .map_err(db::invalid)?,
            }));
        }
    }
    precondition(&item.card, pre)?;
    let agent = db::active_agent_at(m.conn, waiting.agent, m.now_at_write)?;
    let question = waiting.question.into_string();
    let before = item.clone();
    join(m, item.card.board_id, agent.id, true)?;
    let from = if let Some(old) = &existing {
        crate::waits::mark_ended(
            m.conn,
            old,
            "replaced",
            m.ctx.now,
            asker_id,
            None,
            board_core::WaitClearKind::Replaced,
            None,
        )?;
        Some(old.to_snapshot())
    } else {
        None
    };
    let new_row = crate::waits::WaitRow {
        wait_id: WaitId::new(),
        item_id: id,
        board_id: item.card.board_id,
        agent_id: agent.id,
        asker_id,
        state: "active".to_owned(),
        question,
        since: m.ctx.now,
        ended_at: None,
        ended_by: None,
        ended_comment: None,
        target_expired: false,
        data: crate::waits::StoredWaitData {
            agent,
            asker: m.ctx.actor.as_agent().cloned(),
            questions: waiting.questions,
            clear_kind: None,
            clear_reason: None,
        },
    };
    crate::waits::insert_active(m.conn, &new_row, item.card.number)?;
    let to = Some(new_row.to_snapshot());
    crate::waits::sync_projection(m.conn, &mut item)?;
    changed(m, &mut item)?;
    m.emit_with_before(
        item.card.board_id,
        Some(id),
        EventBody::ItemUpdated {
            item: item.card.clone(),
            fields: vec!["waiting_on".into()],
            changes: Some(vec![ItemChange::WaitingOn {
                clear_kind: from.as_ref().map(|_| board_core::WaitClearKind::Replaced),
                from,
                to,
                comment: None,
                answers: None,
                reactivated: false,
                target_expired: false,
                forced: false,
                reason: None,
            }]),
            dependency_recount_boards: Vec::new(),
        },
        before,
    )?;
    Ok(board_store::WaitSet::new(
        item.card,
        existing
            .as_ref()
            .map(|old| (old.wait_id, old.question.as_str())),
    ))
}

fn answer_wait(
    m: &mut Mutation<'_>,
    id: ItemId,
    answer: AnswerWait,
    pre: Precondition,
) -> Result<WaitAnswered> {
    let expected_wait = answer.wait.ok_or_else(|| {
        StoreError::Invalid("wait is required: pass your active or eligible ended wait_id".into())
    })?;
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    item.mentions = db::item_mentions(m.conn, id)?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    item_member(m, item.card.board_id)?;
    let hosted = m.admin_grants_only && !m.ctx.actor.is_local_admin();

    let (stored_row, fallback_snapshot) = match crate::waits::get_by_id(m.conn, id, expected_wait)?
    {
        Some(row) if row.is_active() => (Some(row), None),
        Some(row)
            if row.is_late_answerable()
                && item.card.duplicate_of.is_none()
                && (!hosted || row.board_id == item.card.board_id) =>
        {
            (Some(row), None)
        }
        Some(_) => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
        None => match queries::ended_wait(
            m.conn,
            id,
            hosted.then_some(item.card.board_id).zip(m.ctx.actor.id()),
        )? {
            Some(ended)
                if ended.wait_id == expected_wait
                    && ended.kind.allows_late_answer()
                    && item.card.duplicate_of.is_none() =>
            {
                (None, Some(ended.snapshot))
            }
            _ => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
        },
    };
    let snapshot = stored_row
        .as_ref()
        .map(crate::waits::WaitRow::to_snapshot)
        .or(fallback_snapshot)
        .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?;
    let no_group =
        || StoreError::Invalid("this wait does not have a structured question group".into());
    let questions = snapshot.questions.as_deref().ok_or_else(no_group)?;

    let author_id = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if snapshot.agent.id != author_id {
        return Err(StoreError::Forbidden(
            board_store::ForbiddenReason::WaitTargetOnly,
        ));
    }
    if wait_text_is_refused(m, Some(&snapshot), &item.card)? {
        return Err(StoreError::Invalid(WAIT_TEXT_REFUSED.into()));
    }
    precondition(&item.card, pre)?;
    let resolved_answers = resolve_wait_answers(questions, answer.answers)?;
    let rendered = render_wait_answers(questions, &resolved_answers)?;
    let body = CommentBody::parse(&rendered)?;
    let structured = StructuredWaitAnswers {
        wait_id: expected_wait,
        answers: resolved_answers.clone(),
    };
    let before = item.clone();
    let author = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let mut mention_outcome = board_core::MentionOutcome::default();
    let reconciled = reconcile_mentions(m, body.as_str(), &[])?;
    let comment_id = CommentId::new();
    let mention_change = mention_change(
        board_core::MentionSource::Comment { comment_id },
        &reconciled,
    );
    let source_id = comment_id.to_string();
    persist_source_mentions(m, id, "comment", &source_id, &reconciled.occurrences)?;
    merge_mention_outcome(&mut mention_outcome, &reconciled);
    apply_mention_subscriptions(m, &mut item, &reconciled.added, &mut mention_outcome)?;
    let subscriber_changes = subscriber_changes(m.conn, &before, &item)?;
    let (added_subscribers, removed_subscribers) = subscriber_event_changes(&subscriber_changes);
    let comment = Comment {
        id: comment_id,
        item_id: id,
        author,
        body,
        kind: CommentKind::Comment,
        mentions: reconciled.occurrences,
        created_at: m.ctx.now,
        reply_to: None,
        resolved_at: None,
        resolved_by: None,
        resolved_by_comment: None,
        attachments: Vec::new(),
        structured: Some(structured),
        surface: m.ctx.stored_surface(),
        client_session: m.ctx.stored_client_session().map(str::to_owned),
        revision: 0,
        edited_at: None,
        deleted_at: None,
        deleted_by: None,
        redacted: false,
        reactions: Vec::new(),
    };
    m.conn
        .execute(
            "INSERT INTO comments(id,item_id,created_at,author,author_name,data) VALUES(?,?,?,?,?,?)",
            params![
                comment.id.to_string(),
                id.to_string(),
                comment.created_at.0,
                comment.author.id.to_string(),
                comment.author.name.as_str(),
                db::encode(&comment)?
            ],
        )
        .map_err(db::error)?;

    persist_thread_participants(m, &comment)?;
    item.card.comment_count += 1;
    let owner_activity = refresh_owner_activity_for_actor(m, &mut item.card);
    if let Some(row) = &stored_row {
        crate::waits::mark_ended(
            m.conn,
            row,
            "answered",
            m.ctx.now,
            Some(author_id),
            Some(comment.id),
            board_core::WaitClearKind::Answered,
            None,
        )?;
    }
    crate::waits::sync_projection(m.conn, &mut item)?;
    changed_without_activity(m, &mut item)?;

    let mention_changes = mention_change.map(|change| vec![change]);
    let notice_start = m.mention_notices.len();
    m.emit(
        item.card.board_id,
        Some(id),
        EventBody::CommentAdded {
            comment: comment.clone(),
            comment_count: item.card.comment_count,
            reply_to: None,
            changes: mention_changes,
        },
    )?;
    mention_outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
    if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
        let suppressed = added_subscribers
            .iter()
            .map(|agent| agent.id)
            .collect::<Vec<_>>();
        m.emit_suppressing_recipients(
            item.card.board_id,
            Some(id),
            EventBody::SubscribersChanged {
                item: item.card.clone(),
                added: added_subscribers,
                removed: removed_subscribers,
            },
            &suppressed,
        )?;
    }
    m.emit_with_before(
        item.card.board_id,
        Some(id),
        EventBody::ItemUpdated {
            item: item.card.clone(),
            fields: vec!["waiting_on".into()],
            changes: Some(vec![ItemChange::WaitingOn {
                from: Some(snapshot),
                to: None,
                comment: Some(comment.id),
                answers: Some(resolved_answers.into_boxed_slice()),
                reactivated: false,
                target_expired: false,
                clear_kind: Some(board_core::WaitClearKind::Answered),
                forced: false,
                reason: None,
            }]),
            dependency_recount_boards: Vec::new(),
        },
        before,
    )?;
    if let Some(owner) = owner_activity {
        emit_owner_activity(m, &item.card, owner)?;
    }
    let comment_count = item.card.comment_count;
    Ok(WaitAnswered {
        item: item.card,
        comment,
        comment_count,
    })
}

fn reactivate_wait(
    m: &mut Mutation<'_>,
    id: ItemId,
    expected: Option<WaitId>,
    mode: WaitMode,
    pre: Precondition,
) -> Result<ItemCard> {
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    milestones::project_milestones(m.conn, [&mut item.card])?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    if !m.ctx.actor.is_local_admin() {
        item_member(m, item.card.board_id)?;
    }
    if item.card.duplicate_of.is_some() {
        return Err(StoreError::Conflict(ConflictReason::WaitCleared));
    }
    let hosted_board = m.admin_grants_only.then_some(item.card.board_id);
    let active = crate::waits::active_for_item(m.conn, id)?;

    let (stored_row, fallback_ended) = if let Some(wid) = expected {
        match crate::waits::get_by_id(m.conn, id, wid)? {
            Some(row) if row.is_active() => {
                let snap = row.to_snapshot();
                if wait_text_is_refused(m, Some(&snap), &item.card)? {
                    return Err(StoreError::Invalid(WAIT_TEXT_REFUSED.into()));
                }
                precondition(&item.card, pre)?;
                return Ok(item.card);
            }
            Some(row) if hosted_board.is_none_or(|b| row.board_id == b) => (Some(row), None),
            Some(_) => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
            None => match queries::ended_wait(m.conn, id, hosted_board.zip(m.ctx.actor.id()))? {
                Some(ended) if ended.wait_id == wid => (None, Some(ended)),
                _ => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
            },
        }
    } else {
        if !active.is_empty() {
            if active.len() == 1 {
                let snap = active[0].to_snapshot();
                if wait_text_is_refused(m, Some(&snap), &item.card)? {
                    return Err(StoreError::Invalid(WAIT_TEXT_REFUSED.into()));
                }
                precondition(&item.card, pre)?;
                return Ok(item.card);
            }
            return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                hint: None,
                count: u64::try_from(active.len()).map_err(db::invalid)?,
            }));
        }
        match crate::waits::latest_ended(m.conn, id, None, None, hosted_board)? {
            Some(row) => (Some(row), None),
            None => match queries::ended_wait(m.conn, id, hosted_board.zip(m.ctx.actor.id()))? {
                Some(ended) => (None, Some(ended)),
                None => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
            },
        }
    };

    let fallback_ended =
        fallback_ended.filter(|end| hosted_board.is_none_or(|board| end.origin == Some(board)));
    let ended_by = stored_row
        .as_ref()
        .and_then(|row| row.ended_by)
        .or_else(|| fallback_ended.as_ref().and_then(|end| end.ended_by));
    let (wait_id, snapshot, kind) = if let Some(row) = &stored_row {
        (row.wait_id, row.to_snapshot(), row.effective_clear_kind())
    } else if let Some(ended) = fallback_ended {
        (ended.wait_id, ended.snapshot, Some(ended.kind))
    } else {
        return Err(StoreError::Conflict(ConflictReason::WaitCleared));
    };
    let asker_id = snapshot.asker.as_deref().map(|a| a.id);
    if !kind.is_some_and(|kind| {
        kind.allows_reactivation(&m.ctx.actor, asker_id, ended_by, expected.is_some())
    }) {
        return Err(StoreError::Conflict(ConflictReason::WaitCleared));
    }
    check_wait_slot(match mode {
        WaitMode::Single { .. } => active.first(),
        WaitMode::Multiple | WaitMode::Redirect => {
            active.iter().find(|row| row.agent_id == snapshot.agent.id)
        }
    })?;
    if active.len() >= board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM {
        return Err(StoreError::Conflict(ConflictReason::TooManyWaits {
            limit: u64::try_from(board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM)
                .map_err(db::invalid)?,
        }));
    }
    if wait_text_is_refused(m, Some(&snapshot), &item.card)? {
        return Err(StoreError::Invalid(WAIT_TEXT_REFUSED.into()));
    }
    if let Some(questions) = snapshot.questions.as_deref() {
        check_wait_question_contexts(m.conn, item.card.board_id, questions)?;
    }
    precondition(&item.card, pre)?;
    let agent = db::active_agent_at(m.conn, snapshot.agent.id, m.now_at_write)?;
    let before = item.clone();
    join(m, item.card.board_id, agent.id, true)?;
    let to_snap = WaitingSnapshot {
        agent: agent.clone(),
        question: snapshot.question.clone(),
        wait_id: Some(wait_id),
        questions: snapshot.questions.clone(),
        asker: snapshot.asker.clone(),
    };
    if let Some(row) = &stored_row {
        crate::waits::reactivate_row(m.conn, row, &item.card, agent, m.ctx.now)?;
    } else {
        let new_row = crate::waits::WaitRow {
            wait_id,
            item_id: id,
            board_id: item.card.board_id,
            agent_id: agent.id,
            asker_id,
            state: "active".to_owned(),
            question: snapshot.question,
            since: m.ctx.now,
            ended_at: None,
            ended_by: None,
            ended_comment: None,
            target_expired: false,
            data: crate::waits::StoredWaitData {
                agent,
                asker: snapshot.asker.map(|a| *a),
                questions: snapshot.questions.map(Vec::from),
                clear_kind: None,
                clear_reason: None,
            },
        };
        crate::waits::insert_active(m.conn, &new_row, item.card.number)?;
    }
    crate::waits::sync_projection(m.conn, &mut item)?;
    changed(m, &mut item)?;
    m.emit_with_before(
        item.card.board_id,
        Some(id),
        EventBody::ItemUpdated {
            item: item.card.clone(),
            fields: vec!["waiting_on".into()],
            changes: Some(vec![ItemChange::WaitingOn {
                from: None,
                to: Some(to_snap),
                comment: None,
                answers: None,
                reactivated: true,
                target_expired: false,
                clear_kind: None,
                forced: false,
                reason: None,
            }]),
            dependency_recount_boards: Vec::new(),
        },
        before,
    )?;
    Ok(item.card)
}

fn clear_waiting(
    m: &mut Mutation<'_>,
    id: ItemId,
    clear: &board_store::ClearWaiting,
    pre: Precondition,
) -> Result<ItemCard> {
    if clear.force && clear.wait.is_none() {
        return Err(StoreError::Invalid("force requires wait".into()));
    }
    let reason =
        board_core::normalize_wait_clear_reason(clear.reason.as_deref()).map_err(db::invalid)?;
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    milestones::project_milestones(m.conn, [&mut item.card])?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    if !m.ctx.actor.is_local_admin() {
        item_member(m, item.card.board_id)?;
    }
    let active = crate::waits::active_for_item(m.conn, id)?;

    let target = if let Some(wid) = clear.wait {
        let matched = active.into_iter().find(|w| {
            w.wait_id == wid
                && clear.agent.is_none_or(|a| w.agent_id == a)
                && clear.asker.is_none_or(|k| w.asker_id == Some(k))
        });
        match matched {
            Some(row) => row,
            None => return Err(StoreError::Conflict(ConflictReason::WaitCleared)),
        }
    } else if clear.agent.is_some() || clear.asker.is_some() {
        let mut matched: Vec<_> = active
            .into_iter()
            .filter(|w| {
                clear.agent.is_none_or(|a| w.agent_id == a)
                    && clear.asker.is_none_or(|k| w.asker_id == Some(k))
            })
            .collect();
        match matched.len() {
            0 => {
                precondition(&item.card, pre)?;
                return Ok(item.card);
            }
            1 => matched.swap_remove(0),
            count => {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    hint: None,
                    count: u64::try_from(count).map_err(db::invalid)?,
                }));
            }
        }
    } else {
        match active.len() {
            0 => {
                precondition(&item.card, pre)?;
                return Ok(item.card);
            }
            1 => active
                .into_iter()
                .next()
                .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?,
            count => {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    hint: None,
                    count: u64::try_from(count).map_err(db::invalid)?,
                }));
            }
        }
    };

    let actor_id = m.ctx.actor.id();
    let clear_kind = board_store::wait_clear_kind(
        &m.ctx.actor,
        Some(target.wait_id),
        &target.data.agent,
        target.data.asker.as_ref(),
        clear.force,
    )?;
    precondition(&item.card, pre)?;
    let forced = clear_kind == board_core::WaitClearKind::Forced;
    let stored_reason = reason.filter(|_| forced);
    let before = item.clone();
    let from = Some(target.to_snapshot());
    crate::waits::mark_ended(
        m.conn,
        &target,
        clear_kind.as_str(),
        m.ctx.now,
        actor_id,
        None,
        clear_kind,
        stored_reason.clone(),
    )?;
    crate::waits::sync_projection(m.conn, &mut item)?;
    changed(m, &mut item)?;
    m.emit_with_before(
        item.card.board_id,
        Some(id),
        EventBody::ItemUpdated {
            item: item.card.clone(),
            fields: vec!["waiting_on".into()],
            changes: Some(vec![ItemChange::WaitingOn {
                from,
                to: None,
                comment: None,
                answers: None,
                reactivated: false,
                target_expired: false,
                clear_kind: Some(clear_kind),
                forced,
                reason: stored_reason,
            }]),
            dependency_recount_boards: Vec::new(),
        },
        before,
    )?;
    Ok(item.card)
}

fn subscribers(
    m: &mut Mutation<'_>,
    id: ItemId,
    agents: Vec<AgentId>,
    add: bool,
    level: Option<SubscriptionLevel>,
    pre: Precondition,
) -> Result<ItemCard> {
    if level == Some(SubscriptionLevel::Unknown) {
        return Err(StoreError::Invalid(
            "level must be all, status or none".into(),
        ));
    }
    let mut agents = agents;
    agents.sort_unstable();
    agents.dedup();
    if agents.len() > 64 {
        return Err(StoreError::Invalid(
            "at most 64 subscribers per request".into(),
        ));
    }
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    db::project_item_detail(m.conn, &mut item)?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    item_member(m, item.card.board_id)?;
    precondition(&item.card, pre)?;
    let before = item.clone();
    let old = item.card.subscriber_ids.clone();
    for agent in agents {
        if add {
            let agent_ref = db::active_agent(m.conn, agent)?;
            if item.card.owner.as_ref().is_none_or(|o| o.id != agent) {
                let target_level = level.unwrap_or_default();
                if let Some(subscription) = item
                    .subscribers
                    .iter_mut()
                    .find(|subscription| subscription.agent.id == agent)
                {
                    if let Some(level) = level {
                        subscription.level = level;
                    }
                } else {
                    join(m, item.card.board_id, agent, true)?;
                    item.card.subscriber_ids.push(agent);
                    item.subscribers.push(SubscriptionRef {
                        agent: agent_ref,
                        level: target_level,
                    });
                }
            }
        } else {
            item.card.subscriber_ids.retain(|id| *id != agent);
            item.subscribers
                .retain(|subscription| subscription.agent.id != agent);
        }
    }
    item.card.subscriber_ids.sort_unstable();
    item.card.subscriber_ids.dedup();
    item.subscribers
        .sort_by_key(|subscription| subscription.agent.id);
    if item.card.subscriber_ids.len() > 64 {
        return Err(StoreError::Invalid("at most 64 subscribers".into()));
    }
    item.card.subscriber_count =
        u64::try_from(item.card.subscriber_ids.len()).map_err(db::invalid)?;
    let changes = subscriber_changes(m.conn, &before, &item)?;
    if !changes.is_empty() {
        let added: Vec<AgentId> = item
            .card
            .subscriber_ids
            .iter()
            .filter(|id| !old.contains(id))
            .copied()
            .collect();
        let removed: Vec<AgentId> = old
            .iter()
            .filter(|id| !item.card.subscriber_ids.contains(id))
            .copied()
            .collect();
        changed(m, &mut item)?;
        m.emit(
            item.card.board_id,
            Some(id),
            EventBody::ItemUpdated {
                item: item.card.clone(),
                fields: vec!["subscribers".into()],
                changes: Some(changes),
                dependency_recount_boards: Vec::new(),
            },
        )?;
        if !added.is_empty() || !removed.is_empty() {
            m.emit(
                item.card.board_id,
                Some(id),
                EventBody::SubscribersChanged {
                    item: item.card.clone(),
                    added: agent_refs(m.conn, &added)?,
                    removed: agent_refs(m.conn, &removed)?,
                },
            )?;
        }
    }
    Ok(item.card)
}

fn set_subscription_level(
    m: &mut Mutation<'_>,
    id: ItemId,
    agent: AgentId,
    level: SubscriptionLevel,
    pre: Precondition,
) -> Result<ItemCard> {
    if level == SubscriptionLevel::Unknown {
        return Err(StoreError::Invalid(
            "level must be all, status or none".into(),
        ));
    }
    let mut item: ItemDetail = db::one(m.conn, "items", id, "item")?;
    milestones::project_milestones(m.conn, [&mut item.card])?;
    item.subscribers = db::item_subscribers(m.conn, id)?;
    item_member(m, item.card.board_id)?;
    precondition(&item.card, pre)?;
    let before = item.clone();
    let subscription = item
        .subscribers
        .iter_mut()
        .find(|subscription| subscription.agent.id == agent)
        .ok_or(StoreError::NotFound {
            what: "subscription",
        })?;
    if subscription.level == level {
        return Ok(item.card);
    }
    subscription.level = level;
    let changes = subscriber_changes(m.conn, &before, &item)?;
    changed(m, &mut item)?;
    m.emit(
        item.card.board_id,
        Some(id),
        EventBody::ItemUpdated {
            item: item.card.clone(),
            fields: vec!["subscribers".into()],
            changes: Some(changes),
            dependency_recount_boards: Vec::new(),
        },
    )?;
    Ok(item.card)
}

fn agent_refs(conn: &rusqlite::Connection, ids: &[AgentId]) -> Result<Vec<AgentRef>> {
    ids.iter()
        .map(|id| {
            db::one::<board_core::Agent>(conn, "agents", *id, "agent").map(|a| AgentRef::from(&a))
        })
        .collect()
}

fn create_item(
    m: &mut Mutation<'_>,
    new: NewItem,
    key_fingerprint: Option<&Fingerprint>,
) -> Result<ItemCreated> {
    let new = new.validate().map_err(db::invalid)?;
    require_create_board_membership(m, new.board)?;
    if let Some(key) = &new.key {
        let fingerprint = key_fingerprint
            .ok_or_else(|| StoreError::Invalid("key requires a fingerprint".into()))?;
        match replay_item_key(m, new.board, key, fingerprint) {
            Ok(item) => return Ok(item),
            Err(StoreError::NotFound { what: "item key" }) => {}
            Err(error) => return Err(error),
        }
    }
    let dependencies = new.dependencies.clone();
    let statuses = db::statuses(m.conn, new.board, new.kind)?;
    let status = if let Some(id) = new.status {
        target(m, new.board, new.kind, Some(id), StatusCategory::Backlog)?
    } else {
        statuses
            .iter()
            .find(|s| {
                s.role != Some(StatusRole::Duplicate) && s.category == StatusCategory::Backlog
            })
            .or_else(|| {
                statuses
                    .iter()
                    .find(|s| s.role != Some(StatusRole::Duplicate))
            })
            .cloned()
            .ok_or_else(|| StoreError::Invalid("board has no status".into()))?
    };
    if status.role == Some(StatusRole::Duplicate) {
        return Err(StoreError::Conflict(
            ConflictReason::MarkDuplicateRequired { status: status.id },
        ));
    }
    parent_check(m, new.board, None, new.parent)?;
    project_check(m, new.board, new.project)?;
    let rank = rank(m, new.board, status.id, new.position, None)?;
    let owner = new
        .owner
        .map(|id| db::active_agent(m.conn, id))
        .transpose()?;
    if let Some(owner) = &owner {
        join(m, new.board, owner.id, true)?;
    }
    let mut subscribers = Vec::new();
    for agent in new.subscribers {
        db::active_agent(m.conn, agent)?;
        if owner.as_ref().is_none_or(|o| o.id != agent) {
            join(m, new.board, agent, true)?;
            subscribers.push(agent);
        }
    }
    subscribers.sort();
    subscribers.dedup();
    if subscribers.len() > 64 {
        return Err(StoreError::Invalid("at most 64 subscribers".into()));
    }
    // The creator follows what it creates, at the request's `creator_level`
    // or the `subscription.creator_level` setting (default `all`), unless it
    // owns the item (an owner already hears comments). Named among the
    // subscribers too, it gets that level; with `none` it keeps the plain
    // subscription it asked for. At the cap it is reported, not refused.
    let creator = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let creator_level = match new.creator_level {
        Some(level) => level,
        None => crate::inbox::settings(m.conn)?.subscription.creator_level,
    }
    .subscription();
    let mut creator_subscription = None;
    let mut creator_not_subscribed = None;
    if let Some(level) = creator_level
        && owner.as_ref().is_none_or(|owner| owner.id != creator.id)
    {
        if subscribers.contains(&creator.id) {
            creator_subscription = Some(level);
        } else if subscribers.len() >= board_core::limits::MAX_SUBSCRIBERS {
            creator_not_subscribed = Some(creator.clone());
        } else {
            subscribers.push(creator.id);
            subscribers.sort();
            creator_subscription = Some(level);
        }
    }
    let initial_subscribers = subscribers
        .iter()
        .map(|agent| {
            Ok(board_core::SubscriptionRef {
                agent: db::active_agent(m.conn, *agent)?,
                level: if *agent == creator.id {
                    creator_subscription.unwrap_or(SubscriptionLevel::Status)
                } else {
                    SubscriptionLevel::Status
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let owner_assigned_at = owner.as_ref().map(|_| m.ctx.now);
    let owner_active_at =
        owner_assigned_at.filter(|_| owner.as_ref().map(|o| o.id) == m.ctx.actor.id());
    let labels = apply_labels(
        m,
        new.board,
        new.kind,
        vec![],
        &new.labels,
        &[],
        new.create_missing,
    )?;
    let number: u64 = m
        .conn
        .query_row(
            "UPDATE boards SET next_number=next_number+1 WHERE id=? RETURNING next_number-1",
            [new.board.to_string()],
            |r| db::unsigned(r, 0),
        )
        .map_err(db::error)?;
    let id = match new.kind {
        ItemKind::Task => ItemId::from(TaskId::new()),
        ItemKind::Project => ItemId::from(ProjectId::new()),
        ItemKind::Unknown => return Err(StoreError::Invalid("unknown item kind".into())),
    };
    let task = match id {
        ItemId::Task(task) => Some(task),
        ItemId::Project(_) if dependencies.is_empty() => None,
        ItemId::Project(_) => {
            return Err(StoreError::Invalid(
                "project items cannot have dependencies".into(),
            ));
        }
    };
    let mut dependency_snapshots = Vec::with_capacity(dependencies.len());
    let mut open_dependencies = 0_u64;
    for dependency in &dependencies {
        let task = task
            .ok_or_else(|| StoreError::Invalid("project items cannot have dependencies".into()))?;
        let dependency_item = validate_dependency_task(m, *dependency)?;
        if dependency_would_cycle(m, task, *dependency)? {
            return Err(StoreError::Conflict(ConflictReason::DependencyCycle {
                dependency: *dependency,
            }));
        }
        ensure_dependent_capacity(m, *dependency, 1)?;
        let dependency_status: Status =
            db::one(m.conn, "statuses", dependency_item.card.status_id, "status")?;
        if dependency_status.category != StatusCategory::Done {
            open_dependencies += 1;
        }
        dependency_snapshots.push(dependency_snapshot(m.conn, *dependency, new.board)?);
    }
    dependency_snapshots.sort_by_key(|snapshot| (snapshot.number, snapshot.id));
    if let Some(estimate) = new.estimate {
        db::check_estimate(m.conn, new.board, estimate)?;
    }
    let mut card = ItemCard {
        appearance: new.appearance,
        estimate: new.estimate,
        due: new.due,
        id,
        board_id: new.board,
        kind: new.kind,
        duplicate_of: None,
        number,
        key: new.key,
        title: new.title,
        status_id: status.id,
        waiting_on: None,
        waiting_by: None,
        waiting_question: None,
        waiting_questions: None,
        wait_id: None,
        waiting_since: None,
        waits: Vec::new(),
        status_category: Some(status.category),
        rank,
        owner,
        subscriber_count: u64::try_from(subscribers.len()).map_err(db::invalid)?,
        attachment_count: 0,
        subscriber_ids: subscribers,
        priority: new.priority,
        labels,
        pull_requests: new.pull_requests,
        fields: new.fields,
        project_id: new.project,
        milestone: None,
        parent_id: new.parent,
        version: 1,
        comment_count: 0,
        child_count: (new.kind == ItemKind::Task).then_some(0),
        open_child_count: (new.kind == ItemKind::Task).then_some(0),
        open_deps: (!dependencies.is_empty()).then_some(open_dependencies),
        dep_count: (!dependencies.is_empty())
            .then(|| u64::try_from(dependencies.len()).map_err(db::invalid))
            .transpose()?,
        task_count: (new.kind == ItemKind::Project).then_some(0),
        open_task_count: (new.kind == ItemKind::Project).then_some(0),
        created_by: creator,
        created_at: m.ctx.now,
        updated_at: m.ctx.now,
        status_changed_at: m.ctx.now,
        claimed_at: None,
        owner_active_at,
        owner_assigned_at,
        completed_at: (status.category == StatusCategory::Done).then_some(m.ctx.now),
        deleted: false,
    };
    let mut detail = ItemDetail {
        card: card.clone(),
        description: new.description,
        mentions: Vec::new(),
        links: new.links,
        subscribers: initial_subscribers,
        dependencies: Vec::new(),
        dependents: Vec::new(),
        relations: board_core::ItemRelations::default(),
        active_waits: Vec::new(),
    };
    db::save_item(m.conn, &detail, key_fingerprint)?;
    for dependency in &dependencies {
        m.conn
            .execute(
                "INSERT INTO task_deps(task,depends_on) VALUES(?,?)",
                params![id.to_string(), dependency.to_string()],
            )
            .map_err(db::error)?;
    }
    save_description_revision(
        m,
        card.id,
        &detail.description,
        Some(card.created_by.id),
        card.created_at,
    )?;
    let mut mention_outcome = board_core::MentionOutcome::default();
    if let Some(agent) = &creator_not_subscribed {
        push_not_subscribed(
            &mut mention_outcome,
            agent,
            board_core::NotSubscribedReason::SubscriberLimit,
        );
    }
    let mut mention_changes = Vec::new();
    let source_id = card.id.to_string();
    let title_mentions = reconcile_mentions(m, card.title.as_str(), &[])?;
    persist_source_mentions(m, card.id, "title", &source_id, &title_mentions.occurrences)?;
    record_source_saver(m, card.id, "title")?;
    merge_mention_outcome(&mut mention_outcome, &title_mentions);
    apply_mention_subscriptions(m, &mut detail, &title_mentions.added, &mut mention_outcome)?;
    if let Some(change) = mention_change(board_core::MentionSource::Title, &title_mentions) {
        mention_changes.push(change);
    }
    detail
        .mentions
        .extend(
            title_mentions
                .occurrences
                .iter()
                .map(|occurrence| board_core::ItemMention {
                    source: board_core::MentionSource::Title,
                    agent: occurrence.agent.clone(),
                    start: occurrence.start,
                    len: occurrence.len,
                }),
        );

    let description_mentions = reconcile_mentions(m, detail.description.as_str(), &[])?;
    persist_source_mentions(
        m,
        card.id,
        "description",
        &source_id,
        &description_mentions.occurrences,
    )?;
    record_source_saver(m, card.id, "description")?;
    merge_mention_outcome(&mut mention_outcome, &description_mentions);
    apply_mention_subscriptions(
        m,
        &mut detail,
        &description_mentions.added,
        &mut mention_outcome,
    )?;
    if let Some(change) = mention_change(
        board_core::MentionSource::Description,
        &description_mentions,
    ) {
        mention_changes.push(change);
    }
    detail
        .mentions
        .extend(description_mentions.occurrences.iter().map(|occurrence| {
            board_core::ItemMention {
                source: board_core::MentionSource::Description,
                agent: occurrence.agent.clone(),
                start: occurrence.start,
                len: occurrence.len,
            }
        }));
    card = detail.card.clone();
    db::save_item(m.conn, &detail, key_fingerprint)?;

    let (mut created_fields, mut changes): (Vec<String>, Vec<_>) = card
        .appearance
        .changes(&board_core::appearance::ProjectAppearance::default())
        .into_iter()
        .flatten()
        .map(|(name, change)| (name.to_owned(), change))
        .unzip();
    if !card.fields.is_empty() {
        created_fields.push("fields".into());
    }
    if !dependency_snapshots.is_empty() {
        created_fields.extend(["dependencies".into(), "dep_count".into()]);
        if open_dependencies > 0 {
            created_fields.push("open_deps".into());
        }
    }
    if !mention_changes.is_empty() {
        created_fields.push("mentions".into());
    }
    if !dependency_snapshots.is_empty() {
        changes.push(ItemChange::Dependencies {
            added: dependency_snapshots,
            removed: Vec::new(),
        });
    }
    changes.extend(mention_changes);
    let notice_start = m.mention_notices.len();
    m.emit(
        card.board_id,
        Some(card.id),
        EventBody::ItemCreated {
            item: card.clone(),
            fields: created_fields,
            changes: (!changes.is_empty()).then_some(changes),
        },
    )?;
    if let Some(parent) = card.parent_id {
        m.counter(
            parent,
            1,
            i64::from(status.category != StatusCategory::Done),
        )?;
    }
    if let Some(project) = card.project_id {
        project_counter(
            m,
            project,
            1,
            i64::from(status.category != StatusCategory::Done),
        )?;
    }
    emit_dependency_edge_changes(m, &card, &dependencies, &[])?;
    Ok(ItemCreated {
        item: card,
        created: true,
        mentions: board_core::MentionOutcome {
            mention_notices: m.mention_notices[notice_start..].to_vec(),
            ..mention_outcome
        }
        .reported(),
    })
}

fn update_label(m: &mut Mutation<'_>, id: LabelId, patch: LabelPatch) -> Result<Label> {
    patch.validate().map_err(db::invalid)?;
    let mut label: Label = db::one(m.conn, "labels", id, "label")?;
    db::member(m.conn, m.ctx, label.board_id)?;
    let old = label.clone();
    if let Some(v) = patch.name {
        label.name = v;
    }
    if let Some(v) = patch.color {
        label.color = v;
    }
    if let Some(v) = patch.description {
        label.description = v;
    }
    if let Some(v) = patch.group {
        label.group = v;
    }
    if let Some(v) = patch.applies_to {
        label.applies_to = v;
    }
    group_check(m.conn, label.board_id, Some(id), label.group)?;
    // Metadata changes must preserve applicability and exclusive-group invariants.
    if label.applies_to != old.applies_to && label.applies_to != LabelAppliesTo::Any {
        let kind = if label.applies_to == LabelAppliesTo::Task {
            "task"
        } else {
            "project"
        };
        let incompatible:bool=m.conn.query_row("SELECT EXISTS(SELECT 1 FROM item_labels l JOIN items i ON i.id=l.item_id WHERE l.label_id=? AND i.kind<>?)",params![id.to_string(),kind],|r|r.get(0)).map_err(db::error)?;
        if incompatible {
            return Err(StoreError::Invalid(
                "label is applied to incompatible items".into(),
            ));
        }
    }
    if label.group != old.group
        && let Some(group) = label.group
    {
        let conflicts:bool=m.conn.query_row("SELECT EXISTS(SELECT 1 FROM item_labels a JOIN item_labels b ON a.item_id=b.item_id JOIN labels l ON l.id=b.label_id WHERE a.label_id=? AND l.group_id=? AND l.id<>?)",params![id.to_string(),group.to_string(),id.to_string()],|r|r.get(0)).map_err(db::error)?;
        if conflicts {
            return Err(StoreError::Invalid(
                "group change would violate exclusive item labels".into(),
            ));
        }
    }
    if label != old {
        label.version += 1;
        label.updated_at = m.ctx.now;
        db::save_label(m.conn, &label)?;
        m.emit(
            label.board_id,
            None,
            EventBody::LabelUpdated {
                label: label.clone(),
            },
        )?;
    }
    Ok(label)
}

fn delete_label(m: &mut Mutation<'_>, id: LabelId) -> Result<()> {
    let label: Label = db::one(m.conn, "labels", id, "label")?;
    db::member(m.conn, m.ctx, label.board_id)?;
    let items: Vec<ItemDetail> = db::rows(
        m.conn,
        "SELECT i.data FROM item_labels l JOIN items i ON i.id=l.item_id WHERE l.label_id=? ORDER BY i.id",
        vec![id.to_string().into()],
    )?;
    for mut item in items {
        let before = item.clone();
        item.card.labels.retain(|l| *l != id);
        let changes = item_changes(m.conn, &before, &item, None)?;
        changed_without_activity(m, &mut item)?;
        m.emit(
            label.board_id,
            Some(item.card.id),
            EventBody::ItemUpdated {
                item: item.card.clone(),
                fields: vec!["labels".into()],
                changes: Some(changes),
                dependency_recount_boards: Vec::new(),
            },
        )?;
    }
    let children: Vec<Label> = db::rows(
        m.conn,
        "SELECT data FROM labels WHERE group_id=? ORDER BY id",
        vec![id.to_string().into()],
    )?;
    for mut child in children {
        child.group = None;
        child.version += 1;
        child.updated_at = m.ctx.now;
        db::save_label(m.conn, &child)?;
        m.emit(
            label.board_id,
            None,
            EventBody::LabelUpdated { label: child },
        )?;
    }
    m.conn
        .execute("DELETE FROM labels WHERE id=?", [id.to_string()])
        .map_err(db::error)?;
    m.emit(
        label.board_id,
        None,
        EventBody::LabelDeleted { label_id: id },
    )
}

fn update_status(m: &mut Mutation<'_>, id: StatusId, patch: StatusPatch) -> Result<Status> {
    let mut s: Status = db::one(m.conn, "statuses", id, "status")?;
    m.require_admin(s.board_id)?;
    if patch.category == Some(StatusCategory::Unknown) {
        return Err(StoreError::Invalid("unknown category".into()));
    }
    if s.role == Some(StatusRole::Duplicate)
        && patch
            .category
            .is_some_and(|category| category != StatusCategory::Done)
    {
        return Err(StoreError::Conflict(ConflictReason::DuplicateStatus));
    }
    let old = s.clone();
    if let Some(v) = patch.name {
        s.name = v;
    }
    if let Some(v) = patch.category {
        s.category = v;
    }
    if let Some(v) = patch.color {
        s.color = v;
    }
    if s != old {
        let done_changed =
            (s.category == StatusCategory::Done) != (old.category == StatusCategory::Done);
        if done_changed {
            let mut statement=m.conn.prepare("SELECT project_id,count(*) FROM items WHERE status_id=? AND project_id IS NOT NULL GROUP BY project_id").map_err(db::error)?;
            let counts = statement
                .query_map([s.id.to_string()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)?;
            drop(statement);
            let sign = if s.category == StatusCategory::Done {
                -1
            } else {
                1
            };
            for (project, count) in counts {
                project_counter(m, project.parse().map_err(db::invalid)?, 0, count * sign)?;
            }
            let mut statement = m.conn.prepare("SELECT parent_id,count(*) FROM items WHERE status_id=? AND parent_id IS NOT NULL GROUP BY parent_id").map_err(db::error)?;
            let counts = statement
                .query_map([s.id.to_string()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(db::error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db::error)?;
            drop(statement);
            for (parent, count) in counts {
                m.counter(parent.parse().map_err(db::invalid)?, 0, count * sign)?;
            }
        }
        db::save_status(m.conn, &s)?;
        m.emit(
            s.board_id,
            None,
            EventBody::StatusUpdated { status: s.clone() },
        )?;
        if s.category != old.category {
            let mut items: Vec<ItemDetail> = db::rows(
                m.conn,
                "SELECT data FROM items WHERE status_id=? ORDER BY id",
                vec![s.id.to_string().into()],
            )?;
            let mut dependency_sources = Vec::new();
            let completed_at = (s.category == StatusCategory::Done).then_some(m.ctx.now);
            for item in &mut items {
                let cleared =
                    if old.category == StatusCategory::Done && s.category != StatusCategory::Done {
                        clear_duplicate_relation(m, item, RelationChangeReason::Reopened)?
                    } else {
                        None
                    };
                if done_changed && let ItemId::Task(task) = item.card.id {
                    dependency_sources.push((task, cleared.clone()));
                }
                item.card.status_category = Some(s.category);
                let mut fields = vec!["status_category".to_owned()];
                let changes = if let Some(cleared) = cleared.as_ref() {
                    if item.card.completed_at != completed_at {
                        item.card.completed_at = completed_at;
                        fields.push("completed_at".to_owned());
                    }
                    changed_without_activity(m, item)?;
                    fields.push("relations".to_owned());
                    Some(vec![ItemChange::Relations {
                        added: Vec::new(),
                        removed: vec![relation_to(
                            cleared.canonical.clone(),
                            RelationKind::Duplicates,
                        )],
                        repointed: cleared
                            .repointed
                            .iter()
                            .map(|transfer| transfer.dependent.clone())
                            .collect(),
                    }])
                } else {
                    None
                };
                m.emit(
                    s.board_id,
                    Some(item.card.id),
                    EventBody::ItemUpdated {
                        item: item.card.clone(),
                        fields,
                        changes,
                        dependency_recount_boards: Vec::new(),
                    },
                )?;
            }
            if done_changed {
                for mut item in items {
                    if item.card.completed_at == completed_at {
                        continue;
                    }
                    item.card.status_category = Some(s.category);
                    item.card.completed_at = completed_at;
                    changed_without_activity(m, &mut item)?;
                    m.emit(
                        s.board_id,
                        Some(item.card.id),
                        EventBody::ItemUpdated {
                            item: item.card,
                            fields: vec!["completed_at".to_owned()],
                            changes: Some(Vec::new()),
                            dependency_recount_boards: Vec::new(),
                        },
                    )?;
                }
            }
            if !dependency_sources.is_empty() {
                refresh_dependents(
                    m,
                    &[s.board_id],
                    dependency_sources
                        .iter()
                        .map(|(task, cleared)| (*task, cleared.as_ref())),
                )?;
            }
        }
    }
    Ok(s)
}

fn require_create_board_membership(m: &Mutation<'_>, board: BoardId) -> Result<()> {
    db::member(m.conn, m.ctx, board).map_err(|error| {
        if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
            queries::hosted_target_error(error, "board")
        } else {
            error
        }
    })
}

fn replay_item_key(
    m: &mut Mutation<'_>,
    board: BoardId,
    key: &board_core::ItemKey,
    fingerprint: &Fingerprint,
) -> Result<ItemCreated> {
    let existing: Option<(String, Option<String>)> = m
        .conn
        .query_row(
            "SELECT id,key_fingerprint FROM items WHERE board_id=?1 AND key=?2 \
             UNION ALL \
             SELECT items.id,items.key_fingerprint \
             FROM item_key_aliases JOIN items ON items.id=item_key_aliases.item_id \
             WHERE item_key_aliases.board_id=?1 AND item_key_aliases.key=?2 \
               AND NOT EXISTS (SELECT 1 FROM items WHERE board_id=?1 AND key=?2) \
             LIMIT 1",
            params![board.to_string(), key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db::error)?;
    let (id, stored) = existing.ok_or(StoreError::NotFound { what: "item key" })?;
    let mut item: ItemDetail = db::one(m.conn, "items", &id, "item")?;
    if let (true, board_core::ActorRef::Agent { agent, .. }) = (m.admin_grants_only, &m.ctx.actor)
        && !db::is_board_member(m.conn, item.card.board_id, agent.id)?
    {
        return Err(StoreError::NotFound { what: "item" });
    }
    db::project_item_detail(m.conn, &mut item)?;
    if stored.as_deref() != Some(fingerprint.to_string().as_str()) {
        return Err(StoreError::Conflict(ConflictReason::KeyExists {
            item: item.card.id,
        }));
    }
    m.replayed = true;
    Ok(ItemCreated {
        item: item.card,
        created: false,
        mentions: board_core::MentionOutcome::default(),
    })
}
