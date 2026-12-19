//! Comment edits, revisions and reactions, as in the SQLite store. An
//! edit saves the replaced text, indexes the mentions of the new text
//! again and derives the thread's participants again, in the one write
//! transaction that holds the workspace lock row as the serialization
//! point of an edit, a reply and a reaction. Inbox notices of these
//! events come with the inbox.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use board_core::{
    ActorRef, Agent, AgentId, AgentRef, Comment, CommentBody, CommentId, CommentRevision,
    ConflictReason, EventBody, EventKind, ItemChange, ItemDetail, ItemId, MentionOccurrence,
    MentionOutcome, MentionSource, ReactionName, ReactionSummary, StoreId, Timestamp, limits,
};
use board_store::{CommentEdited, ForbiddenReason, ReactionTarget, Snapshot, StoreError};

use super::{
    comments::{
        bump, insert_mentions, members_among, quotes_root_line, resolve_mentions,
        subscribe_mentioned, subscriber_changes,
    },
    emit, emit_all, load, member, subscribers,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{col, decode, encode, head, integer, invalid, unsigned},
    notify::Notice,
};

/// What an edit does with the mentions of the new text.
struct Reconciled {
    occurrences: Vec<MentionOccurrence>,
    added: Vec<AgentRef>,
    removed: Vec<AgentRef>,
    outcome: MentionOutcome,
}

/// Resolves the mentions of `body` and compares them with those of the
/// comment's current text. An unknown, disabled or expired handle is
/// plain text, checked at the time of the write.
fn reconcile(
    m: &mut Mutation<'_, '_>,
    comment: &Comment,
    body: &CommentBody,
) -> Result<Reconciled> {
    let found = resolve_mentions(m, body.as_str())?;
    let previous: BTreeMap<AgentId, &AgentRef> = comment
        .mentions
        .iter()
        .map(|occurrence| (occurrence.agent.id, &occurrence.agent))
        .collect();
    let current: BTreeSet<AgentId> = found.mentioned.iter().map(|agent| agent.id).collect();
    let mut added: Vec<AgentRef> = found
        .mentioned
        .iter()
        .filter(|agent| !previous.contains_key(&agent.id))
        .cloned()
        .collect();
    let removed: Vec<AgentRef> = previous
        .iter()
        .filter(|(id, _)| !current.contains(*id))
        .map(|(_, agent)| AgentRef::clone(agent))
        .collect();
    if let Some(root) = comment.reply_to {
        // As in `add_comment`: a copied root quotation is context, not
        // a fresh mention; a mention outside that quotation still
        // counts.
        let root: Comment = m.c.data("comments", root, "comment")?;
        added.retain(|agent| {
            found.occurrences.iter().any(|occurrence| {
                occurrence.agent.id == agent.id
                    && !quotes_root_line(body.as_str(), occurrence.start, root.body.as_str())
            })
        });
    }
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
    Ok(Reconciled {
        occurrences: found.occurrences,
        added,
        removed,
        outcome,
    })
}

/// Replaces a comment's text: author only (agents and humans alike).
/// The replaced text is a revision, the newest
/// [`limits::MAX_COMMENT_REVISIONS`] stay, and `comment_edited` and,
/// for a newly mentioned agent, `subscribers_changed` are written in
/// that order. The same text again changes nothing and writes no event.
pub(in crate::store) fn edit_comment(
    m: &mut Mutation<'_, '_>,
    (id, body, if_revision): (CommentId, CommentBody, Option<u64>),
) -> Result<CommentEdited> {
    let mut comment: Comment = m.c.data("comments", id, "comment").map_err(|e| match e {
        StoreError::NotFound { .. } if m.admin_grants_only && !m.ctx.actor.is_local_admin() => {
            StoreError::NotFound { what: "item" }
        }
        e => e,
    })?;
    let mut item = load(&mut m.c, comment.item_id, "item")?;
    if !m.ctx.actor.is_local_admin() {
        member(m, item.card.board_id, "item")?;
    }
    // Nobody edits words in another author's name: a board admin and
    // the local administrator (also on behalf of the author) are
    // refused.
    let editor = match &m.ctx.actor {
        ActorRef::Agent { agent, .. } if agent.id == comment.author.id => agent.id,
        _ => return Err(StoreError::Forbidden(ForbiddenReason::AuthorRequired)),
    };
    if comment.is_deleted() {
        return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
    }
    if comment.structured.is_some() {
        return Err(StoreError::Forbidden(ForbiddenReason::StructuredAnswer));
    }
    if let Some(expected) = if_revision
        && expected != comment.revision
    {
        return Err(StoreError::Conflict(ConflictReason::RevisionMismatch {
            current_revision: comment.revision,
        }));
    }
    if comment.body == body {
        // Stored JSON keeps attachments empty; hydrate the no-op return.
        super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut comment))?;
        return Ok(CommentEdited {
            comment,
            mentions: MentionOutcome::default(),
        });
    }
    item.subscribers = subscribers(&mut m.c, item.card.id)?;
    let before = item.clone();
    let revision = comment
        .revision
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("comment revision overflow".into()))?;
    save_revision(m, &comment, revision)?;
    let mut found = reconcile(m, &comment, &body)?;
    replace_mentions(m, (item.card.id, id), &found.occurrences)?;
    let members = members_among(m, item.card.board_id, &found.added)?;
    subscribe_mentioned(m, &mut item, &found.added, &members, &mut found.outcome)?;
    let changes = subscriber_changes(&mut m.c, &before, &item)?;
    let (added_subscribers, removed_subscribers) = changes
        .iter()
        .find_map(|change| match change {
            ItemChange::Subscribers { added, removed } => Some((added.clone(), removed.clone())),
            _ => None,
        })
        .unwrap_or_default();
    // Only a save that adds or removes an agent is mention history: a
    // typo fix around an unchanged mention is not.
    let mention_change =
        (!found.added.is_empty() || !found.removed.is_empty()).then(|| ItemChange::Mentions {
            source: MentionSource::Comment { comment_id: id },
            added: found.added.clone(),
            removed: found.removed.clone(),
        });
    comment.body = body;
    comment.mentions = found.occurrences;
    comment.revision = revision;
    comment.edited_at = Some(m.ctx.now);
    m.c.exec(
        "UPDATE @.comments SET revision=$2,edited_at=$3,edited_by=$4,data=$5 WHERE id=$1",
        &[
            &id.to_string(),
            &integer(revision)?,
            &m.ctx.now.0,
            &editor.to_string(),
            &encode(&comment)?,
        ],
    )?;
    // The thread's participants follow the new text.
    derive_thread_participants(&mut m.c, &comment)?;
    if !changes.is_empty() {
        bump(m, &mut item, false)?;
    }
    // Stored JSON keeps attachments empty; hydrate the result and event.
    super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut comment))?;
    // Newly mentioned agents that are auto-subscribed receive the mention
    // notice only; suppress the duplicate subscription-change notice for them.
    if !added_subscribers.is_empty() {
        let subscribed: Vec<AgentId> = added_subscribers.iter().map(|agent| agent.id).collect();
        m.expect_notice(
            (item.card.id, EventKind::SubscribersChanged),
            Notice::without(subscribed),
        );
    }
    let changed_subscribers = (added_subscribers, removed_subscribers);
    let notice_start = m.mention_notices.len();
    publish(
        m,
        &item,
        (&comment, revision),
        (mention_change, changed_subscribers),
    )?;
    found.outcome.mention_notices = m.mention_notices[notice_start..].to_vec();
    Ok(CommentEdited {
        comment,
        mentions: found.outcome.reported(),
    })
}

/// Writes `comment_edited` and, when the edit subscribed or
/// unsubscribed an agent, `subscribers_changed`, in that order. An edit
/// that changed mentions is recorded for the activity filter for
/// mentions.
fn publish(
    m: &mut Mutation<'_, '_>,
    item: &ItemDetail,
    (comment, revision): (&Comment, u64),
    (mention_change, (added, removed)): (Option<ItemChange>, (Vec<AgentRef>, Vec<AgentRef>)),
) -> Result<()> {
    let (board, item_id) = (item.card.board_id, item.card.id);
    let edited = EventBody::CommentEdited {
        comment: comment.clone(),
        revision,
        changes: mention_change.map(|change| vec![change]),
    };
    let mut events = vec![(board, item_id, edited)];
    if !added.is_empty() || !removed.is_empty() {
        let item = item.card.clone();
        events.push((
            board,
            item_id,
            EventBody::SubscribersChanged {
                item,
                added,
                removed,
            },
        ));
    }
    emit_all(m, events)?;
    Ok(())
}

/// Saves the text that edit `revision` replaces, and keeps the newest
/// [`limits::MAX_COMMENT_REVISIONS`].
fn save_revision(m: &mut Mutation<'_, '_>, comment: &Comment, revision: u64) -> Result<()> {
    let id = comment.id.to_string();
    let at = comment.edited_at.unwrap_or(comment.created_at).0;
    m.c.exec(
        "INSERT INTO @.comment_revisions(comment_id,revision,body,mentions,editor,at) \
         VALUES($1,$2,$3,$4,$5,$6)",
        &[
            &id,
            &integer(revision)?,
            &comment.body.as_str(),
            &encode(&comment.mentions)?,
            &comment.author.id.to_string(),
            &at,
        ],
    )?;
    let kept = i64::try_from(limits::MAX_COMMENT_REVISIONS).map_err(invalid)?;
    m.c.exec(
        "DELETE FROM @.comment_revisions WHERE comment_id=$1 AND revision NOT IN \
         (SELECT revision FROM @.comment_revisions WHERE comment_id=$1 \
          ORDER BY revision DESC LIMIT $2)",
        &[&id, &kept],
    )?;
    Ok(())
}

/// Replaces the mention rows of one comment with those of its new text.
fn replace_mentions(
    m: &mut Mutation<'_, '_>,
    (item, comment): (ItemId, CommentId),
    mentions: &[MentionOccurrence],
) -> Result<()> {
    let (item, comment) = (item.to_string(), comment.to_string());
    m.c.exec(
        "DELETE FROM @.mentions WHERE item=$1 AND source_kind='comment' AND source_id=$2",
        &[&item, &comment],
    )?;
    let source = (item.as_str(), comment.as_str());
    insert_mentions(&mut m.c, source, m.ctx.now.0, mentions)
}

/// Derives a thread's participants again from the comments that remain,
/// in the caller's write transaction: the author and current mentions
/// of every comment of the thread (the root and its replies) that is
/// not deleted. It is the rule of `add_comment`, applied to live
/// comments only, so an edited comment leaves no stale participant.
/// Call after the comment's row and its mention rows are current.
fn derive_thread_participants(c: &mut Conn<'_, '_>, comment: &Comment) -> Result<()> {
    let root = comment.reply_to.unwrap_or(comment.id).to_string();
    for sql in [
        "DELETE FROM @.comment_thread_participants WHERE root_id=$1",
        "INSERT INTO @.comment_thread_participants(root_id,agent_id) \
         SELECT $1::text,author FROM @.comments WHERE id=$1 AND deleted_at IS NULL \
         UNION SELECT $1::text,author FROM @.comments WHERE reply_to=$1 AND deleted_at IS NULL \
         ON CONFLICT DO NOTHING",
        "INSERT INTO @.comment_thread_participants(root_id,agent_id) \
         SELECT $1::text,mn.agent FROM @.mentions AS mn \
         JOIN @.comments AS cm ON cm.item_id=mn.item AND cm.id=mn.source_id \
         WHERE mn.source_kind='comment' AND cm.deleted_at IS NULL \
         AND (cm.id=$1 OR cm.reply_to=$1) ON CONFLICT DO NOTHING",
    ] {
        c.exec(sql, &[&root])?;
    }
    Ok(())
}

/// Adds (`add`) or removes the actor's reaction, and returns the
/// target's reactions. A repeat changes nothing and writes no event. A
/// reaction does not wait for the author's notice: that comes with the
/// inbox.
pub(in crate::store) fn react(
    m: &mut Mutation<'_, '_>,
    (target, name, add): (ReactionTarget, ReactionName, bool),
) -> Result<Vec<ReactionSummary>> {
    if name == ReactionName::Unknown {
        return Err(StoreError::Invalid(
            "name must be one of +1, -1, eyes, check, heart, tada, rocket, thinking".into(),
        ));
    }
    let agent = m.ctx.actor.as_agent().cloned();
    let agent = agent.ok_or_else(|| invalid("an agent is required"))?;
    let item: ItemDetail = m.c.data("items", target.item, "item")?;
    member(m, item.card.board_id, "item")?;
    if let Some(id) = target.comment {
        let comment: Comment = m.c.data("comments", id, "comment")?;
        if comment.item_id != target.item {
            // In hosted mode a comment from an inaccessible board
            // normalizes to a missing comment.
            if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
                let comment_item: ItemDetail = m.c.data("items", comment.item_id, "item")?;
                member(m, comment_item.card.board_id, "comment")?;
            }
            return Err(invalid(format!(
                "comment {} belongs to another item",
                comment.id
            )));
        }
        if comment.is_deleted() {
            return Err(StoreError::Conflict(ConflictReason::CommentDeleted));
        }
    }
    let (item_id, comment_id) = (
        target.item.to_string(),
        target.comment.map(|id| id.to_string()),
    );
    let changed = if add {
        m.c.exec(
            "INSERT INTO @.comment_reactions(item,comment_id,agent,name,at) \
             VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
            &[
                &item_id,
                &comment_id,
                &agent.id.to_string(),
                &name.as_str(),
                &m.ctx.now.0,
            ],
        )?
    } else {
        m.c.exec(
            "DELETE FROM @.comment_reactions WHERE item=$1 \
             AND comment_id IS NOT DISTINCT FROM $2::text AND agent=$3 AND name=$4",
            &[&item_id, &comment_id, &agent.id.to_string(), &name.as_str()],
        )?
    };
    if changed > 0 {
        let (item_id, comment_id) = (target.item, target.comment);
        let body = if add {
            EventBody::ReactionAdded {
                item_id,
                comment_id,
                name,
                agent,
            }
        } else {
            EventBody::ReactionRemoved {
                item_id,
                comment_id,
                name,
                agent,
            }
        };
        emit(m, item.card.board_id, target.item, body)?;
    }
    summaries(&mut m.c, target)
}

/// The reactions on one target, in name order.
fn summaries(c: &mut Conn<'_, '_>, target: ReactionTarget) -> Result<Vec<ReactionSummary>> {
    let (item, comment) = (
        target.item.to_string(),
        target.comment.map(|id| id.to_string()),
    );
    let mut counts = BTreeMap::<ReactionName, u64>::new();
    let rows = c.rows(
        "SELECT name,COUNT(*) FROM @.comment_reactions \
         WHERE item=$1 AND comment_id IS NOT DISTINCT FROM $2::text GROUP BY name",
        &[&item, &comment],
    )?;
    for row in &rows {
        counts.insert(stored_name(col(row, 0)?)?, unsigned(col(row, 1)?)?);
    }
    let shown = limits::MAX_REACTION_AGENTS_SHOWN;
    let rows = c.rows(
        &format!(
            "SELECT name,data FROM (SELECT r.name,a.data,ROW_NUMBER() OVER \
             (PARTITION BY r.name ORDER BY r.at,r.agent) AS n FROM @.comment_reactions r \
             JOIN @.agents a ON a.id=r.agent WHERE r.item=$1 \
             AND r.comment_id IS NOT DISTINCT FROM $2::text) shown WHERE n<={shown} \
             ORDER BY name,n"
        ),
        &[&item, &comment],
    )?;
    let mut agents = HashMap::<ReactionName, Vec<AgentRef>>::new();
    for row in &rows {
        let agent: Agent = decode(col(row, 1)?)?;
        agents
            .entry(stored_name(col(row, 0)?)?)
            .or_default()
            .push(AgentRef::from(&agent));
    }
    let mut out: Vec<ReactionSummary> = counts
        .into_iter()
        .map(|(name, count)| ReactionSummary {
            name,
            count,
            agents: agents.remove(&name).unwrap_or_default(),
        })
        .collect();
    out.sort_by_key(|summary| summary.name.order());
    Ok(out)
}

fn stored_name(name: &str) -> Result<ReactionName> {
    ReactionName::parse(name)
        .map_err(|_| StoreError::Internal("invalid stored reaction name".into()))
}

/// Returns the comment author's id when `body` is a [`EventBody::ReactionAdded`]
/// on a comment and this (reactor, comment, name) triple has not been noticed,
/// or `None` when the reactor is the author or the dedup table already holds
/// the row.
pub(in crate::store) fn reaction_recipient(
    m: &mut Mutation<'_, '_>,
    body: &EventBody,
) -> Result<Option<AgentId>> {
    let EventBody::ReactionAdded {
        comment_id: Some(comment_id),
        name,
        agent,
        ..
    } = body
    else {
        return Ok(None);
    };
    let row = m.c.row(
        "SELECT author FROM @.comments WHERE id=$1",
        &[&comment_id.to_string()],
    )?;
    let author: AgentId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
    if author == agent.id {
        return Ok(None);
    }
    let changed = m.c.exec(
        "INSERT INTO @.comment_reaction_notices(comment_id,agent,name) \
         VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
        &[
            &comment_id.to_string(),
            &agent.id.to_string(),
            &name.as_str(),
        ],
    )?;
    Ok((changed > 0).then_some(author))
}

/// Adds each comment's reactions to a page read from the store. Two
/// statements for the whole page; a tombstone has none.
pub(in crate::store) fn hydrate_reactions(
    c: &mut Conn<'_, '_>,
    comments: &mut [Comment],
) -> Result<()> {
    let ids: Vec<String> = comments
        .iter()
        .filter(|comment| !comment.is_deleted())
        .map(|comment| comment.id.to_string())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut counts = BTreeMap::<(String, ReactionName), u64>::new();
    let rows = c.rows(
        "SELECT comment_id,name,COUNT(*) FROM @.comment_reactions \
         WHERE comment_id=ANY($1::text[]) GROUP BY comment_id,name",
        &[&ids],
    )?;
    for row in &rows {
        let key = (col::<String>(row, 0)?, stored_name(col(row, 1)?)?);
        counts.insert(key, unsigned(col(row, 2)?)?);
    }
    if counts.is_empty() {
        return Ok(());
    }
    let shown = limits::MAX_REACTION_AGENTS_SHOWN;
    let rows = c.rows(
        &format!(
            "SELECT comment_id,name,data FROM (SELECT r.comment_id,r.name,a.data,ROW_NUMBER() \
             OVER (PARTITION BY r.comment_id,r.name ORDER BY r.at,r.agent) AS n \
             FROM @.comment_reactions r JOIN @.agents a ON a.id=r.agent \
             WHERE r.comment_id=ANY($1::text[])) shown WHERE n<={shown} \
             ORDER BY comment_id,name,n"
        ),
        &[&ids],
    )?;
    let mut agents = HashMap::<(String, ReactionName), Vec<AgentRef>>::new();
    for row in &rows {
        let agent: Agent = decode(col(row, 2)?)?;
        let key = (col::<String>(row, 0)?, stored_name(col(row, 1)?)?);
        agents.entry(key).or_default().push(AgentRef::from(&agent));
    }
    let mut by_comment = HashMap::<String, Vec<ReactionSummary>>::new();
    for ((comment, name), count) in counts {
        let shown = agents.remove(&(comment.clone(), name)).unwrap_or_default();
        by_comment
            .entry(comment)
            .or_default()
            .push(ReactionSummary {
                name,
                count,
                agents: shown,
            });
    }
    for comment in comments {
        if let Some(mut reactions) = by_comment.remove(&comment.id.to_string()) {
            reactions.sort_by_key(|summary| summary.name.order());
            comment.reactions = reactions;
        }
    }
    Ok(())
}

/// Reads the reactions on one target. A `scoped` read (a hosted
/// member's) has resolved the item already and reads a comment of
/// another item as a missing item.
pub(in crate::store) fn list_reactions(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    target: ReactionTarget,
    scoped: bool,
) -> Result<Snapshot<Vec<ReactionSummary>>> {
    let item = target.item.to_string();
    if !c.flag("SELECT EXISTS(SELECT 1 FROM @.items WHERE id=$1)", &[&item])? {
        return Err(StoreError::NotFound { what: "item" });
    }
    if let Some(id) = target.comment {
        if scoped {
            let belongs = c.flag(
                "SELECT EXISTS(SELECT 1 FROM @.comments WHERE id=$1 AND item_id=$2)",
                &[&id.to_string(), &item],
            )?;
            if !belongs {
                return Err(StoreError::NotFound { what: "item" });
            }
        } else {
            let comment: Comment = c.data("comments", id, "comment")?;
            if comment.item_id != target.item {
                return Err(invalid(format!(
                    "comment {} belongs to another item",
                    comment.id
                )));
            }
        }
    }
    Ok(Snapshot {
        value: summaries(c, target)?,
        cursor: head(c, store)?,
    })
}

/// Reads a comment's saved earlier texts, oldest first.
pub(in crate::store) fn comment_revisions(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    id: CommentId,
) -> Result<Snapshot<Vec<CommentRevision>>> {
    let comment: Comment = c.data("comments", id, "comment")?;
    let rows = c.rows(
        "SELECT revision,body,mentions,at FROM @.comment_revisions \
         WHERE comment_id=$1 ORDER BY revision",
        &[&id.to_string()],
    )?;
    let revisions = rows
        .iter()
        .map(|row| {
            Ok(CommentRevision {
                comment_id: id,
                revision: unsigned(col(row, 0)?)?,
                body: CommentBody::parse(col::<&str>(row, 1)?).map_err(invalid)?,
                mentions: decode::<Vec<MentionOccurrence>>(col(row, 2)?)?,
                author: comment.author.clone(),
                at: Timestamp(col(row, 3)?),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Snapshot {
        value: revisions,
        cursor: head(c, store)?,
    })
}
