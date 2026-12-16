//! Waits, as in the SQLite store: the active wait is on the item row and
//! its card, and a cleared or answered wait is read from the newest wait
//! change in the item's events. Each write changes the item row only, in
//! targeted statements.

use board_core::{
    AgentId, AgentRef, AnswerWait, CommentBody, ConflictReason, EventBody, ItemCard, ItemChange,
    ItemDetail, ItemId, ItemKind, SetWaiting, StoreId, StructuredWaitAnswers, Timestamp, WaitId,
    WaitQuestion, WaitRead, WaitState, WaitView, WaitingSnapshot, input::Precondition,
};
use board_store::{ForbiddenReason, StoreError, WaitAnswered};

use super::{
    comments::{Ending, post},
    emit, load, member, precondition, project, refresh_activity, subscribers, write_row,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{EVENT_COLUMNS, col, event, head, invalid},
    ops::join,
};

const REFUSED: &str = "the stored wait text cannot be used again";

/// The active wait of a card.
pub(super) fn snapshot(card: &ItemCard) -> Option<WaitingSnapshot> {
    Some(WaitingSnapshot {
        agent: card.waiting_on.clone()?,
        question: card.waiting_question.clone()?,
        wait_id: card.wait_id,
        questions: card.waiting_questions.clone().map(Vec::into_boxed_slice),
        asker: card.waiting_by.clone().map(Box::new),
    })
}

/// Ends the active wait of a card.
pub(super) fn clear(card: &mut ItemCard) {
    card.waiting_on = None;
    card.waiting_by = None;
    card.waiting_question = None;
    card.waiting_questions = None;
    card.wait_id = None;
    card.waiting_since = None;
}

/// Writes the wait columns of an item row from its card.
pub(super) fn columns(c: &mut Conn<'_, '_>, card: &ItemCard) -> Result<()> {
    let agent = |a: &Option<AgentRef>| a.as_ref().map(|a| a.id.to_string());
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &card.id.to_string(), &agent(&card.waiting_on), &agent(&card.waiting_by),
        &card.waiting_question.as_deref(), &card.waiting_since.map(|at| at.0),
    ];
    c.exec(
        "UPDATE @.items SET waiting_on=$2,waiting_by=$3,waiting_question=$4,waiting_since=$5 \
         WHERE id=$1",
        params,
    )?;
    Ok(())
}

/// A new version of an item whose wait changed: the item row only.
fn save(m: &mut Mutation<'_, '_>, t: &mut ItemDetail) -> Result<()> {
    refresh_activity(m, &mut t.card);
    t.card.version += 1;
    t.card.updated_at = m.ctx.now;
    project(&mut m.c, &mut t.card)?;
    write_row(&mut m.c, t)?;
    columns(&mut m.c, &t.card)
}

fn wait_event(card: &ItemCard, change: ItemChange) -> EventBody {
    EventBody::ItemUpdated {
        item: card.clone(),
        fields: vec!["waiting_on".into()],
        changes: Some(vec![change]),
        dependency_recount_boards: Vec::new(),
    }
}

const fn change(from: Option<WaitingSnapshot>, to: Option<WaitingSnapshot>) -> ItemChange {
    #[rustfmt::skip]
    return ItemChange::WaitingOn {
        from, to, comment: None, answers: None, reactivated: false, target_expired: false,
        clear_kind: None, forced: false, reason: None,
    };
}

fn refused_text(text: &str) -> bool {
    board_core::holds_token(text.trim())
}

/// Whether a key or a string of `value`, at any depth, holds what a new
/// wait refuses (a value that does not serialize counts as refused).
fn refused_value(value: &impl serde::Serialize) -> bool {
    fn walk(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(text) => refused_text(text),
            serde_json::Value::Array(values) => values.iter().any(walk),
            serde_json::Value::Object(map) => map.iter().any(|(k, v)| refused_text(k) || walk(v)),
            _ => false,
        }
    }
    serde_json::to_value(value).map_or(true, |value| walk(&value))
}

/// Whether text that the write copies again holds what a new wait refuses:
/// the wait, the card, the board slug or the actor's name.
fn refused(
    m: &mut Mutation<'_, '_>,
    wait: Option<&WaitingSnapshot>,
    card: &ItemCard,
) -> Result<bool> {
    let row = m.c.row(
        "SELECT slug FROM @.boards WHERE id=$1",
        &[&card.board_id.to_string()],
    )?;
    let slug: &str = col(&row, 0)?;
    Ok(wait.is_some_and(refused_value)
        || refused_value(card)
        || refused_text(slug)
        || refused_text(m.ctx.actor.name()))
}

/// A replayed answer is refused when its stored text holds what a new
/// wait refuses.
pub(in crate::store) fn check_replay(method: &str, value: &serde_json::Value) -> Result<()> {
    if method == "answer_wait" && refused_value(value) {
        return Err(invalid(REFUSED));
    }
    Ok(())
}

/// An attachment that a question names as its context is on the board.
fn check_contexts(
    c: &mut Conn<'_, '_>,
    board: board_core::BoardId,
    questions: &[WaitQuestion],
) -> Result<()> {
    for question in questions {
        let Some(attachment) = question
            .context
            .as_deref()
            .and_then(|v| v.parse::<board_core::AttachmentId>().ok())
        else {
            continue;
        };
        if !c.flag(
            "SELECT EXISTS(SELECT 1 FROM @.attachments WHERE id=$1 AND board_id=$2)",
            &[&attachment.to_string(), &board.to_string()],
        )? {
            return Err(invalid(
                "question.context must name an attachment on the item's board",
            ));
        }
    }
    Ok(())
}

/// An agent that is active at the time of the write.
fn active(m: &mut Mutation<'_, '_>, id: board_core::AgentId) -> Result<AgentRef> {
    let agent: board_core::Agent = m.c.data("agents", id, "agent")?;
    if agent.state != board_core::AgentState::Active
        || agent.expires_at.is_some_and(|at| at <= m.now_at_write)
    {
        return Err(invalid(
            "owners, subscribers and waited-on agents must be active",
        ));
    }
    Ok(AgentRef::from(&agent))
}

/// The hosted caller of a write.
fn hosted(m: &Mutation<'_, '_>) -> Option<AgentId> {
    m.ctx
        .actor
        .id()
        .filter(|_| m.admin_grants_only && !m.ctx.actor.is_local_admin())
}

fn item(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemDetail> {
    let mut t = load(&mut m.c, id, "item")?;
    t.subscribers = subscribers(&mut m.c, id)?;
    member(m, t.card.board_id, "item")?;
    Ok(t)
}

fn gone() -> StoreError {
    StoreError::Conflict(ConflictReason::WaitCleared)
}

/// The latest wait of an item that is not active, and how it ended.
pub(super) struct Ended {
    snapshot: WaitingSnapshot,
    wait_id: WaitId,
    answered: bool,
    at: Timestamp,
    comment: Option<board_core::CommentId>,
    /// The board of the ending event: the item's board when the wait ended.
    origin: Option<board_core::BoardId>,
}

/// The newest wait change in the newest `WAIT_LOOKUP_EVENTS` events of an
/// item, when it ends a wait that has an id: two statements on the
/// `events` item index.
/// A hosted `member` reads it only when it holds each board that the
/// event names.
fn ended(c: &mut Conn<'_, '_>, item: ItemId, member: Option<AgentId>) -> Result<Option<Ended>> {
    let id = item.to_string();
    let bound: Option<i64> = c
        .opt(
            "SELECT seq FROM @.events WHERE item_id=$1 ORDER BY seq DESC LIMIT 1 OFFSET $2",
            &[&id, &(board_core::limits::WAIT_LOOKUP_EVENTS - 1)],
        )?
        .map(|row| col(&row, 0))
        .transpose()?;
    let sql = format!(
        "SELECT {EVENT_COLUMNS} FROM @.events WHERE item_id=$1 AND seq>=$2 \
         AND kind IN ('item_updated','item_moved','item_released') \
         AND jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"waiting_on\")') \
         ORDER BY seq DESC LIMIT 1"
    );
    let Some(row) = c.opt(&sql, &[&id, &bound.unwrap_or(0)])? else {
        return Ok(None);
    };
    let found = event(&row)?;
    if let Some(member) = member
        && !super::relations::Grants::new(member).all(c, &found.board_scope())?
    {
        return Ok(None);
    }
    let changes = match &found.body {
        EventBody::ItemUpdated { changes, .. }
        | EventBody::ItemMoved { changes, .. }
        | EventBody::ItemReleased { changes, .. } => changes.as_deref(),
        _ => None,
    };
    let change = changes
        .unwrap_or_default()
        .iter()
        .find_map(|change| match change {
            ItemChange::WaitingOn {
                from,
                to,
                comment,
                answers,
                ..
            } => Some((from, to, comment, answers)),
            _ => None,
        });
    let Some((Some(snapshot), None, comment, answers)) = change else {
        return Ok(None);
    };
    let (snapshot, comment, answered) = (snapshot.clone(), *comment, answers.is_some());
    #[rustfmt::skip]
    return Ok(snapshot.wait_id.map(|wait_id| Ended { snapshot, wait_id, answered, at: found.at, comment, origin: found.board }));
}

/// The latest wait of an item.
pub(in crate::store) fn wait_read(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (id, member): (ItemId, Option<AgentId>),
) -> Result<WaitRead> {
    let card = c.data::<ItemDetail>("items", id, "item")?.card;
    let view = |state, wait_id, w: WaitingSnapshot| WaitView {
        state,
        wait_id,
        agent: w.agent,
        asker: w.asker.map(|a| *a),
        question: w.question,
        questions: w.questions.map(Vec::from),
        since: None,
        ended_at: None,
        comment: None,
        clear_kind: None,
        reason: None,
        target_expired: false,
    };
    let wait = if card.waiting_on.is_some() {
        card.wait_id
            .zip(snapshot(&card))
            .map(|(wait_id, w)| WaitView {
                since: card.waiting_since,
                ..view(WaitState::Active, wait_id, w)
            })
    } else {
        ended(c, id, member)?.map(|e| {
            let state = if e.answered {
                WaitState::Answered
            } else {
                WaitState::Cleared
            };
            WaitView {
                ended_at: Some(e.at),
                comment: e.comment,
                ..view(state, e.wait_id, e.snapshot)
            }
        })
    };
    Ok(WaitRead {
        wait,
        waits: Vec::new(),
        cursor: head(c, store)?,
    })
}

/// Sets or replaces the wait of an item. The waited-on agent joins the
/// board (in hosted mode with a board admin's grant).
pub(in crate::store) fn set_waiting(
    m: &mut Mutation<'_, '_>,
    (id, waiting, pre): (ItemId, SetWaiting, Precondition),
) -> Result<ItemCard> {
    let waiting = waiting.validate()?;
    let mut t = item(m, id)?;
    if waiting.questions.is_some() && t.card.kind != ItemKind::Task {
        return Err(invalid("structured questions are only supported on tasks"));
    }
    if let Some(questions) = waiting.questions.as_deref() {
        check_contexts(&mut m.c, t.card.board_id, questions)?;
    }
    precondition(&t.card, pre)?;
    if m.ctx.actor.id() == Some(waiting.agent) {
        return Err(invalid("cannot wait on yourself"));
    }
    let agent = active(m, waiting.agent)?;
    join(m, t.card.board_id, agent.id, true)?;
    let from = snapshot(&t.card);
    let card = &mut t.card;
    card.waiting_on = Some(agent);
    card.waiting_by = m.ctx.actor.as_agent().cloned();
    card.waiting_question = Some(waiting.question.into_string());
    // Each wait has its own id: the events that end it name it.
    card.wait_id = Some(WaitId::new());
    card.waiting_questions = waiting.questions;
    card.waiting_since = Some(m.ctx.now);
    save(m, &mut t)?;
    let change = change(from, snapshot(&t.card));
    emit(m, t.card.board_id, id, wait_event(&t.card, change))?;
    Ok(t.card)
}

/// Clears the wait of an item. With `expected`, only that wait: the wait
/// check comes before the item preconditions.
pub(in crate::store) fn clear_waiting(
    m: &mut Mutation<'_, '_>,
    (id, expected, pre): (ItemId, Option<WaitId>, Precondition),
) -> Result<ItemCard> {
    let mut t = item(m, id)?;
    if expected.is_some_and(|w| t.card.waiting_on.is_none() || t.card.wait_id != Some(w)) {
        return Err(gone());
    }
    precondition(&t.card, pre)?;
    let Some(from) = snapshot(&t.card) else {
        return Ok(t.card);
    };
    clear(&mut t.card);
    save(m, &mut t)?;
    emit(
        m,
        t.card.board_id,
        id,
        wait_event(&t.card, change(Some(from), None)),
    )?;
    Ok(t.card)
}

/// Brings the latest cleared wait of an item back with its id.
pub(in crate::store) fn reactivate_wait(
    m: &mut Mutation<'_, '_>,
    (id, expected, pre): (ItemId, Option<WaitId>, Precondition),
) -> Result<ItemCard> {
    let mut t = item(m, id)?;
    if t.card.duplicate_of.is_some() {
        return Err(gone());
    }
    if t.card.waiting_on.is_some() {
        if expected.is_some_and(|w| t.card.wait_id != Some(w)) {
            return Err(gone());
        }
        let active = snapshot(&t.card);
        if refused(m, active.as_ref(), &t.card)? {
            return Err(invalid(REFUSED));
        }
        precondition(&t.card, pre)?;
        return Ok(t.card);
    }
    let member = hosted(m);
    // A hosted caller does not bring back a wait that ended on another board.
    let ended = ended(&mut m.c, id, member)?.ok_or_else(gone)?;
    let elsewhere = member.is_some() && ended.origin != Some(t.card.board_id);
    if ended.answered || elsewhere || expected.is_some_and(|w| w != ended.wait_id) {
        return Err(gone());
    }
    if refused(m, Some(&ended.snapshot), &t.card)? {
        return Err(invalid(REFUSED));
    }
    if let Some(questions) = ended.snapshot.questions.as_deref() {
        check_contexts(&mut m.c, t.card.board_id, questions)?;
    }
    precondition(&t.card, pre)?;
    let agent = active(m, ended.snapshot.agent.id)?;
    join(m, t.card.board_id, agent.id, true)?;
    let w = ended.snapshot;
    let card = &mut t.card;
    card.waiting_on = Some(agent);
    card.waiting_by = w.asker.map(|a| *a);
    card.waiting_question = Some(w.question);
    card.waiting_questions = w.questions.map(Vec::from);
    card.wait_id = Some(ended.wait_id);
    card.waiting_since = Some(m.ctx.now);
    save(m, &mut t)?;
    #[rustfmt::skip]
    let change = ItemChange::WaitingOn {
        from: None, to: snapshot(&t.card), comment: None, answers: None, reactivated: true, target_expired: false,
        clear_kind: None, forced: false, reason: None,
    };
    emit(m, t.card.board_id, id, wait_event(&t.card, change))?;
    Ok(t.card)
}

/// Stores one structured answer comment and ends its wait. A cleared wait
/// that is not answered can be answered too.
pub(in crate::store) fn answer_wait(
    m: &mut Mutation<'_, '_>,
    (id, answer, pre): (ItemId, AnswerWait, Precondition),
) -> Result<WaitAnswered> {
    let expected = answer
        .wait
        .ok_or_else(|| invalid("wait is required: pass the wait_id from the task card"))?;
    let t = item(m, id)?;
    if t.card.kind != ItemKind::Task {
        return Err(invalid("structured questions are only supported on tasks"));
    }
    let member = hosted(m);
    let no_group = || invalid("this wait does not have a structured question group");
    let (wait, wait_id) = match &t.card.waiting_on {
        None => match ended(&mut m.c, id, member)? {
            // A hosted caller does not answer a wait that ended on another board.
            Some(e)
                if e.wait_id == expected
                    && !e.answered
                    && t.card.duplicate_of.is_none()
                    && (member.is_none() || e.origin == Some(t.card.board_id)) =>
            {
                (e.snapshot, e.wait_id)
            }
            _ => return Err(gone()),
        },
        Some(_) if t.card.wait_id != Some(expected) => return Err(gone()),
        Some(_) => (snapshot(&t.card).ok_or_else(gone)?, expected),
    };
    let questions = wait.questions.as_deref().ok_or_else(no_group)?.to_vec();
    let author = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if wait.agent.id != author {
        return Err(StoreError::Forbidden(ForbiddenReason::WaitTargetOnly));
    }
    if refused(m, Some(&wait), &t.card)? {
        return Err(invalid(REFUSED));
    }
    // The wait check comes before the version check: a second submit
    // reads `wait_cleared`.
    precondition(&t.card, pre)?;
    let resolved = board_core::resolve_wait_answers(&questions, answer.answers)?;
    let body = CommentBody::parse(&board_core::render_wait_answers(&questions, &resolved)?)?;
    let structured = StructuredWaitAnswers {
        wait_id,
        answers: resolved.clone(),
    };
    let ending = Ending {
        from: Some(wait),
        answers: Some(resolved.into_boxed_slice()),
    };
    let (added, item) = post(m, t, body, Some(structured), Some(ending))?;
    Ok(WaitAnswered {
        item,
        comment: added.comment,
        comment_count: added.comment_count,
    })
}

/// Writes one `target_expired` event for each active wait on an expired
/// agent, in the order the waits began: the cards, their versions and
/// their waits do not change. One statement reads the item ids, and one
/// the stored card of each wait. A wait whose card does not read or is not
/// the card of its row (its item, board, asker, start and question), whose
/// text a new wait refuses or whose marker cannot be written (in its own
/// savepoint) is skipped. The result counts those three classes.
pub(in crate::store) fn mark_expired_waits(
    m: &mut Mutation<'_, '_>,
    agent: board_core::AgentId,
) -> Result<[u64; 3]> {
    let (mut skips, sql) = (
        [0; 3],
        "SELECT id FROM @.items WHERE waiting_on=$1 ORDER BY waiting_since,id",
    );
    for row in m.c.rows(sql, &[&agent.to_string()])? {
        let row = m.c.row(
            "SELECT i.card,b.slug,i.id,i.board_id,i.waiting_by,i.waiting_since,i.waiting_question \
             FROM @.items i JOIN @.boards b ON b.id=i.board_id WHERE i.id=$1",
            &[&col::<&str>(&row, 0)?],
        )?;
        let card = crate::store::db::decode::<ItemCard>(col(&row, 0)?).ok();
        let indexed = (
            col::<&str>(&row, 2)?,
            col::<&str>(&row, 3)?,
            col::<Option<&str>>(&row, 4)?,
            col::<Option<i64>>(&row, 5)?,
            col::<Option<&str>>(&row, 6)?,
        );
        let card = card.filter(|c| {
            let asker = c.waiting_by.as_ref().map(|a| a.id.to_string());
            (
                c.id.to_string().as_str(),
                c.board_id.to_string().as_str(),
                asker.as_deref(),
            ) == (indexed.0, indexed.1, indexed.2)
                && (
                    c.waiting_since.map(|at| at.0),
                    c.waiting_question.as_deref(),
                ) == (indexed.3, indexed.4)
        });
        let Some((wait, card)) =
            card.and_then(|c| Some((snapshot(&c).filter(|w| w.agent.id == agent)?, c)))
        else {
            skips[1] += 1;
            continue;
        };
        if refused_value(&card) || refused_text(col(&row, 1)?) || refused_text(m.ctx.actor.name()) {
            skips[0] += 1;
            continue;
        }
        #[rustfmt::skip]
        let change = ItemChange::WaitingOn {
            from: Some(wait.clone()), to: Some(wait), comment: None, answers: None, reactivated: false,
            target_expired: true, clear_kind: None, forced: false, reason: None,
        };
        m.c.exec("SAVEPOINT expiry_marker", &[])?;
        if emit(m, card.board_id, card.id, wait_event(&card, change)).is_err() {
            skips[2] += 1;
            m.c.exec("ROLLBACK TO SAVEPOINT expiry_marker", &[])?;
        }
        m.c.exec("RELEASE SAVEPOINT expiry_marker", &[])?;
    }
    Ok(skips)
}
