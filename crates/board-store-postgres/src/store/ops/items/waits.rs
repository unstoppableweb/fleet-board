//! Multi-wait persistence, projection sync, and mutations for PostgreSQL.

use board_core::{
    AgentId, AgentRef, AnswerWait, BoardId, CommentBody, CommentId, ConflictReason, EventBody,
    ItemCard, ItemChange, ItemDetail, ItemId, SetWaiting, StoreId, StructuredWaitAnswers,
    Timestamp, WaitCardEntry, WaitClearKind, WaitId, WaitQuestion, WaitRead, WaitState, WaitView,
    WaitingSnapshot, input::Precondition, wait_question_preview,
};
use board_store::{ClearWaiting, ForbiddenReason, StoreError, WaitAnswered, WaitFilter};
use serde::{Deserialize, Serialize};

use super::{
    comments::{Ending, post},
    emit, load, member, precondition, project, refresh_activity, subscribers, write_row,
};
use crate::store::{
    Conn, Mutation, Result,
    db::{EVENT_COLUMNS, col, decode, encode, event, head, invalid},
    ops::join,
};

const REFUSED: &str = "the stored wait text cannot be used again";

const SELECT_COLS: &str = "wait_id,item_id,board_id,agent_id,asker_id,state,question,since,ended_at,ended_comment,target_expired,data";

/// JSON payload stored in `item_waits.data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredWaitData {
    pub(super) agent: AgentRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) asker: Option<AgentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) questions: Option<Vec<WaitQuestion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clear_kind: Option<WaitClearKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clear_reason: Option<String>,
}

/// Decoded row from `item_waits`.
#[derive(Debug, Clone)]
pub(super) struct WaitRow {
    pub(super) wait_id: WaitId,
    pub(super) item_id: ItemId,
    pub(super) board_id: BoardId,
    pub(super) agent_id: AgentId,
    pub(super) asker_id: Option<AgentId>,
    pub(super) state: String,
    pub(super) question: String,
    pub(super) since: Timestamp,
    pub(super) ended_at: Option<Timestamp>,
    pub(super) ended_comment: Option<CommentId>,
    pub(super) target_expired: bool,
    pub(super) data: StoredWaitData,
}

impl WaitRow {
    pub(super) fn is_active(&self) -> bool {
        self.state == "active"
    }

    pub(super) fn is_reactivable(&self) -> bool {
        matches!(self.state.as_str(), "cleared" | "withdrawn")
    }

    pub(super) fn is_late_answerable(&self) -> bool {
        self.state == "cleared"
    }

    pub(super) fn wire_state(&self) -> WaitState {
        match self.state.as_str() {
            "active" => WaitState::Active,
            "answered" => WaitState::Answered,
            _ => WaitState::Cleared,
        }
    }

    pub(super) fn effective_clear_kind(&self) -> Option<WaitClearKind> {
        self.data.clear_kind.or_else(|| match self.state.as_str() {
            "answered" => Some(WaitClearKind::Answered),
            "cleared" if self.ended_comment.is_some() => Some(WaitClearKind::Commented),
            "cleared" => Some(WaitClearKind::Cleared),
            "withdrawn" => Some(WaitClearKind::Withdrawn),
            "forced" => Some(WaitClearKind::Forced),
            "replaced" => Some(WaitClearKind::Replaced),
            _ => None,
        })
    }

    pub(super) fn to_snapshot(&self) -> WaitingSnapshot {
        WaitingSnapshot {
            agent: self.data.agent.clone(),
            question: self.question.clone(),
            wait_id: Some(self.wait_id),
            questions: self
                .data
                .questions
                .as_ref()
                .map(|q| q.clone().into_boxed_slice()),
            asker: self.data.asker.clone().map(Box::new),
        }
    }

    pub(super) fn to_card_entry(&self) -> WaitCardEntry {
        let (question_preview, question_truncated) = wait_question_preview(&self.question);
        let question_count = self
            .data
            .questions
            .as_ref()
            .and_then(|q| u32::try_from(q.len()).ok());
        WaitCardEntry {
            wait_id: self.wait_id,
            agent: self.data.agent.clone(),
            asker: self.data.asker.clone(),
            since: self.since,
            question_preview,
            question_truncated,
            question_count,
            target_expired: self.target_expired,
        }
    }

    pub(super) fn to_view(&self) -> WaitView {
        WaitView {
            state: self.wire_state(),
            wait_id: self.wait_id,
            agent: self.data.agent.clone(),
            asker: self.data.asker.clone(),
            question: self.question.clone(),
            questions: self.data.questions.clone(),
            since: self.is_active().then_some(self.since),
            ended_at: self.ended_at,
            comment: self.ended_comment,
            clear_kind: (!self.is_active())
                .then(|| self.effective_clear_kind())
                .flatten(),
            reason: self.data.clear_reason.clone(),
            target_expired: self.target_expired,
        }
    }
}

fn read_row(row: &postgres::Row) -> Result<WaitRow> {
    let wait_id: &str = col(row, 0)?;
    let item_id: &str = col(row, 1)?;
    let board_id: &str = col(row, 2)?;
    let agent_id: &str = col(row, 3)?;
    let asker_id: Option<&str> = col(row, 4)?;
    let state: String = col(row, 5)?;
    let question: String = col(row, 6)?;
    let since: i64 = col(row, 7)?;
    let ended_at: Option<i64> = col(row, 8)?;
    let ended_comment: Option<&str> = col(row, 9)?;
    let target_expired: i64 = col(row, 10)?;
    let data: &str = col(row, 11)?;
    Ok(WaitRow {
        wait_id: wait_id.parse().map_err(invalid)?,
        item_id: item_id.parse().map_err(invalid)?,
        board_id: board_id.parse().map_err(invalid)?,
        agent_id: agent_id.parse().map_err(invalid)?,
        asker_id: asker_id.map(str::parse).transpose().map_err(invalid)?,
        state,
        question,
        since: Timestamp(since),
        ended_at: ended_at.map(Timestamp),
        ended_comment: ended_comment.map(str::parse).transpose().map_err(invalid)?,
        target_expired: target_expired != 0,
        data: decode(data)?,
    })
}

/// All active waits on `item_id`, ordered oldest first (`since ASC, wait_id ASC`).
pub(super) fn active_for_item(c: &mut Conn<'_, '_>, item_id: ItemId) -> Result<Vec<WaitRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM @.item_waits \
         WHERE item_id=$1 AND state='active' ORDER BY since,wait_id"
    );
    c.rows(&sql, &[&item_id.to_string()])?
        .iter()
        .map(read_row)
        .collect()
}

/// Full active wait views for `ItemDetail.active_waits`, ordered oldest first.
pub(super) fn active_wait_views(c: &mut Conn<'_, '_>, item_id: ItemId) -> Result<Vec<WaitView>> {
    Ok(active_for_item(c, item_id)?
        .iter()
        .map(WaitRow::to_view)
        .collect())
}

/// Looks up one wait row on `item_id` by exact `wait_id` (any state).
pub(super) fn get_by_id(
    c: &mut Conn<'_, '_>,
    item_id: ItemId,
    wait_id: WaitId,
) -> Result<Option<WaitRow>> {
    let sql = format!("SELECT {SELECT_COLS} FROM @.item_waits WHERE wait_id=$1 AND item_id=$2");
    c.opt(&sql, &[&wait_id.to_string(), &item_id.to_string()])?
        .as_ref()
        .map(read_row)
        .transpose()
}

/// Looks up the active wait for `(item_id, agent_id, COALESCE(asker_id, ''))`.
fn active_for_key(
    c: &mut Conn<'_, '_>,
    item_id: ItemId,
    agent_id: AgentId,
    asker_id: Option<AgentId>,
) -> Result<Option<WaitRow>> {
    let asker = asker_id.map_or_default(|id| id.to_string());
    let sql = format!(
        "SELECT {SELECT_COLS} FROM @.item_waits \
         WHERE item_id=$1 AND agent_id=$2 AND COALESCE(asker_id,'')=$3 AND state='active'"
    );
    c.opt(&sql, &[&item_id.to_string(), &agent_id.to_string(), &asker])?
        .as_ref()
        .map(read_row)
        .transpose()
}

/// Latest ended wait that matches the filters and board scope.
fn latest_ended(
    c: &mut Conn<'_, '_>,
    item_id: ItemId,
    filter: WaitFilter,
    board: Option<BoardId>,
    member: Option<AgentId>,
) -> Result<Option<WaitRow>> {
    let mut query = super::Query::new(&format!(
        "SELECT {SELECT_COLS} FROM @.item_waits w WHERE item_id=$1 AND state<>'active'"
    ));
    query.params.push(Box::new(item_id.to_string()));
    if let Some(agent) = filter.agent {
        query.bind(" AND agent_id=?", agent.to_string());
    }
    if let Some(asker) = filter.asker {
        query.bind(" AND asker_id=?", asker.to_string());
    }
    if let Some(board) = board {
        query.bind(" AND board_id=?", board.to_string());
    }
    if let Some(member) = member {
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.board_members bm WHERE bm.board_id=w.board_id AND bm.agent_id=?)",
            member.to_string(),
        );
    }
    query.push(" ORDER BY ended_seq DESC,wait_id DESC LIMIT 1");
    let rows = query.rows(c)?;
    rows.first().map(read_row).transpose()
}

/// Inserts a new active row into `item_waits`.
fn insert_active(c: &mut Conn<'_, '_>, row: &WaitRow) -> Result<()> {
    let wait_id = row.wait_id.to_string();
    let item_id = row.item_id.to_string();
    let board_id = row.board_id.to_string();
    let agent_id = row.agent_id.to_string();
    let asker_id = row.asker_id.map(|id| id.to_string());
    let target_expired = i64::from(row.target_expired);
    let data = encode(&row.data)?;
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &wait_id, &item_id, &board_id, &agent_id, &asker_id,
        &row.question.as_str(), &row.since.0, &target_expired, &data,
    ];
    c.exec(
        "INSERT INTO @.item_waits(wait_id,item_id,board_id,agent_id,asker_id,state,question,\
         since,ended_at,ended_seq,ended_by,ended_comment,target_expired,data) \
         VALUES($1,$2,$3,$4,$5,'active',$6,$7,NULL,NULL,NULL,NULL,$8,$9)",
        params,
    )?;
    Ok(())
}

/// Marks an existing wait row ended with a strictly increasing per-item `ended_seq`.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to item_waits columns"
)]
pub(super) fn mark_ended(
    c: &mut Conn<'_, '_>,
    row: &WaitRow,
    state: &str,
    ended_at: Timestamp,
    ended_by: Option<AgentId>,
    ended_comment: Option<CommentId>,
    clear_kind: WaitClearKind,
    clear_reason: Option<String>,
) -> Result<()> {
    let mut data = row.data.clone();
    data.clear_kind = Some(clear_kind);
    data.clear_reason = clear_reason;
    let wait_id = row.wait_id.to_string();
    let item_id = row.item_id.to_string();
    let ended_by = ended_by.map(|id| id.to_string());
    let ended_comment = ended_comment.map(|id| id.to_string());
    let encoded = encode(&data)?;
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &wait_id, &state, &ended_at.0, &ended_by, &ended_comment, &encoded, &item_id,
    ];
    c.exec(
        "UPDATE @.item_waits SET state=$2,ended_at=$3,\
         ended_seq=COALESCE((SELECT MAX(ended_seq) FROM @.item_waits WHERE item_id=$7),0)+1,\
         ended_by=$4,ended_comment=$5,data=$6 WHERE wait_id=$1",
        params,
    )?;
    Ok(())
}

/// Restores an ended `item_waits` row back to `active` with the same `wait_id`.
fn reactivate_row(
    c: &mut Conn<'_, '_>,
    row: &WaitRow,
    board_id: BoardId,
    agent: AgentRef,
    since: Timestamp,
) -> Result<()> {
    let mut data = row.data.clone();
    data.agent = agent;
    data.clear_kind = None;
    data.clear_reason = None;
    let wait_id = row.wait_id.to_string();
    let board_id = board_id.to_string();
    let encoded = encode(&data)?;
    c.exec(
        "UPDATE @.item_waits SET state='active',board_id=$2,since=$3,ended_at=NULL,\
         ended_seq=NULL,ended_by=NULL,ended_comment=NULL,target_expired=0,data=$4 \
         WHERE wait_id=$1",
        &[&wait_id, &board_id, &since.0, &encoded],
    )?;
    Ok(())
}

/// Syncs `item.card` (single-wait fields + `waits`) and `item.active_waits`
/// from `item_waits`.
pub(super) fn sync_projection(c: &mut Conn<'_, '_>, item: &mut ItemDetail) -> Result<()> {
    let active = active_for_item(c, item.card.id)?;
    item.card.waits = active.iter().map(WaitRow::to_card_entry).collect();
    if let Some(oldest) = active.first() {
        item.card.waiting_on = Some(oldest.data.agent.clone());
        item.card.waiting_by.clone_from(&oldest.data.asker);
        item.card.waiting_question = Some(oldest.question.clone());
        item.card
            .waiting_questions
            .clone_from(&oldest.data.questions);
        item.card.wait_id = Some(oldest.wait_id);
        item.card.waiting_since = Some(oldest.since);
    } else {
        item.card.waiting_on = None;
        item.card.waiting_by = None;
        item.card.waiting_question = None;
        item.card.waiting_questions = None;
        item.card.wait_id = None;
        item.card.waiting_since = None;
    }
    item.active_waits = active.iter().map(WaitRow::to_view).collect();
    Ok(())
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

fn load_item(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemDetail> {
    let mut t = load(&mut m.c, id, "item")?;
    t.subscribers = subscribers(&mut m.c, id)?;
    Ok(t)
}

fn item(m: &mut Mutation<'_, '_>, id: ItemId) -> Result<ItemDetail> {
    let t = load_item(m, id)?;
    member(m, t.card.board_id, "item")?;
    Ok(t)
}

fn gone() -> StoreError {
    StoreError::Conflict(ConflictReason::WaitCleared)
}

/// The latest pre-table ended wait of an item from the event log.
struct Ended {
    snapshot: WaitingSnapshot,
    wait_id: WaitId,
    answered: bool,
    at: Timestamp,
    comment: Option<board_core::CommentId>,
    origin: Option<board_core::BoardId>,
}

/// Searches the newest `WAIT_LOOKUP_EVENTS` events for a wait with no table row.
fn ended(c: &mut Conn<'_, '_>, item: ItemId, member: Option<AgentId>) -> Result<Option<Ended>> {
    let id = item.to_string();
    if c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_waits WHERE item_id=$1 AND state='active') \
         OR EXISTS(SELECT 1 FROM @.item_waits WHERE item_id=$1 AND state<>'active')",
        &[&id],
    )? {
        return Ok(None);
    }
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

/// Active and ended waits of an item, optionally filtered by `filter`.
pub(in crate::store) fn wait_read(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (id, filter, member): (ItemId, WaitFilter, Option<AgentId>),
) -> Result<WaitRead> {
    let hosted_board = if member.is_some() {
        let row = c.row(
            "SELECT board_id FROM @.items WHERE id=$1",
            &[&id.to_string()],
        )?;
        Some(col::<&str>(&row, 0)?.parse::<BoardId>().map_err(invalid)?)
    } else {
        None
    };
    let matches_filter = |view: &WaitView| {
        filter.agent.is_none_or(|a| view.agent.id == a)
            && filter
                .asker
                .is_none_or(|k| view.asker.as_ref().is_some_and(|a| a.id == k))
    };
    let single_view = |state, wait_id, w: WaitingSnapshot| WaitView {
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
    let fallback_view = |e: Ended| {
        let state = if e.answered {
            WaitState::Answered
        } else {
            WaitState::Cleared
        };
        WaitView {
            ended_at: Some(e.at),
            comment: e.comment,
            ..single_view(state, e.wait_id, e.snapshot)
        }
    };

    let fallback = |conn: &mut Conn<'_, '_>| -> Result<Option<WaitView>> {
        Ok(ended(conn, id, member)?
            .filter(|ended| hosted_board.is_none_or(|board| ended.origin == Some(board)))
            .filter(|ended| filter.wait.is_none_or(|wait| wait == ended.wait_id))
            .map(fallback_view)
            .filter(matches_filter))
    };
    let (wait, waits) = if let Some(wait_id) = filter.wait {
        if let Some(row) = get_by_id(c, id, wait_id)? {
            let visible = if let Some(member) = member.filter(|_| !row.is_active()) {
                hosted_board == Some(row.board_id)
                    && super::relations::Grants::new(member).holds(c, row.board_id)?
            } else {
                true
            };
            let view = visible.then(|| row.to_view()).filter(matches_filter);
            let active = view
                .as_ref()
                .filter(|v| v.state == WaitState::Active)
                .cloned()
                .into_iter()
                .collect();
            (view, active)
        } else {
            (fallback(c)?, Vec::new())
        }
    } else {
        let active: Vec<WaitView> = active_for_item(c, id)?
            .iter()
            .map(WaitRow::to_view)
            .filter(matches_filter)
            .collect();
        if !active.is_empty() {
            (Some(active[0].clone()), active)
        } else if let Some(row) = latest_ended(c, id, filter, hosted_board, member)? {
            (Some(row.to_view()), Vec::new())
        } else {
            (fallback(c)?, Vec::new())
        }
    };
    Ok(WaitRead {
        wait,
        waits,
        cursor: head(c, store)?,
    })
}

#[derive(Clone, Copy)]
pub(in crate::store) enum WaitMode {
    Single,
    Multiple,
}

pub(in crate::store) fn set_waiting(
    m: &mut Mutation<'_, '_>,
    (id, waiting, mode, replace_wait, pre): (
        ItemId,
        SetWaiting,
        WaitMode,
        Option<WaitId>,
        Precondition,
    ),
) -> Result<ItemCard> {
    let waiting = waiting.validate()?;
    let mut t = item(m, id)?;
    if let Some(questions) = waiting.questions.as_deref() {
        check_contexts(&mut m.c, t.card.board_id, questions)?;
    }
    if m.ctx.actor.id() == Some(waiting.agent) {
        return Err(invalid("cannot wait on yourself"));
    }
    let asker_id = m.ctx.actor.id();
    let existing = match mode {
        WaitMode::Multiple => active_for_key(&mut m.c, id, waiting.agent, asker_id)?,
        WaitMode::Single => {
            let mut rows = active_for_item(&mut m.c, id)?;
            rows.retain(|row| row.asker_id == asker_id);
            if rows.len() > 1 {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    count: u64::try_from(rows.len()).map_err(invalid)?,
                }));
            }
            rows.pop()
        }
    };
    if let Some(expected_wid) = replace_wait
        && existing
            .as_ref()
            .is_none_or(|row| row.wait_id != expected_wid)
    {
        return Err(gone());
    }
    if existing.is_none() {
        let active_count = active_for_item(&mut m.c, id)?.len();
        if active_count >= board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM {
            return Err(StoreError::Conflict(ConflictReason::TooManyWaits {
                limit: u64::try_from(board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM)
                    .map_err(invalid)?,
            }));
        }
    }
    precondition(&t.card, pre)?;
    let agent = active(m, waiting.agent)?;
    join(m, t.card.board_id, agent.id, true)?;
    let from = if let Some(old) = &existing {
        mark_ended(
            &mut m.c,
            old,
            "replaced",
            m.ctx.now,
            asker_id,
            None,
            WaitClearKind::Replaced,
            None,
        )?;
        Some(old.to_snapshot())
    } else {
        None
    };
    let new_row = WaitRow {
        wait_id: WaitId::new(),
        item_id: id,
        board_id: t.card.board_id,
        agent_id: agent.id,
        asker_id,
        state: "active".to_owned(),
        question: waiting.question.into_string(),
        since: m.ctx.now,
        ended_at: None,
        ended_comment: None,
        target_expired: false,
        data: StoredWaitData {
            agent,
            asker: m.ctx.actor.as_agent().cloned(),
            questions: waiting.questions,
            clear_kind: None,
            clear_reason: None,
        },
    };
    insert_active(&mut m.c, &new_row)?;
    let to = Some(new_row.to_snapshot());
    sync_projection(&mut m.c, &mut t)?;
    save(m, &mut t)?;
    #[rustfmt::skip]
    let change = ItemChange::WaitingOn {
        clear_kind: from.as_ref().map(|_| WaitClearKind::Replaced),
        from, to, comment: None, answers: None, reactivated: false, target_expired: false,
        forced: false, reason: None,
    };
    emit(m, t.card.board_id, id, wait_event(&t.card, change))?;
    Ok(t.card)
}

/// Clears one targeted active wait of an item.
pub(in crate::store) fn clear_waiting(
    m: &mut Mutation<'_, '_>,
    (id, clear, mode, pre): (ItemId, ClearWaiting, WaitMode, Precondition),
) -> Result<ItemCard> {
    let reason =
        board_core::normalize_wait_clear_reason(clear.reason.as_deref()).map_err(invalid)?;
    let mut t = load_item(m, id)?;
    let is_local_admin = m.ctx.actor.is_local_admin();
    if !is_local_admin {
        member(m, t.card.board_id, "item")?;
    }
    let active_rows = active_for_item(&mut m.c, id)?;

    let target = if let Some(wid) = clear.wait {
        let matched = active_rows.into_iter().find(|w| {
            w.wait_id == wid
                && clear.agent.is_none_or(|a| w.agent_id == a)
                && clear.asker.is_none_or(|k| w.asker_id == Some(k))
        });
        match matched {
            Some(row) => row,
            None => return Err(gone()),
        }
    } else if clear.agent.is_some() || clear.asker.is_some() {
        let mut matched: Vec<_> = active_rows
            .into_iter()
            .filter(|w| {
                clear.agent.is_none_or(|a| w.agent_id == a)
                    && clear.asker.is_none_or(|k| w.asker_id == Some(k))
            })
            .collect();
        match matched.len() {
            0 => {
                precondition(&t.card, pre)?;
                return Ok(t.card);
            }
            1 => matched.swap_remove(0),
            count => {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    count: u64::try_from(count).map_err(invalid)?,
                }));
            }
        }
    } else {
        match active_rows.len() {
            0 => {
                precondition(&t.card, pre)?;
                return Ok(t.card);
            }
            1 => active_rows.into_iter().next().ok_or_else(gone)?,
            count => {
                return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                    count: u64::try_from(count).map_err(invalid)?,
                }));
            }
        }
    };

    let actor_id = m.ctx.actor.id();
    let is_recipient = actor_id == Some(target.agent_id);
    let is_asker = target.asker_id.is_some() && actor_id == target.asker_id;
    if matches!(mode, WaitMode::Multiple)
        && !is_recipient
        && !is_asker
        && !is_local_admin
        && !clear.force
    {
        return Err(StoreError::Forbidden(
            ForbiddenReason::WaitClearRequiresForce {
                wait_id: target.wait_id,
                agent: Box::new(target.data.agent),
                asker: target.data.asker.map(Box::new),
            },
        ));
    }
    precondition(&t.card, pre)?;

    let (state, clear_kind, forced, stored_reason) = if clear.force && !is_recipient && !is_asker {
        ("forced", WaitClearKind::Forced, true, reason)
    } else if is_recipient {
        ("cleared", WaitClearKind::Cleared, false, None)
    } else if is_asker {
        ("withdrawn", WaitClearKind::Withdrawn, false, None)
    } else {
        ("cleared", WaitClearKind::Cleared, false, None)
    };
    let from = Some(target.to_snapshot());
    mark_ended(
        &mut m.c,
        &target,
        state,
        m.ctx.now,
        actor_id,
        None,
        clear_kind,
        stored_reason.clone(),
    )?;
    sync_projection(&mut m.c, &mut t)?;
    save(m, &mut t)?;
    #[rustfmt::skip]
    let change = ItemChange::WaitingOn {
        from, to: None, comment: None, answers: None, reactivated: false, target_expired: false,
        clear_kind: Some(clear_kind), forced, reason: stored_reason,
    };
    emit(m, t.card.board_id, id, wait_event(&t.card, change))?;
    Ok(t.card)
}

/// Brings a cleared or withdrawn wait of an item back with its `wait_id`.
pub(in crate::store) fn reactivate_wait(
    m: &mut Mutation<'_, '_>,
    (id, expected, pre): (ItemId, Option<WaitId>, Precondition),
) -> Result<ItemCard> {
    let mut t = item(m, id)?;
    if t.card.duplicate_of.is_some() {
        return Err(gone());
    }
    let member_id = hosted(m);
    let hosted_board = member_id.map(|_| t.card.board_id);
    let active_rows = active_for_item(&mut m.c, id)?;

    let (stored_row, fallback_ended) = if let Some(wid) = expected {
        match get_by_id(&mut m.c, id, wid)? {
            Some(row) if row.is_active() => {
                let snap = row.to_snapshot();
                if refused(m, Some(&snap), &t.card)? {
                    return Err(invalid(REFUSED));
                }
                precondition(&t.card, pre)?;
                return Ok(t.card);
            }
            Some(row) if row.is_reactivable() && hosted_board.is_none_or(|b| row.board_id == b) => {
                (Some(row), None)
            }
            Some(_) => return Err(gone()),
            None => match ended(&mut m.c, id, member_id)? {
                Some(e)
                    if !e.answered
                        && e.wait_id == wid
                        && hosted_board.is_none_or(|b| e.origin == Some(b)) =>
                {
                    (None, Some(e))
                }
                _ => return Err(gone()),
            },
        }
    } else {
        if !active_rows.is_empty() {
            if active_rows.len() == 1 {
                let snap = active_rows[0].to_snapshot();
                if refused(m, Some(&snap), &t.card)? {
                    return Err(invalid(REFUSED));
                }
                precondition(&t.card, pre)?;
                return Ok(t.card);
            }
            return Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
                count: u64::try_from(active_rows.len()).map_err(invalid)?,
            }));
        }
        match latest_ended(&mut m.c, id, WaitFilter::default(), hosted_board, None)? {
            Some(row) if row.is_reactivable() => (Some(row), None),
            Some(_) => return Err(gone()),
            None => match ended(&mut m.c, id, member_id)? {
                Some(e) if !e.answered && hosted_board.is_none_or(|b| e.origin == Some(b)) => {
                    (None, Some(e))
                }
                _ => return Err(gone()),
            },
        }
    };

    let (wait_id, snapshot) = if let Some(row) = &stored_row {
        (row.wait_id, row.to_snapshot())
    } else if let Some(e) = &fallback_ended {
        (e.wait_id, e.snapshot.clone())
    } else {
        return Err(gone());
    };
    let asker_id = snapshot.asker.as_deref().map(|a| a.id);
    if let Some(conflict) = active_for_key(&mut m.c, id, snapshot.agent.id, asker_id)? {
        return Err(StoreError::Conflict(ConflictReason::WaitExists {
            wait_id: conflict.wait_id,
            agent: Box::new(conflict.data.agent),
            asker: conflict.data.asker.map(Box::new),
        }));
    }
    if active_rows.len() >= board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM {
        return Err(StoreError::Conflict(ConflictReason::TooManyWaits {
            limit: u64::try_from(board_core::limits::MAX_ACTIVE_WAITS_PER_ITEM).map_err(invalid)?,
        }));
    }
    if refused(m, Some(&snapshot), &t.card)? {
        return Err(invalid(REFUSED));
    }
    if let Some(questions) = snapshot.questions.as_deref() {
        check_contexts(&mut m.c, t.card.board_id, questions)?;
    }
    precondition(&t.card, pre)?;
    let agent = active(m, snapshot.agent.id)?;
    join(m, t.card.board_id, agent.id, true)?;
    let to_snap = WaitingSnapshot {
        agent: agent.clone(),
        question: snapshot.question.clone(),
        wait_id: Some(wait_id),
        questions: snapshot.questions.clone(),
        asker: snapshot.asker.clone(),
    };
    if let Some(row) = &stored_row {
        reactivate_row(&mut m.c, row, t.card.board_id, agent, m.ctx.now)?;
    } else {
        let new_row = WaitRow {
            wait_id,
            item_id: id,
            board_id: t.card.board_id,
            agent_id: agent.id,
            asker_id,
            state: "active".to_owned(),
            question: snapshot.question,
            since: m.ctx.now,
            ended_at: None,
            ended_comment: None,
            target_expired: false,
            data: StoredWaitData {
                agent,
                asker: snapshot.asker.map(|a| *a),
                questions: snapshot.questions.map(Vec::from),
                clear_kind: None,
                clear_reason: None,
            },
        };
        insert_active(&mut m.c, &new_row)?;
    }
    sync_projection(&mut m.c, &mut t)?;
    save(m, &mut t)?;
    #[rustfmt::skip]
    let change = ItemChange::WaitingOn {
        from: None, to: Some(to_snap), comment: None, answers: None, reactivated: true,
        target_expired: false, clear_kind: None, forced: false, reason: None,
    };
    emit(m, t.card.board_id, id, wait_event(&t.card, change))?;
    Ok(t.card)
}

/// Stores one structured answer comment and ends its wait on a task or project.
/// A cleared wait that is not withdrawn or answered can be answered too.
pub(in crate::store) fn answer_wait(
    m: &mut Mutation<'_, '_>,
    (id, answer, pre): (ItemId, AnswerWait, Precondition),
) -> Result<WaitAnswered> {
    let expected = answer
        .wait
        .ok_or_else(|| invalid("wait is required: pass the wait_id from the item card"))?;
    let t = item(m, id)?;
    let member_id = hosted(m);
    let hosted_board = member_id.map(|_| t.card.board_id);
    let no_group = || invalid("this wait does not have a structured question group");

    let (stored_row, fallback_snapshot) = match get_by_id(&mut m.c, id, expected)? {
        Some(row) if row.is_active() => (Some(row), None),
        Some(row)
            if row.is_late_answerable()
                && t.card.duplicate_of.is_none()
                && hosted_board.is_none_or(|b| row.board_id == b) =>
        {
            (Some(row), None)
        }
        Some(_) => return Err(gone()),
        None => match ended(&mut m.c, id, member_id)? {
            Some(e)
                if e.wait_id == expected
                    && !e.answered
                    && t.card.duplicate_of.is_none()
                    && hosted_board.is_none_or(|b| e.origin == Some(b)) =>
            {
                (None, Some(e.snapshot))
            }
            _ => return Err(gone()),
        },
    };
    let wait = stored_row
        .as_ref()
        .map(WaitRow::to_snapshot)
        .or(fallback_snapshot)
        .ok_or_else(gone)?;
    let questions = wait.questions.as_deref().ok_or_else(no_group)?.to_vec();
    let author = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    if wait.agent.id != author {
        return Err(StoreError::Forbidden(ForbiddenReason::WaitTargetOnly));
    }
    if refused(m, Some(&wait), &t.card)? {
        return Err(invalid(REFUSED));
    }
    precondition(&t.card, pre)?;
    let resolved = board_core::resolve_wait_answers(&questions, answer.answers)?;
    let body = CommentBody::parse(&board_core::render_wait_answers(&questions, &resolved)?)?;
    let structured = StructuredWaitAnswers {
        wait_id: expected,
        answers: resolved.clone(),
    };
    let ending = Ending {
        row: stored_row,
        from: Some(wait),
        answers: Some(resolved.into_boxed_slice()),
        state: "answered",
        clear_kind: WaitClearKind::Answered,
    };
    let (added, item) = post(m, t, body, Some(structured), Some(ending))?;
    Ok(WaitAnswered {
        item,
        comment: added.comment,
        comment_count: added.comment_count,
    })
}

/// Writes one `target_expired` event for each active wait on an expired
/// agent in start order. The card must match the item, board, projected
/// wait fields and selected wait ID and target. Each wait has a separate
/// savepoint. Item versions and `updated_at` do not change.
/// Returns skip counts `[refused, unreadable, emit_failed]`.
pub(in crate::store) fn mark_expired_waits(
    m: &mut Mutation<'_, '_>,
    agent: board_core::AgentId,
) -> Result<[u64; 3]> {
    let mut skips = [0; 3];
    let rows = m.c.rows(
        "SELECT wait_id,item_id FROM @.item_waits WHERE agent_id=$1 AND state='active' \
         ORDER BY since,item_id,wait_id",
        &[&agent.to_string()],
    )?;
    for row in rows {
        let Ok(wait_id) = col::<&str>(&row, 0).and_then(|s| s.parse::<WaitId>().map_err(invalid))
        else {
            skips[1] += 1;
            continue;
        };
        let Ok(item_id) = col::<&str>(&row, 1).and_then(|s| s.parse::<ItemId>().map_err(invalid))
        else {
            skips[1] += 1;
            continue;
        };
        let Some(wait_row) = get_by_id(&mut m.c, item_id, wait_id)
            .ok()
            .flatten()
            .filter(|w| w.is_active() && w.agent_id == agent)
        else {
            skips[1] += 1;
            continue;
        };
        let Ok(stored) = m.c.row(
            "SELECT i.card,i.data,i.board_id,i.waiting_on,i.waiting_by,i.waiting_question,\
                    i.waiting_since,b.slug \
             FROM @.items i JOIN @.boards b ON b.id=i.board_id WHERE i.id=$1",
            &[&item_id.to_string()],
        ) else {
            skips[1] += 1;
            continue;
        };
        let Ok(mut card) = col::<&str>(&stored, 0).and_then(decode::<ItemCard>) else {
            skips[1] += 1;
            continue;
        };
        let Ok(board_col) = col::<&str>(&stored, 2) else {
            skips[1] += 1;
            continue;
        };
        let Ok(on_col) = col::<Option<&str>>(&stored, 3) else {
            skips[1] += 1;
            continue;
        };
        let Ok(by_col) = col::<Option<&str>>(&stored, 4) else {
            skips[1] += 1;
            continue;
        };
        let Ok(q_col) = col::<Option<&str>>(&stored, 5) else {
            skips[1] += 1;
            continue;
        };
        let Ok(since_col) = col::<Option<i64>>(&stored, 6) else {
            skips[1] += 1;
            continue;
        };
        let Ok(slug) = col::<&str>(&stored, 7) else {
            skips[1] += 1;
            continue;
        };
        let card_matches_single = card
            .waiting_on
            .as_ref()
            .map(|a| a.id.to_string())
            .as_deref()
            == on_col
            && card
                .waiting_by
                .as_ref()
                .map(|a| a.id.to_string())
                .as_deref()
                == by_col
            && card.waiting_question.as_deref() == q_col
            && card.waiting_since.map(|t| t.0) == since_col;
        let wait_on_card = card
            .waits
            .iter()
            .any(|w| w.wait_id == wait_id && w.agent.id == agent);
        if card.id != item_id
            || card.board_id != wait_row.board_id
            || card.board_id.to_string() != board_col
            || !card_matches_single
            || !wait_on_card
        {
            skips[1] += 1;
            continue;
        }
        let snapshot = wait_row.to_snapshot();
        if refused_value(&snapshot)
            || refused_value(&card)
            || refused_text(slug)
            || refused_text(m.ctx.actor.name())
        {
            skips[0] += 1;
            continue;
        }
        for entry in &mut card.waits {
            if entry.wait_id == wait_id {
                entry.target_expired = true;
            }
        }
        let Ok(encoded_card) = encode(&card) else {
            skips[2] += 1;
            continue;
        };
        let encoded_detail = col::<&str>(&stored, 1)
            .ok()
            .and_then(|raw| decode::<ItemDetail>(raw).ok())
            .and_then(|mut detail| {
                detail.card.waits.clone_from(&card.waits);
                encode(&detail).ok()
            });
        #[rustfmt::skip]
        let change = ItemChange::WaitingOn {
            from: Some(snapshot.clone()), to: Some(snapshot), comment: None, answers: None,
            reactivated: false, target_expired: true, clear_kind: None, forced: false, reason: None,
        };
        m.c.exec("SAVEPOINT expiry_marker", &[])?;
        let marked = (|| -> Result<()> {
            m.c.exec(
                "UPDATE @.item_waits SET target_expired=1 WHERE wait_id=$1 AND state='active'",
                &[&wait_id.to_string()],
            )?;
            if let Some(encoded_detail) = &encoded_detail {
                m.c.exec(
                    "UPDATE @.items SET card=$1,data=$2 WHERE id=$3",
                    &[&encoded_card, encoded_detail, &item_id.to_string()],
                )?;
            } else {
                m.c.exec(
                    "UPDATE @.items SET card=$1 WHERE id=$2",
                    &[&encoded_card, &item_id.to_string()],
                )?;
            }
            emit(m, card.board_id, card.id, wait_event(&card, change))
        })();
        if marked.is_err() {
            skips[2] += 1;
            m.c.exec("ROLLBACK TO SAVEPOINT expiry_marker", &[])?;
        }
        m.c.exec("RELEASE SAVEPOINT expiry_marker", &[])?;
    }
    Ok(skips)
}
