//! Comment edits, revisions and reactions, as in the SQLite store. An
//! edit saves the replaced text, indexes the mentions of the new text
//! again and derives the thread's participants again, in the one write
//! transaction that holds the workspace lock row as the serialization
//! point of an edit, a reply and a reaction. Inbox notices of these
//! events come with the inbox.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use board_core::{
    ActorRef, Agent, AgentId, AgentRef, Comment, CommentBody, CommentId, CommentRevision,
    ConflictReason, DeliverySummary, EventBody, EventKind, ItemChange, ItemDetail, ItemId, Message,
    MentionOccurrence, MentionOutcome, MentionSource, ReactionName, ReactionSummary, StoreId,
    Timestamp, Topic, DELETED_COMMENT_TEXT, comment::REMOVED_REVISION_TEXT, limits,
};
use board_store::{
    CommentDeleted, CommentEdited, DeliveryBatch, ForbiddenReason, ReactionTarget, Snapshot,
    StoreError,
};
use serde_json::Value;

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

/// Replaces a non-empty `answers` list on a waiting-on event change with
/// an empty list. An empty list or absent key is left unchanged.
fn clear_event_answers(map: &mut serde_json::Map<String, Value>) -> bool {
    if map
        .get("answers")
        .and_then(Value::as_array)
        .is_some_and(|answers| !answers.is_empty())
    {
        map.insert("answers".into(), Value::Array(Vec::new()));
        true
    } else {
        false
    }
}

/// Fields next to a comment object (in a keyed result or an event
/// payload) that come from the comment's text: `MentionOutcome` fields
/// flattened into `CommentAdded`/`CommentEdited` results, and `changes`.
const TEXT_DERIVED_SIBLINGS: &[&str] = &[
    "mentioned",
    "unresolved_mentions",
    "unresolved_omitted",
    "not_subscribed",
    "mention_notices",
    "changes",
];

/// What a redaction removes: copies of comment `id` whose body is not
/// `keep_body` lose their body (replaced by `text`), mentions and
/// structured answers.
struct Redaction<'a> {
    id: &'a str,
    keep_body: Option<&'a str>,
    text: &'a str,
}

impl Redaction<'_> {
    /// Redacts the stored copies of a notice in one JSON value.
    fn apply_to_notices(&self, value: &mut Value, seqs: &[i64]) -> bool {
        match value {
            Value::Object(map) => {
                if !(map.contains_key("id") && map.contains_key("recipient")) {
                    return map.values_mut().fold(false, |changed, child| {
                        self.apply_to_notices(child, seqs) | changed
                    });
                }
                let reference = map.get("ref");
                let by_comment = reference
                    .and_then(|reference| reference.get("comment"))
                    .and_then(Value::as_str)
                    == Some(self.id);
                let by_event = self.keep_body.is_none()
                    && reference
                        .and_then(|reference| reference.get("seq"))
                        .and_then(Value::as_i64)
                        .is_some_and(|seq| seqs.contains(&seq));
                let mut changed = false;
                if by_comment {
                    let replace = match self.keep_body {
                        None => true,
                        Some(current) => {
                            map.get("topic").and_then(Value::as_str) == Some("comment")
                                && map.get("body").and_then(Value::as_str) != Some(current)
                        }
                    };
                    if replace
                        && map.contains_key("body")
                        && map.get("body").and_then(Value::as_str) != Some(self.text)
                    {
                        map.insert("body".into(), Value::String(self.text.to_owned()));
                        changed = true;
                    }
                }
                if (by_comment && self.keep_body.is_none()) || by_event {
                    changed |= map.remove("answers").is_some();
                }
                changed
            }
            Value::Array(values) => values.iter_mut().fold(false, |changed, child| {
                self.apply_to_notices(child, seqs) | changed
            }),
            _ => false,
        }
    }

    /// Redacts one JSON value in place: every comment object with this
    /// id, and every waiting-on change that this comment answered.
    fn apply(&self, value: &mut Value, replacement: Option<&Value>) -> bool {
        match value {
            Value::Object(map) => {
                if map.get("id").and_then(Value::as_str) == Some(self.id)
                    && let Some(body) = map.get("body").and_then(Value::as_str)
                {
                    let current = self.keep_body == Some(body);
                    let done = map.get("redacted").and_then(Value::as_bool) == Some(true)
                        && body == self.text;
                    if current || done {
                        return false;
                    }
                    if let Some(Value::Object(tombstone)) = replacement {
                        map.clone_from(tombstone);
                    } else {
                        map.insert("body".into(), Value::String(self.text.to_owned()));
                        map.remove("mentions");
                        map.remove("structured");
                        if self.keep_body.is_none() {
                            map.remove("attachments");
                        }
                    }
                    map.insert("redacted".into(), Value::Bool(true));
                    return true;
                }
                let mut changed = false;
                if self.keep_body.is_none()
                    && map.get("comment").and_then(Value::as_str) == Some(self.id)
                    && clear_event_answers(map)
                {
                    changed = true;
                }
                if self.keep_body.is_none()
                    && map.get("comment_id").and_then(Value::as_str) == Some(self.id)
                    && map.contains_key("sha256")
                {
                    changed |= map.remove("path").is_some();
                    for (key, safe) in [
                        (
                            "name",
                            board_core::attachment::DELETED_ATTACHMENT_NAME,
                        ),
                        (
                            "content_type",
                            board_core::attachment::DELETED_ATTACHMENT_TYPE,
                        ),
                        (
                            "sha256",
                            board_core::attachment::DELETED_ATTACHMENT_SHA256,
                        ),
                    ] {
                        if map.get(key).and_then(Value::as_str) != Some(safe) {
                            map.insert(key.into(), Value::String(safe.to_owned()));
                            changed = true;
                        }
                    }
                }
                let mut redacted_child = false;
                for child in map.values_mut() {
                    let is_comment = child.get("id").and_then(Value::as_str) == Some(self.id)
                        && child.get("body").is_some_and(Value::is_string);
                    let child_changed = self.apply(child, replacement);
                    redacted_child |= is_comment && child_changed;
                    changed |= child_changed;
                }
                if redacted_child {
                    for key in TEXT_DERIVED_SIBLINGS {
                        changed |= map.remove(*key).is_some();
                    }
                }
                changed
            }
            Value::Array(values) => values.iter_mut().fold(false, |changed, child| {
                self.apply(child, replacement) | changed
            }),
            _ => false,
        }
    }
}

/// Rewrites the payload of every event of `item` that holds the comment.
fn redact_events(
    m: &mut Mutation<'_, '_>,
    item: ItemId,
    redaction: &Redaction<'_>,
) -> Result<Vec<i64>> {
    let rows = m.c.rows(
        "SELECT seq,data FROM @.events WHERE item_id=$1 \
         AND data::text LIKE '%' || $2 || '%' ORDER BY seq",
        &[&item.to_string(), &redaction.id],
    )?;
    let mut changed = Vec::new();
    for row in &rows {
        let seq: i64 = col(row, 0)?;
        let mut value: Value = decode(col::<&str>(row, 1)?)?;
        if redaction.apply(&mut value, None) {
            m.c.exec(
                "UPDATE @.events SET data=$2::jsonb,redacted=1 WHERE seq=$1",
                &[&seq, &encode(&value)?],
            )?;
            changed.push(seq);
        }
    }
    Ok(changed)
}

/// Drops the structured answers from live notices of rewritten events.
fn drop_notice_answers(c: &mut Conn<'_, '_>, seqs: &[i64]) -> Result<()> {
    if seqs.is_empty() {
        return Ok(());
    }
    let rows = c.rows(
        "SELECT id,data FROM @.messages WHERE event_seq=ANY($1::int8[]) \
         AND (data->>'answers') IS NOT NULL",
        &[seqs],
    )?;
    for row in &rows {
        let id: &str = col(row, 0)?;
        let mut message: Message = decode(col::<&str>(row, 1)?)?;
        message.answers = None;
        c.exec(
            "UPDATE @.messages SET data=$2 WHERE id=$1",
            &[&id, &encode(&message)?],
        )?;
    }
    Ok(())
}

/// Redacts every stored copy of a notice of the comment.
fn redact_notice_copies(
    c: &mut Conn<'_, '_>,
    item: ItemId,
    redaction: &Redaction<'_>,
    seqs: &[i64],
) -> Result<()> {
    let item_id = item.to_string();
    let events = c.rows(
        "SELECT recipient,seq,data FROM @.inbox_events \
         WHERE kind='message_received' \
         AND data->'data'->'message'->'ref'->>'item'=$1",
        &[&item_id],
    )?;
    for row in &events {
        let recipient: &str = col(row, 0)?;
        let seq: i64 = col(row, 1)?;
        let mut value: Value = decode(col::<&str>(row, 2)?)?;
        if redaction.apply_to_notices(&mut value, seqs) {
            if let Value::Object(event) = &mut value {
                event.insert("redacted".into(), Value::Bool(true));
            }
            c.exec(
                "UPDATE @.inbox_events SET data=$3 WHERE recipient=$1 AND seq=$2",
                &[&recipient, &seq, &encode(&value)?],
            )?;
        }
    }
    let results = c.rows(
        "SELECT agent,key,result FROM @.idempotency \
         WHERE method='read_messages' AND result::text LIKE '%' || $1 || '%'",
        &[&item_id],
    )?;
    for row in &results {
        let agent: &str = col(row, 0)?;
        let key: &str = col(row, 1)?;
        let mut value: Value = decode(col::<&str>(row, 2)?)?;
        if redaction.apply_to_notices(&mut value, seqs) {
            c.exec(
                "UPDATE @.idempotency SET result=$3 WHERE agent=$1 AND key=$2",
                &[&agent, &key, &encode(&value)?],
            )?;
        }
    }
    let batches = c.rows(
        "SELECT seq,batch_data FROM @.deliveries \
         WHERE batch_data IS NOT NULL AND batch_data LIKE '%' || $1 || '%'",
        &[&redaction.id],
    )?;
    for row in &batches {
        let seq: i64 = col(row, 0)?;
        let mut batch: DeliveryBatch = decode(col::<&str>(row, 1)?)?;
        let Some(newest) = batch.payload.messages.last().filter(|message| {
            message
                .reference
                .as_ref()
                .and_then(|r| r.comment)
                .is_some_and(|comment| comment.to_string() == redaction.id)
        }) else {
            continue;
        };
        let Some(summary) = batch.payload.summary.as_mut() else {
            continue;
        };
        let excerpt = match redaction.keep_body {
            None => redaction.text.to_owned(),
            Some(_) if newest.topic == Some(Topic::Comment) => {
                let msg_id = newest.id;
                match c.opt(
                    "SELECT data FROM @.messages WHERE id=$1",
                    &[&msg_id.to_string()],
                )? {
                    Some(row) => {
                        let message: Message = decode(col::<&str>(&row, 0)?)?;
                        DeliverySummary::of(&message).body_excerpt
                    }
                    None => redaction.text.to_owned(),
                }
            }
            Some(_) => continue,
        };
        if summary.body_excerpt != excerpt {
            summary.body_excerpt = excerpt;
            c.exec(
                "UPDATE @.deliveries SET batch_data=$2 WHERE seq=$1",
                &[&seq, &encode(&batch)?],
            )?;
        }
    }
    Ok(())
}

/// Rewrites the idempotency results that hold the comment.
fn redact_keyed_results(
    c: &mut Conn<'_, '_>,
    redaction: &Redaction<'_>,
    replacement: Option<&Value>,
) -> Result<usize> {
    let rows = c.rows(
        "SELECT agent,key,result FROM @.idempotency \
         WHERE result::text LIKE '%' || $1 || '%'",
        &[&redaction.id],
    )?;
    let mut changed = 0;
    for row in &rows {
        let agent: &str = col(row, 0)?;
        let key: &str = col(row, 1)?;
        let mut value: Value = decode(col::<&str>(row, 2)?)?;
        if redaction.apply(&mut value, replacement) {
            c.exec(
                "UPDATE @.idempotency SET result=$3 WHERE agent=$1 AND key=$2",
                &[&agent, &key, &encode(&value)?],
            )?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Replaces the text of live inbox notices that reference the comment.
fn redact_notices(c: &mut Conn<'_, '_>, redaction: &Redaction<'_>) -> Result<usize> {
    let rows = c.rows(
        "SELECT id,data FROM @.messages WHERE comment=$1",
        &[&redaction.id],
    )?;
    let replacement = board_core::MessageBody::parse(redaction.text)?;
    let mut changed = 0;
    for row in &rows {
        let id: &str = col(row, 0)?;
        let mut message: Message = decode(col::<&str>(row, 1)?)?;
        let quotes_removed_text = match redaction.keep_body {
            None => true,
            Some(current) => {
                message.topic == Some(Topic::Comment) && message.body.as_str() != current
            }
        };
        if !quotes_removed_text || (message.body == replacement && message.answers.is_none()) {
            continue;
        }
        message.body = replacement.clone();
        message.answers = None;
        c.exec(
            "UPDATE @.messages SET body=$2,data=$3 WHERE id=$1",
            &[&id, &message.body.as_str(), &encode(&message)?],
        )?;
        changed += 1;
    }
    Ok(changed)
}

/// The comment's author, a board admin or the local administrator.
fn require_delete_access(
    m: &mut Mutation<'_, '_>,
    comment: &Comment,
    item: &ItemDetail,
) -> Result<()> {
    let board = item.card.board_id;
    if m.ctx.actor.is_local_admin() {
        return Ok(());
    }
    super::member(m, board)?;
    let actor = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if actor == comment.author.id {
        return Ok(());
    }
    if super::uses_board_admin(m, board)? {
        Ok(())
    } else {
        Err(StoreError::Forbidden(
            ForbiddenReason::CommentDeleteRequired { board },
        ))
    }
}

/// Rebuilds a thread's `comment_thread_participants` from the surviving
/// comments: the author and current mentions of every non-deleted comment
/// in the thread (the root and its replies).
fn derive_thread_participants(c: &mut Conn<'_, '_>, comment: &Comment) -> Result<()> {
    let root = comment.reply_to.unwrap_or(comment.id).to_string();
    c.exec(
        "DELETE FROM @.comment_thread_participants WHERE root_id=$1",
        &[&root],
    )?;
    c.exec(
        "INSERT INTO @.comment_thread_participants(root_id,agent_id) \
         SELECT $1,author FROM @.comments WHERE id=$1 AND deleted_at IS NULL \
         UNION SELECT $1,author FROM @.comments WHERE reply_to=$1 AND deleted_at IS NULL \
         ON CONFLICT DO NOTHING",
        &[&root],
    )?;
    c.exec(
        "INSERT INTO @.comment_thread_participants(root_id,agent_id) \
         SELECT $1,mention.agent FROM @.mentions AS mention \
         JOIN @.comments AS comment ON comment.item_id=mention.item \
             AND comment.id=mention.source_id \
         WHERE mention.source_kind='comment' AND comment.deleted_at IS NULL \
         AND (comment.id=$1 OR comment.reply_to=$1) \
         ON CONFLICT DO NOTHING",
        &[&root],
    )?;
    Ok(())
}

/// Deletes a comment and removes its text from every stored copy.
pub(in crate::store) fn delete_comment(
    m: &mut Mutation<'_, '_>,
    id: CommentId,
) -> Result<CommentDeleted> {
    let mut comment: Comment = m.c.data("comments", id, "comment")?;
    let mut item: ItemDetail = super::load(&mut m.c, comment.item_id, "item")?;
    require_delete_access(m, &comment, &item)?;
    if comment.is_deleted() {
        return Ok(CommentDeleted {
            comment,
            comment_count: item.card.comment_count,
            removed_attachments: Vec::new(),
        });
    }
    let deleted_by = m.ctx.actor.as_agent().cloned();
    let source_id = id.to_string();
    comment.body = CommentBody::deleted();
    comment.mentions.clear();
    comment.structured = None;
    comment.attachments.clear();
    comment.deleted_at = Some(m.ctx.now);
    comment.deleted_by.clone_from(&deleted_by);
    m.c.exec(
        "UPDATE @.comments SET deleted_at=$1,deleted_by=$2,data=$3 WHERE id=$4",
        &[
            &m.ctx.now.0,
            &deleted_by.as_ref().map(|a| a.id.to_string()),
            &encode(&comment)?,
            &source_id,
        ],
    )?;
    for sql in [
        "DELETE FROM @.comment_revisions WHERE comment_id=$1",
        "DELETE FROM @.comment_reactions WHERE comment_id=$1",
        "DELETE FROM @.comment_reaction_notices WHERE comment_id=$1",
    ] {
        m.c.exec(sql, &[&source_id])?;
    }
    super::comments::persist_source_mentions(m, item.card.id, "comment", &source_id, &[])?;
    derive_thread_participants(&mut m.c, &comment)?;
    let tombstone = serde_json::to_value(&comment).map_err(crate::store::db::json_error)?;
    let redaction = Redaction {
        id: &source_id,
        keep_body: None,
        text: DELETED_COMMENT_TEXT,
    };
    let redacted_seqs = redact_events(m, item.card.id, &redaction)?;
    redact_keyed_results(&mut m.c, &redaction, Some(&tombstone))?;
    redact_notices(&mut m.c, &redaction)?;
    drop_notice_answers(&mut m.c, &redacted_seqs)?;
    redact_notice_copies(&mut m.c, item.card.id, &redaction, &redacted_seqs)?;
    item.card.comment_count = item
        .card
        .comment_count
        .checked_sub(1)
        .ok_or_else(|| StoreError::Internal("item comment count underflow".into()))?;
    super::write_row(&mut m.c, &item)?;
    super::emit(m, item.card.board_id, item.card.id, EventBody::CommentDeleted {
        comment_id: id,
        item_id: item.card.id,
        reply_to: comment.reply_to,
        deleted_by,
        at: m.ctx.now,
    })?;
    let removed_attachments =
        super::attachments::remove_comment_attachments(m, &mut item, id)?;
    super::emit(m, item.card.board_id, item.card.id, EventBody::ItemCounters {
        item_id: item.card.id,
        comment_count: item.card.comment_count,
        child_count: item.card.child_count,
        open_child_count: item.card.open_child_count,
        task_count: item.card.task_count,
        open_task_count: item.card.open_task_count,
    })?;
    m.checkpoint = true;
    Ok(CommentDeleted {
        comment,
        comment_count: item.card.comment_count,
        removed_attachments,
    })
}

/// Removes a comment's earlier texts from every stored copy, without
/// deleting the comment.
pub(in crate::store) fn purge_comment_revisions(
    m: &mut Mutation<'_, '_>,
    id: CommentId,
) -> Result<u64> {
    let comment: Comment = m.c.data("comments", id, "comment")?;
    let item: ItemDetail = super::load(&mut m.c, comment.item_id, "item")?;
    require_delete_access(m, &comment, &item)?;
    if comment.is_deleted() {
        return Ok(0);
    }
    let source_id = id.to_string();
    let purged: u64 = {
        let n = m.c.exec(
            "DELETE FROM @.comment_revisions WHERE comment_id=$1",
            &[&source_id],
        )?;
        u64::try_from(n).map_err(crate::store::db::invalid)?
    };
    let redaction = Redaction {
        id: &source_id,
        keep_body: Some(comment.body.as_str()),
        text: REMOVED_REVISION_TEXT,
    };
    let redacted = if comment.revision == 0 {
        0
    } else {
        redact_events(m, item.card.id, &redaction)?.len()
            + redact_keyed_results(&mut m.c, &redaction, None)?
            + redact_notices(&mut m.c, &redaction)?
    };
    if comment.revision > 0 {
        redact_notice_copies(&mut m.c, item.card.id, &redaction, &[])?;
    }
    derive_thread_participants(&mut m.c, &comment)?;
    if purged > 0 || redacted > 0 {
        super::emit(
            m,
            item.card.board_id,
            item.card.id,
            EventBody::CommentRevisionsPurged {
                comment_id: id,
                item_id: item.card.id,
                purged,
                purged_by: m.ctx.actor.as_agent().cloned(),
                at: m.ctx.now,
            },
        )?;
        m.checkpoint = true;
    }
    Ok(purged)
}
