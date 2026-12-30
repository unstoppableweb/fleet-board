//! Item subscribers and comments, as in the SQLite store. Each write
//! changes the item row and its subscriber rows only, in targeted
//! statements. The inbox notices of these events follow each event in the
//! same transaction (see `notify`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use board_core::{
    AgentId, AgentRef, BoardId, Comment, CommentBody, CommentId, EventBody, EventKind, ItemCard,
    ItemChange, ItemDetail, ItemId, MentionOccurrence, MentionOutcome, MentionSource,
    NotSubscribed, NotSubscribedReason, Page, PageRequest, StoreId, SubscriptionLevel,
    SubscriptionRef, UnresolvedMention, UnresolvedMentionReason as Reason, input::Precondition,
};
use board_store::{CommentAdded, CommentOptions, StoreError};

use super::{
    active_agent, emit_all, load, member, precondition, project, refresh_activity, subscribers,
    write_row, write_subscribers,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, decode, encode, head, invalid},
    notify::Notice,
    ops::{join, page, token},
};

use super::{
    comment_edits::hydrate_reactions,
    history::{NewestRead, newest, newest_token},
};

/// The agents of `ids` in that order, read in one statement.
fn agent_refs(c: &mut Conn<'_, '_>, ids: &[AgentId]) -> Result<Vec<AgentRef>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let texts: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let mut found = HashMap::new();
    for agent in c.datas::<board_core::Agent>(
        "SELECT data FROM @.agents WHERE id=ANY($1::text[])",
        &[&texts],
    )? {
        found.insert(agent.id, AgentRef::from(&agent));
    }
    ids.iter()
        .map(|id| {
            found
                .remove(id)
                .ok_or(StoreError::NotFound { what: "agent" })
        })
        .collect()
}

/// The subscriber and level changes between two states of an item.
pub(super) fn subscriber_changes(
    c: &mut Conn<'_, '_>,
    before: &ItemDetail,
    after: &ItemDetail,
) -> Result<Vec<ItemChange>> {
    let prior: BTreeMap<_, _> = before.subscribers.iter().map(|s| (s.agent.id, s)).collect();
    let explicit: BTreeMap<_, _> = after.subscribers.iter().map(|s| (s.agent.id, s)).collect();
    let ids = &after.card.subscriber_ids;
    let unknown: Vec<AgentId> = ids
        .iter()
        .filter(|id| !explicit.contains_key(id) && !prior.contains_key(id))
        .copied()
        .collect();
    let mut fetched = agent_refs(c, &unknown)?.into_iter();
    let mut current = BTreeMap::new();
    for id in ids {
        let (agent, level) = if let Some(s) = explicit.get(id).or_else(|| prior.get(id)) {
            (s.agent.clone(), s.level)
        } else {
            let agent = fetched.next();
            let agent =
                agent.ok_or_else(|| StoreError::Internal("subscriber agent disappeared".into()))?;
            (agent, SubscriptionLevel::default())
        };
        current.insert(*id, SubscriptionRef { agent, level });
    }
    let old: BTreeSet<AgentId> = prior.keys().copied().collect();
    let new: BTreeSet<AgentId> = current.keys().copied().collect();
    let mut changes = Vec::new();
    let added: Vec<AgentRef> = new
        .difference(&old)
        .map(|id| current[id].agent.clone())
        .collect();
    let removed: Vec<AgentRef> = old
        .difference(&new)
        .map(|id| prior[id].agent.clone())
        .collect();
    if !added.is_empty() || !removed.is_empty() {
        changes.push(ItemChange::Subscribers { added, removed });
    }
    for id in old.union(&new) {
        let (from, to) = (
            prior.get(id).map(|s| s.level),
            current.get(id).map(|s| s.level),
        );
        if from != to {
            let agent = current
                .get(id)
                .map_or_else(|| prior[id].agent.clone(), |s| s.agent.clone());
            changes.push(ItemChange::SubscriptionLevel { agent, from, to });
        }
    }
    Ok(changes)
}

/// A new version of an item whose subscriber rows changed: the item row
/// and those rows are written, and no other child row.
pub(super) fn bump(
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
    write_row(&mut m.c, t)?;
    write_subscribers(&mut m.c, Some(old), t)
}

fn subscribers_updated(card: &ItemCard, changes: Vec<ItemChange>) -> EventBody {
    EventBody::ItemUpdated {
        item: card.clone(),
        fields: vec!["subscribers".into()],
        changes: Some(changes),
        dependency_recount_boards: Vec::new(),
    }
}

/// Adds (`add`) or removes the subscribers of an item. A new subscriber
/// joins the item's board (in hosted mode with a board admin's grant).
pub(in crate::store) fn change_subscribers(
    m: &mut Mutation<'_, '_>,
    (id, mut agents, add, level, pre): (
        ItemId,
        Vec<AgentId>,
        bool,
        Option<SubscriptionLevel>,
        Precondition,
    ),
) -> Result<ItemCard> {
    if level == Some(SubscriptionLevel::Unknown) {
        return Err(invalid("level must be all, status or none"));
    }
    agents.sort_unstable();
    agents.dedup();
    if agents.len() > 64 {
        return Err(invalid("at most 64 subscribers per request"));
    }
    let mut item = load(&mut m.c, id, "item")?;
    item.subscribers = subscribers(&mut m.c, id)?;
    member(m, item.card.board_id, "item")?;
    precondition(&item.card, pre)?;
    let before = item.clone();
    for agent in agents {
        if !add {
            item.card.subscriber_ids.retain(|id| *id != agent);
            item.subscribers.retain(|s| s.agent.id != agent);
            continue;
        }
        let agent_ref = active_agent(&mut m.c, agent)?;
        if item.card.owner.as_ref().is_some_and(|o| o.id == agent) {
            continue;
        }
        if let Some(found) = item.subscribers.iter_mut().find(|s| s.agent.id == agent) {
            if let Some(level) = level {
                found.level = level;
            }
        } else {
            join(m, item.card.board_id, agent, true)?;
            item.card.subscriber_ids.push(agent);
            let level = level.unwrap_or_default();
            item.subscribers.push(SubscriptionRef {
                agent: agent_ref,
                level,
            });
        }
    }
    item.card.subscriber_ids.sort_unstable();
    item.card.subscriber_ids.dedup();
    item.subscribers.sort_by_key(|s| s.agent.id);
    if item.card.subscriber_ids.len() > 64 {
        return Err(invalid("at most 64 subscribers"));
    }
    item.card.subscriber_count = u64::try_from(item.card.subscriber_ids.len()).map_err(invalid)?;
    let changes = subscriber_changes(&mut m.c, &before, &item)?;
    if changes.is_empty() {
        return Ok(item.card);
    }
    let (old, new) = (&before.card.subscriber_ids, &item.card.subscriber_ids);
    let added: Vec<AgentId> = new.iter().filter(|id| !old.contains(id)).copied().collect();
    let removed: Vec<AgentId> = old.iter().filter(|id| !new.contains(id)).copied().collect();
    bump(m, &before, &mut item, true)?;
    let board = item.card.board_id;
    let mut events = vec![(board, id, subscribers_updated(&item.card, changes))];
    if !added.is_empty() || !removed.is_empty() {
        let added = agent_refs(&mut m.c, &added)?;
        let removed = agent_refs(&mut m.c, &removed)?;
        let item = item.card.clone();
        let body = EventBody::SubscribersChanged {
            item,
            added,
            removed,
        };
        events.push((board, id, body));
    }
    emit_all(m, events)?;
    Ok(item.card)
}

/// Changes the level of a current subscriber.
pub(in crate::store) fn set_subscription_level(
    m: &mut Mutation<'_, '_>,
    (id, agent, level, pre): (ItemId, AgentId, SubscriptionLevel, Precondition),
) -> Result<ItemCard> {
    if level == SubscriptionLevel::Unknown {
        return Err(invalid("level must be all, status or none"));
    }
    let mut item = load(&mut m.c, id, "item")?;
    item.subscribers = subscribers(&mut m.c, id)?;
    member(m, item.card.board_id, "item")?;
    precondition(&item.card, pre)?;
    let before = item.clone();
    let found = item.subscribers.iter_mut().find(|s| s.agent.id == agent);
    let found = found.ok_or(StoreError::NotFound {
        what: "subscription",
    })?;
    if found.level == level {
        return Ok(item.card);
    }
    found.level = level;
    let changes = subscriber_changes(&mut m.c, &before, &item)?;
    bump(m, &before, &mut item, true)?;
    let body = subscribers_updated(&item.card, changes);
    emit_all(m, vec![(item.card.board_id, id, body)])?;
    Ok(item.card)
}

/// The resolved mentions of a comment's text.
#[derive(Default)]
pub(super) struct Mentions {
    pub(super) occurrences: Vec<MentionOccurrence>,
    pub(super) mentioned: Vec<AgentRef>,
    pub(super) unresolved: Vec<UnresolvedMention>,
}

/// Resolves the `@handles` of a text in one statement (the parser keeps at
/// most 20 names). An unknown, disabled or expired handle is plain text
/// and is reported once per name, and so is each name past the limit.
pub(super) fn resolve_mentions(m: &mut Mutation<'_, '_>, text: &str) -> Result<Mentions> {
    let parsed = board_core::parse_mentions(text).map_err(invalid)?;
    let mut names: Vec<String> = parsed
        .candidates
        .iter()
        .map(|c| c.name.as_str().to_owned())
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut agents: HashMap<String, std::result::Result<AgentRef, Reason>> = HashMap::new();
    if !names.is_empty() {
        let rows = m.c.rows(
            "SELECT u.n,a.data,a.state,a.expires_at FROM unnest($1::text[]) AS u(n) \
             JOIN @.agents a ON lower(a.name)=lower(u.n COLLATE \"C\")",
            &[&names],
        )?;
        for row in &rows {
            let expires: Option<i64> = col(row, 3)?;
            let active =
                col::<&str>(row, 2)? == "active" && expires.is_none_or(|at| at > m.now_at_write.0);
            let found = if active {
                Ok(AgentRef::from(&decode::<board_core::Agent>(col(row, 1)?)?))
            } else {
                Err(Reason::Disabled)
            };
            agents.insert(col(row, 0)?, found);
        }
    }
    let mut out = Mentions::default();
    let (mut mentioned, mut reported) = (BTreeMap::new(), HashSet::new());
    for candidate in parsed.candidates {
        let found = agents.get(candidate.name.as_str()).cloned();
        match found.unwrap_or(Err(Reason::Unknown)) {
            Ok(agent) => {
                mentioned.insert(agent.id, agent.clone());
                out.occurrences.push(MentionOccurrence {
                    agent,
                    start: candidate.start,
                    len: candidate.len,
                });
            }
            Err(reason) => {
                if reported.insert(candidate.name.clone()) {
                    let name = candidate.name;
                    out.unresolved.push(UnresolvedMention { name, reason });
                }
            }
        }
    }
    let limited = parsed.limited.into_iter();
    out.unresolved.extend(limited.map(|name| UnresolvedMention {
        name,
        reason: Reason::Limit,
    }));
    out.mentioned = mentioned.into_values().collect();
    Ok(out)
}

/// The mentions of a title or description against the occurrences that its
/// source held before the save.
pub(super) struct Reconciled {
    pub(super) occurrences: Vec<MentionOccurrence>,
    mentioned: Vec<AgentRef>,
    pub(super) added: Vec<AgentRef>,
    removed: Vec<AgentRef>,
    unresolved: Vec<UnresolvedMention>,
}

/// Resolves the `@handles` of a title or description and tells which agents
/// the save adds and removes against the stored occurrences `old`.
pub(super) fn reconcile_mentions(
    m: &mut Mutation<'_, '_>,
    text: &str,
    old: &[MentionOccurrence],
) -> Result<Reconciled> {
    let found = resolve_mentions(m, text)?;
    let previous: BTreeMap<AgentId, AgentRef> = old
        .iter()
        .map(|occurrence| (occurrence.agent.id, occurrence.agent.clone()))
        .collect();
    let current: BTreeSet<AgentId> = found.mentioned.iter().map(|agent| agent.id).collect();
    let added = found
        .mentioned
        .iter()
        .filter(|agent| !previous.contains_key(&agent.id))
        .cloned()
        .collect();
    let removed = previous
        .into_iter()
        .filter(|(id, _)| !current.contains(id))
        .map(|(_, agent)| agent)
        .collect();
    Ok(Reconciled {
        occurrences: found.occurrences,
        mentioned: found.mentioned,
        added,
        removed,
        unresolved: found.unresolved,
    })
}

/// Adds one source's outcome to a write's (title and description together),
/// each agent and each unresolved name one time.
pub(super) fn merge_mention_outcome(outcome: &mut MentionOutcome, reconciled: &Reconciled) {
    let mut known: HashSet<AgentId> = outcome.mentioned.iter().map(|agent| agent.id).collect();
    for agent in &reconciled.mentioned {
        if known.insert(agent.id) {
            outcome.mentioned.push(agent.clone());
        }
    }
    let mut reported: HashSet<_> = outcome
        .unresolved_mentions
        .iter()
        .map(|mention| (mention.name.clone(), mention.reason))
        .collect();
    for mention in &reconciled.unresolved {
        if reported.insert((mention.name.clone(), mention.reason)) {
            outcome.unresolved_mentions.push(mention.clone());
        }
    }
}

/// Only a save that adds or removes an agent records a change: a typo fix
/// around an unchanged mention is not mention history.
pub(super) fn mention_change(source: MentionSource, reconciled: &Reconciled) -> Option<ItemChange> {
    (!reconciled.added.is_empty() || !reconciled.removed.is_empty()).then(|| ItemChange::Mentions {
        source,
        added: reconciled.added.clone(),
        removed: reconciled.removed.clone(),
    })
}

/// Replaces the stored occurrences of one source of an item.
pub(super) fn persist_source_mentions(
    m: &mut Mutation<'_, '_>,
    (item, kind, source): (ItemId, &str, &str),
    occurrences: &[MentionOccurrence],
) -> Result<()> {
    m.c.exec(
        "DELETE FROM @.mentions WHERE item=$1 AND source_kind=$2 AND source_id=$3",
        &[&item.to_string(), &kind, &source],
    )?;
    insert_source_mentions(m, (item, kind, source), occurrences)
}

pub(super) fn insert_source_mentions(
    m: &mut Mutation<'_, '_>,
    (item, kind, source): (ItemId, &str, &str),
    occurrences: &[MentionOccurrence],
) -> Result<()> {
    if occurrences.is_empty() {
        return Ok(());
    }
    let item = item.to_string();
    let offset = |value: usize| i64::try_from(value).map_err(invalid);
    let starts = occurrences.iter().map(|o| offset(o.start));
    let starts = starts.collect::<Result<Vec<_>>>()?;
    let lens = occurrences.iter().map(|o| offset(o.len));
    let lens = lens.collect::<Result<Vec<_>>>()?;
    let agents: Vec<String> = occurrences.iter().map(|o| o.agent.id.to_string()).collect();
    m.c.exec(
        "INSERT INTO @.mentions(item,source_kind,source_id,start,len,agent,created_at) \
         SELECT $1,$2,$3,s,l,a,$4 FROM unnest($5::int8[],$6::int8[],$7::text[]) AS u(s,l,a)",
        &[&item, &kind, &source, &m.ctx.now.0, &starts, &lens, &agents],
    )?;
    Ok(())
}

/// The occurrences that a save of a title or description is diffed against:
/// the stored ones, or, for a source never saved since mentions were
/// introduced (no stored occurrences and no `mention_sources` row), the old
/// text parsed and resolved at the save, so its first save does not
/// announce old mentions as new.
pub(super) fn source_baseline(
    m: &mut Mutation<'_, '_>,
    (item, kind): (ItemId, &str),
    old_text: &str,
) -> Result<Vec<MentionOccurrence>> {
    let id = item.to_string();
    let mut stored = Vec::new();
    for row in m.c.rows(
        "SELECT a.data,m.start,m.len FROM @.mentions m JOIN @.agents a ON a.id=m.agent \
         WHERE m.item=$1 AND m.source_kind=$2 AND m.source_id=$3 ORDER BY m.start",
        &[&id, &kind, &id],
    )? {
        let agent: board_core::Agent = decode(col(&row, 0)?)?;
        stored.push(MentionOccurrence {
            agent: AgentRef::from(&agent),
            start: usize::try_from(col::<i64>(&row, 1)?).map_err(invalid)?,
            len: usize::try_from(col::<i64>(&row, 2)?).map_err(invalid)?,
        });
    }
    if !stored.is_empty() || !old_text.contains('@') {
        return Ok(stored);
    }
    let saved_before = m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.mention_sources WHERE item=$1 AND source_kind=$2)",
        &[&id, &kind],
    )?;
    if saved_before {
        return Ok(stored);
    }
    Ok(reconcile_mentions(m, old_text, &[])?.occurrences)
}

/// Subscribes the agents that a title or description save mentions (see
/// [`subscribe_mentioned`]).
pub(super) fn apply_mention_subscriptions(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    added: &[AgentRef],
    outcome: &mut MentionOutcome,
) -> Result<()> {
    if added.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = added.iter().map(|a| a.id.to_string()).collect();
    let members: HashSet<AgentId> =
        m.c.rows(
            "SELECT agent_id FROM @.board_members WHERE board_id=$1 AND agent_id=ANY($2::text[])",
            &[&t.card.board_id.to_string(), &ids],
        )?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect::<Result<_>>()?;
    subscribe_mentioned(m, t, added, &members, outcome)
}

/// Whether a mention occurs in a blockquote line copied from the root.
pub(super) fn quotes_root_line(reply: &str, start: usize, root: &str) -> bool {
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

/// The agents of `added` that are members of `board`, in one statement.
pub(super) fn members_among(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    added: &[AgentRef],
) -> Result<HashSet<AgentId>> {
    if added.is_empty() {
        return Ok(HashSet::new());
    }
    let ids: Vec<String> = added.iter().map(|a| a.id.to_string()).collect();
    m.c.rows(
        "SELECT agent_id FROM @.board_members WHERE board_id=$1 AND agent_id=ANY($2::text[])",
        &[&board.to_string(), &ids],
    )?
    .iter()
    .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
    .collect()
}

fn not_subscribed(outcome: &mut MentionOutcome, agent: &AgentRef, reason: NotSubscribedReason) {
    if !outcome
        .not_subscribed
        .iter()
        .any(|e| e.agent.id == agent.id)
    {
        let agent = agent.clone();
        outcome.not_subscribed.push(NotSubscribed { agent, reason });
    }
}

/// Subscribes newly mentioned agents at the status level, except the
/// author, the owner and current subscribers. An agent outside the board
/// joins it first; at the subscriber or member cap it is reported.
pub(super) fn subscribe_mentioned(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    added: &[AgentRef],
    members: &HashSet<AgentId>,
    outcome: &mut MentionOutcome,
) -> Result<()> {
    let board = t.card.board_id;
    let mut count: Option<usize> = None;
    let mut joins = Vec::new();
    for agent in added {
        if Some(agent.id) == m.ctx.actor.id()
            || t.card.owner.as_ref().is_some_and(|o| o.id == agent.id)
            || t.card.subscriber_ids.contains(&agent.id)
        {
            continue;
        }
        // The subscriber cap first: an agent who cannot be subscribed does
        // not join the board either.
        if t.card.subscriber_ids.len() >= board_core::limits::MAX_SUBSCRIBERS {
            not_subscribed(outcome, agent, NotSubscribedReason::SubscriberLimit);
            continue;
        }
        if !members.contains(&agent.id) {
            let known = match count {
                Some(known) => known,
                None => super::member_count(m, board)?,
            };
            if known >= board_core::limits::MAX_BOARD_MEMBERS {
                count = Some(known);
                not_subscribed(outcome, agent, NotSubscribedReason::MembershipLimit);
                continue;
            }
            if joins.is_empty() && m.admin_grants_only {
                crate::store::ops::require_admin(m, board)?;
            }
            joins.push(agent.clone());
            count = Some(known + 1);
        }
        t.card.subscriber_ids.push(agent.id);
        t.subscribers.push(SubscriptionRef {
            agent: agent.clone(),
            level: SubscriptionLevel::Status,
        });
    }
    super::join_subscribers(m, board, joins)?;
    t.card.subscriber_ids.sort_unstable();
    t.card.subscriber_ids.dedup();
    t.subscribers.sort_by_key(|s| s.agent.id);
    t.card.subscriber_count = u64::try_from(t.card.subscriber_ids.len()).map_err(invalid)?;
    Ok(())
}

/// Adds a comment or progress note: its row, its mention and thread rows,
/// the item's comment count and the subscriptions of newly mentioned
/// agents, with `comment_added`, `subscribers_changed` and
/// `owner_activity` in that order.
pub(in crate::store) fn add_comment(
    m: &mut Mutation<'_, '_>,
    (id, body, options): (ItemId, CommentBody, CommentOptions),
) -> Result<CommentAdded> {
    let CommentOptions {
        kind,
        reply_to,
        precondition: pre,
        mentions_members_only,
        clear_wait,
    } = options;
    let mut t = load(&mut m.c, id, "item")?;
    t.subscribers = subscribers(&mut m.c, id)?;
    member(m, t.card.board_id, "item")?;
    let author = m
        .ctx
        .actor
        .id()
        .ok_or_else(|| invalid("an agent is required"))?;
    let cleared_wait = if let Some(wait_id) = clear_wait {
        let Some(row) = super::waits::get_by_id(&mut m.c, id, wait_id)?
            .filter(super::waits::WaitRow::is_active)
        else {
            return Err(StoreError::Conflict(
                board_core::ConflictReason::WaitCleared,
            ));
        };
        if row.agent_id != author {
            return Err(StoreError::Forbidden(
                board_store::ForbiddenReason::WaitTargetOnly,
            ));
        }
        Some(row)
    } else {
        super::waits::active_for_key(&mut m.c, id, author)?
    };
    precondition(&t.card, pre)?;
    let quoted_root = match reply_to {
        Some(reply_to) => {
            let target: Comment = m.c.data("comments", reply_to, "comment")?;
            if let Some(root) = target.reply_to {
                let text = format!("reply_to must name a root comment; root is {root}");
                return Err(StoreError::Invalid(text));
            }
            if target.item_id != id {
                let text = format!("root comment {reply_to} belongs to another item");
                return Err(StoreError::Invalid(text));
            }
            Some(target.body)
        }
        None => None,
    };
    let ending = cleared_wait.map(|row| Ending {
        from: Some(row.to_snapshot()),
        row: Some(row),
        answers: None,
        state: "cleared",
        clear_kind: board_core::WaitClearKind::Commented,
    });
    let reply = Reply {
        to: reply_to,
        quoted_root,
        kind,
        members_only: mentions_members_only,
    };
    post_reply(m, t, body, reply, None, ending).map(|(added, _)| added)
}

/// How a comment ends one wait of its item.
pub(super) struct Ending {
    pub(super) row: Option<super::waits::WaitRow>,
    pub(super) from: Option<board_core::WaitingSnapshot>,
    pub(super) answers: Option<Box<[board_core::ResolvedWaitAnswer]>>,
    pub(super) state: &'static str,
    pub(super) clear_kind: board_core::WaitClearKind,
}

/// The thread and mention options of a comment.
struct Reply {
    to: Option<CommentId>,
    quoted_root: Option<CommentBody>,
    kind: board_core::CommentKind,
    members_only: bool,
}

/// Adds a root comment to a checked item (see [`post_reply`]).
pub(super) fn post(
    m: &mut Mutation<'_, '_>,
    t: ItemDetail,
    body: CommentBody,
    structured: Option<board_core::StructuredWaitAnswers>,
    ending: Option<Ending>,
) -> Result<(CommentAdded, ItemCard)> {
    #[rustfmt::skip]
    let reply = Reply { to: None, quoted_root: None, kind: board_core::CommentKind::Comment, members_only: false };
    post_reply(m, t, body, reply, structured, ending)
}

/// Adds a comment to a checked item: the comment rows, the comment count,
/// the subscriptions of newly mentioned agents and, with an `ending`, the
/// end of the item's wait, with `comment_added`, `subscribers_changed`,
/// `item_updated` and `owner_activity` in that order.
#[expect(
    clippy::too_many_lines,
    reason = "one transaction, as in the SQLite store"
)]
fn post_reply(
    m: &mut Mutation<'_, '_>,
    mut t: ItemDetail,
    body: CommentBody,
    reply: Reply,
    structured: Option<board_core::StructuredWaitAnswers>,
    ending: Option<Ending>,
) -> Result<(CommentAdded, ItemCard)> {
    let Reply {
        to: reply_to,
        quoted_root,
        kind,
        members_only: mentions_members_only,
    } = reply;
    let id = t.card.id;
    let author = m.ctx.actor.as_agent().cloned();
    let author = author.ok_or_else(|| invalid("an agent is required"))?;
    let before = t.clone();
    let found = resolve_mentions(m, body.as_str())?;
    let mut added = found.mentioned.clone();
    if let Some(root) = &quoted_root {
        // A copied root quotation is context, not a fresh mention. An
        // explicit mention outside that quotation counts.
        added.retain(|agent| {
            found.occurrences.iter().any(|o| {
                o.agent.id == agent.id && !quotes_root_line(body.as_str(), o.start, root.as_str())
            })
        });
    }
    let comment_id = CommentId::new();
    let mention_change = (!added.is_empty()).then(|| ItemChange::Mentions {
        source: MentionSource::Comment { comment_id },
        added: added.clone(),
        removed: Vec::new(),
    });
    let mut outcome = MentionOutcome {
        mentioned: found.mentioned.clone(),
        ..MentionOutcome::default()
    };
    let mut reported = HashSet::new();
    for mention in &found.unresolved {
        if reported.insert((mention.name.clone(), mention.reason)) {
            outcome.unresolved_mentions.push(mention.clone());
        }
    }
    let board = t.card.board_id;
    let members = members_among(m, board, &added)?;
    // A mention of an agent outside the board still counts as a mention in
    // the event, but it sends no notice.
    let mut suppressed_mentions = Vec::new();
    if mentions_members_only {
        suppressed_mentions = added
            .iter()
            .filter(|agent| !members.contains(&agent.id))
            .map(|agent| agent.id)
            .collect();
        added.retain(|agent| members.contains(&agent.id));
    }
    subscribe_mentioned(m, &mut t, &added, &members, &mut outcome)?;
    let changes = subscriber_changes(&mut m.c, &before, &t)?;
    let (added_subscribers, removed_subscribers) = changes
        .iter()
        .find_map(|change| match change {
            ItemChange::Subscribers { added, removed } => Some((added.clone(), removed.clone())),
            _ => None,
        })
        .unwrap_or_default();
    #[rustfmt::skip]
    let comment = Comment {
        id: comment_id, item_id: id, author, body, kind, mentions: found.occurrences,
        created_at: m.ctx.now, reply_to, resolved_at: None, resolved_by: None,
        resolved_by_comment: None, attachments: Vec::new(), structured,
        surface: m.ctx.stored_surface(),
        client_session: m.ctx.stored_client_session().map(str::to_owned),
        revision: 0, edited_at: None, deleted_at: None,
        deleted_by: None, redacted: false, reactions: Vec::new(),
    };
    insert_comment(m, &comment)?;
    t.card.comment_count += 1;
    let owner = refresh_activity(m, &mut t.card);
    let waiting = if let Some(ending) = ending {
        if let Some(row) = &ending.row {
            super::waits::mark_ended(
                &mut m.c,
                row,
                ending.state,
                m.ctx.now,
                Some(comment.author.id),
                Some(comment.id),
                ending.clear_kind,
                None,
            )?;
        }
        super::waits::sync_projection(&mut m.c, &mut t)?;
        Some(ItemChange::WaitingOn {
            from: ending.from,
            to: None,
            comment: Some(comment.id),
            answers: ending.answers,
            reactivated: false,
            target_expired: false,
            clear_kind: Some(ending.clear_kind),
            forced: false,
            reason: None,
        })
    } else {
        None
    };
    if changes.is_empty() && waiting.is_none() {
        write_row(&mut m.c, &t)?;
    } else {
        bump(m, &before, &mut t, false)?;
    }
    if waiting.is_some() {
        super::waits::columns(&mut m.c, &t.card)?;
    }
    crate::store::inbox::clear_answered(m, id, comment.author.id)?;
    let count = t.card.comment_count;
    let changes = mention_change.map(|change| vec![change]);
    #[rustfmt::skip]
    let mut events = vec![(board, id, EventBody::CommentAdded {
        comment: comment.clone(), comment_count: count, reply_to, changes: changes.clone(),
    })];
    // What the notices of the events read besides the events: the mentions
    // that send no notice, the subscribers who get their own notice, and the
    // item as it was before the wait ended.
    m.expect_notice(
        (id, EventKind::CommentAdded),
        Notice::without_mentions(suppressed_mentions),
    );
    if !added_subscribers.is_empty() || !removed_subscribers.is_empty() {
        let subscribed = added_subscribers.iter().map(|agent| agent.id).collect();
        m.expect_notice(
            (id, EventKind::SubscribersChanged),
            Notice::without(subscribed),
        );
        #[rustfmt::skip]
        events.push((board, id, EventBody::SubscribersChanged {
            item: t.card.clone(), added: added_subscribers, removed: removed_subscribers,
        }));
    }
    if let Some(change) = waiting {
        m.expect_notice((id, EventKind::ItemUpdated), Notice::before(&before));
        #[rustfmt::skip]
        events.push((board, id, EventBody::ItemUpdated {
            item: t.card.clone(), fields: vec!["waiting_on".into()], changes: Some(vec![change]),
            dependency_recount_boards: Vec::new(),
        }));
    }
    if let Some(owner) = owner {
        let at = t.card.owner_active_at.ok_or_else(|| {
            StoreError::Internal("owner activity event requires an activity timestamp".into())
        })?;
        let body = EventBody::OwnerActivity {
            item_id: id,
            owner,
            at,
        };
        events.push((board, id, body));
    }
    let notice_start = m.mention_notices.len();
    emit_all(m, events)?;
    outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
    let added = CommentAdded {
        comment,
        comment_count: count,
        mentions: outcome.reported(),
    };
    Ok((added, t.card))
}

/// The comment row, its mention rows and its thread participants (the
/// author and each mentioned agent), in one statement each.
fn insert_comment(m: &mut Mutation<'_, '_>, comment: &Comment) -> Result<()> {
    let (id, item) = (comment.id.to_string(), comment.item_id.to_string());
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &id, &item, &comment.created_at.0, &comment.author.id.to_string(),
        &comment.author.name.as_str(), &comment.reply_to.map(|r| r.to_string()), &encode(comment)?,
    ];
    m.c.exec(
        "INSERT INTO @.comments(id,item_id,created_at,author,author_name,reply_to,data) \
         VALUES($1,$2,$3,$4,$5,$6,$7)",
        params,
    )?;
    let mentions = &comment.mentions;
    let source = (item.as_str(), id.as_str());
    insert_mentions(&mut m.c, source, comment.created_at.0, mentions)?;
    let mut participants: Vec<String> = std::iter::once(comment.author.id)
        .chain(mentions.iter().map(|o| o.agent.id))
        .map(|agent| agent.to_string())
        .collect();
    participants.sort_unstable();
    participants.dedup();
    let root = comment.reply_to.unwrap_or(comment.id).to_string();
    m.c.exec(
        "INSERT INTO @.comment_thread_participants(root_id,agent_id) \
         SELECT $1,unnest($2::text[]) ON CONFLICT DO NOTHING",
        &[&root, &participants],
    )?;
    Ok(())
}

/// The mention rows of the comment `id` of `item`, in one statement. A
/// text with no mention writes none.
pub(super) fn insert_mentions(
    c: &mut Conn<'_, '_>,
    (item, id): (&str, &str),
    at: i64,
    mentions: &[MentionOccurrence],
) -> Result<()> {
    if mentions.is_empty() {
        return Ok(());
    }
    let offset = |value: usize| i64::try_from(value).map_err(invalid);
    let starts = mentions.iter().map(|o| offset(o.start));
    let starts = starts.collect::<Result<Vec<_>>>()?;
    let lens = mentions.iter().map(|o| offset(o.len));
    let lens = lens.collect::<Result<Vec<_>>>()?;
    let agents: Vec<String> = mentions.iter().map(|o| o.agent.id.to_string()).collect();
    c.exec(
        "INSERT INTO @.mentions(item,source_kind,source_id,start,len,agent,created_at) \
         SELECT $1,'comment',$2,s,l,a,$3 FROM unnest($4::int8[],$5::int8[],$6::text[]) AS u(s,l,a)",
        &[&item, &id, &at, &starts, &lens, &agents],
    )?;
    Ok(())
}

/// One comment by id, with its attachments; a deleted comment is its
/// tombstone, and reactions are hydrated separately (see
/// `comment_edits::hydrate_reactions`).
pub(in crate::store) fn comment(c: &mut Conn<'_, '_>, id: CommentId) -> Result<Comment> {
    let mut comment: Comment = c.data("comments", id, "comment")?;
    super::attachments::hydrate_comments(c, std::slice::from_mut(&mut comment))?;
    Ok(comment)
}

/// An item's comments in creation order, or newest first, keyset-paged by
/// `(created_at, id)`. A hosted reader must be a member of the item's
/// board, else the item is missing.
pub(in crate::store) fn comments(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (item, newest_first, member): (ItemId, bool, Option<AgentId>),
    request: &PageRequest,
) -> Result<Page<Comment>> {
    let row = c.opt(
        "SELECT board_id FROM @.items WHERE id=$1",
        &[&item.to_string()],
    )?;
    let row = row.ok_or(StoreError::NotFound { what: "item" })?;
    if let Some(member) = member {
        let board = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
        crate::store::ops::require_member(c, board, member).map_err(super::read::hidden)?;
    }
    let limit = i64::from(request.limit) + 1;
    let key = |comment: &Comment| (comment.created_at.0, comment.id.to_string());
    if newest_first {
        let before: Option<(i64, String)> =
            newest_token(request, NewestRead::Comments, item, None)?;
        let order = "ORDER BY created_at DESC,id DESC";
        let mut rows: Vec<Comment> = match before {
            Some((at, id)) => c.datas(
                &format!(
                    "SELECT data FROM @.comments WHERE item_id=$1 \
                     AND (created_at,id)<($2::int8,$3::text) {order} LIMIT $4"
                ),
                &[&item.to_string(), &at, &id, &limit],
            )?,
            None => c.datas(
                &format!("SELECT data FROM @.comments WHERE item_id=$1 {order} LIMIT $2"),
                &[&item.to_string(), &limit],
            )?,
        };
        super::attachments::hydrate_comments(c, &mut rows)?;
        hydrate_reactions(c, &mut rows)?;
        let cursor = head(c, store)?;
        return page(rows, request, cursor, |comment| {
            newest(key(comment), NewestRead::Comments, item, None)
        });
    }
    let after: Option<(i64, String)> = token(request)?;
    let (at, id) = after.unwrap_or((i64::MIN, String::new()));
    let mut rows: Vec<Comment> = c.datas(
        "SELECT data FROM @.comments WHERE item_id=$1 AND (created_at,id)>($2::int8,$3::text) \
         ORDER BY created_at,id LIMIT $4",
        &[&item.to_string(), &at, &id, &limit],
    )?;
    super::attachments::hydrate_comments(c, &mut rows)?;
    hydrate_reactions(c, &mut rows)?;
    let cursor = head(c, store)?;
    page(rows, request, cursor, key)
}
