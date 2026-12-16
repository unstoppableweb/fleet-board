//! Multi-wait persistence, projection sync, and migration backfill for SQLite.

use board_core::{
    AgentId, AgentRef, BoardId, CommentId, ItemCard, ItemDetail, ItemId, Timestamp, WaitCardEntry,
    WaitClearKind, WaitId, WaitQuestion, WaitState, WaitView, WaitingSnapshot,
    wait_question_preview,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, db};

const SELECT_COLS: &str = "wait_id,item_id,board_id,agent_id,asker_id,state,question,since,ended_at,ended_comment,target_expired,data,ended_by";

/// JSON payload stored in `item_waits.data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredWaitData {
    pub(crate) agent: AgentRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) asker: Option<AgentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) questions: Option<Vec<WaitQuestion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) clear_kind: Option<WaitClearKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) clear_reason: Option<String>,
}

/// Decoded row from `item_waits`.
#[derive(Debug, Clone)]
pub(crate) struct WaitRow {
    pub(crate) wait_id: WaitId,
    pub(crate) item_id: ItemId,
    pub(crate) board_id: BoardId,
    pub(crate) agent_id: AgentId,
    pub(crate) asker_id: Option<AgentId>,
    pub(crate) state: String,
    pub(crate) question: String,
    pub(crate) since: Timestamp,
    pub(crate) ended_at: Option<Timestamp>,
    pub(crate) ended_by: Option<AgentId>,
    pub(crate) ended_comment: Option<CommentId>,
    pub(crate) target_expired: bool,
    pub(crate) data: StoredWaitData,
}

impl WaitRow {
    pub(crate) fn is_active(&self) -> bool {
        self.state == "active"
    }

    pub(crate) fn is_late_answerable(&self) -> bool {
        self.effective_clear_kind()
            .is_some_and(WaitClearKind::allows_late_answer)
    }

    pub(crate) fn wire_state(&self) -> WaitState {
        match self.state.as_str() {
            "active" => WaitState::Active,
            "answered" => WaitState::Answered,
            _ => WaitState::Cleared,
        }
    }

    pub(crate) fn effective_clear_kind(&self) -> Option<WaitClearKind> {
        let kind = self.data.clear_kind.or_else(|| match self.state.as_str() {
            "answered" => Some(WaitClearKind::Answered),
            "cleared" if self.ended_comment.is_some() => Some(WaitClearKind::Commented),
            "cleared" => Some(WaitClearKind::Cleared),
            "withdrawn" => Some(WaitClearKind::Withdrawn),
            "forced" => Some(WaitClearKind::Forced),
            "replaced" => Some(WaitClearKind::Replaced),
            _ => None,
        });
        if kind == Some(WaitClearKind::Cleared) {
            board_store::wait_clear_actor(self.ended_by, self.agent_id, self.asker_id).or(kind)
        } else {
            kind
        }
    }

    pub(crate) fn to_snapshot(&self) -> WaitingSnapshot {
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

    pub(crate) fn to_card_entry(&self) -> WaitCardEntry {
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

    pub(crate) fn to_view(&self) -> WaitView {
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

fn read_row(row: &Row<'_>) -> rusqlite::Result<Result<WaitRow>> {
    let wait_id: String = row.get(0)?;
    let item_id: String = row.get(1)?;
    let board_id: String = row.get(2)?;
    let agent_id: String = row.get(3)?;
    let asker_id: Option<String> = row.get(4)?;
    let state: String = row.get(5)?;
    let question: String = row.get(6)?;
    let since: i64 = row.get(7)?;
    let ended_at: Option<i64> = row.get(8)?;
    let ended_comment: Option<String> = row.get(9)?;
    let target_expired: i64 = row.get(10)?;
    let data: String = row.get(11)?;
    let ended_by: Option<String> = row.get(12)?;
    Ok((|| {
        Ok(WaitRow {
            wait_id: wait_id.parse().map_err(db::invalid)?,
            item_id: item_id.parse().map_err(db::invalid)?,
            board_id: board_id.parse().map_err(db::invalid)?,
            agent_id: agent_id.parse().map_err(db::invalid)?,
            asker_id: asker_id
                .map(|v| v.parse())
                .transpose()
                .map_err(db::invalid)?,
            state,
            question,
            since: Timestamp(since),
            ended_at: ended_at.map(Timestamp),
            ended_by: ended_by
                .map(|value| value.parse())
                .transpose()
                .map_err(db::invalid)?,
            ended_comment: ended_comment
                .map(|v| v.parse())
                .transpose()
                .map_err(db::invalid)?,
            target_expired: target_expired != 0,
            data: db::decode(&data)?,
        })
    })())
}

/// All active waits on `item_id`, ordered oldest first (`since ASC, wait_id ASC`).
pub(crate) fn active_for_item(conn: &Connection, item_id: ItemId) -> Result<Vec<WaitRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM item_waits INDEXED BY item_waits_active_item \
         WHERE item_id=?1 AND state='active' ORDER BY since,wait_id"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
    let rows = stmt
        .query_map([item_id.to_string()], read_row)
        .map_err(db::error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db::error)?;
    rows.into_iter().collect()
}

/// Full active wait views for `ItemDetail.active_waits`, ordered oldest first.
pub(crate) fn active_wait_views(conn: &Connection, item_id: ItemId) -> Result<Vec<WaitView>> {
    Ok(active_for_item(conn, item_id)?
        .iter()
        .map(WaitRow::to_view)
        .collect())
}

/// Looks up one wait row on `item_id` by exact `wait_id` (any state).
pub(crate) fn get_by_id(
    conn: &Connection,
    item_id: ItemId,
    wait_id: WaitId,
) -> Result<Option<WaitRow>> {
    let sql = format!("SELECT {SELECT_COLS} FROM item_waits WHERE wait_id=?1 AND item_id=?2");
    conn.prepare_cached(&sql)
        .map_err(db::error)?
        .query_row(params![wait_id.to_string(), item_id.to_string()], read_row)
        .optional()
        .map_err(db::error)?
        .transpose()
}

pub(crate) fn active_for_key(
    conn: &Connection,
    item_id: ItemId,
    agent_id: AgentId,
) -> Result<Option<WaitRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM item_waits \
         WHERE item_id=?1 AND agent_id=?2 AND state='active'"
    );
    conn.prepare_cached(&sql)
        .map_err(db::error)?
        .query_row(params![item_id.to_string(), agent_id.to_string()], read_row)
        .optional()
        .map_err(db::error)?
        .transpose()
}

pub(crate) const BOARD_ENDED_SOURCE: &str = "FROM item_waits INDEXED BY item_waits_board_ended \
    WHERE item_id=? AND state!='active' AND board_id=?";

/// Latest ended wait on `item_id`, optionally filtered by `agent`, `asker`, and `board`.
pub(crate) fn latest_ended(
    conn: &Connection,
    item_id: ItemId,
    agent: Option<AgentId>,
    asker: Option<AgentId>,
    board: Option<BoardId>,
) -> Result<Option<WaitRow>> {
    let mut values: Vec<rusqlite::types::Value> = vec![item_id.to_string().into()];
    let source = if let Some(board) = board {
        values.push(board.to_string().into());
        BOARD_ENDED_SOURCE
    } else {
        "FROM item_waits INDEXED BY item_waits_item_ended WHERE item_id=? AND state!='active'"
    };
    let mut sql = format!("SELECT {SELECT_COLS} {source}");
    if let Some(agent) = agent {
        sql.push_str(" AND agent_id=?");
        values.push(agent.to_string().into());
    }
    if let Some(asker) = asker {
        sql.push_str(" AND asker_id=?");
        values.push(asker.to_string().into());
    }
    sql.push_str(" ORDER BY ended_seq DESC,wait_id DESC LIMIT 1");
    conn.prepare(&sql)
        .map_err(db::error)?
        .query_row(rusqlite::params_from_iter(values), read_row)
        .optional()
        .map_err(db::error)?
        .transpose()
}

/// Inserts a new active row into `item_waits`.
pub(crate) fn insert_active(conn: &Connection, row: &WaitRow, item_number: u64) -> Result<()> {
    conn.execute(
        "INSERT INTO item_waits(wait_id,item_id,board_id,item_number,agent_id,asker_id,state,question,since,ended_at,ended_seq,ended_by,ended_comment,target_expired,data) \
         VALUES(?1,?2,?3,?4,?5,?6,'active',?7,?8,NULL,NULL,NULL,NULL,?9,?10)",
        params![
            row.wait_id.to_string(),
            row.item_id.to_string(),
            row.board_id.to_string(),
            db::integer(item_number)?,
            row.agent_id.to_string(),
            row.asker_id.map(|id| id.to_string()),
            row.question.as_str(),
            row.since.0,
            i64::from(row.target_expired),
            db::encode(&row.data)?,
        ],
    )
    .map_err(db::error)?;
    Ok(())
}

pub(crate) const MARK_ENDED_SQL: &str = "UPDATE item_waits SET state=?2,ended_at=?3,\
    ended_seq=COALESCE((SELECT MAX(ended_seq) FROM item_waits WHERE item_id=?7 AND state!='active'),0)+1,\
    ended_by=?4,ended_comment=?5,data=?6 WHERE wait_id=?1";

/// Marks an existing wait row ended.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to item_waits columns"
)]
pub(crate) fn mark_ended(
    conn: &Connection,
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
    conn.execute(
        MARK_ENDED_SQL,
        params![
            row.wait_id.to_string(),
            state,
            ended_at.0,
            ended_by.map(|id| id.to_string()),
            ended_comment.map(|id| id.to_string()),
            db::encode(&data)?,
            row.item_id.to_string(),
        ],
    )
    .map_err(db::error)?;
    Ok(())
}

/// Restores an ended `item_waits` row back to `active` with the same `wait_id`.
pub(crate) fn reactivate_row(
    conn: &Connection,
    row: &WaitRow,
    card: &ItemCard,
    agent: AgentRef,
    since: Timestamp,
) -> Result<()> {
    let mut data = row.data.clone();
    data.agent = agent;
    data.clear_kind = None;
    data.clear_reason = None;
    conn.execute(
        "UPDATE item_waits SET state='active',board_id=?2,item_number=?3,since=?4,ended_at=NULL,ended_seq=NULL,ended_by=NULL,ended_comment=NULL,target_expired=0,data=?5 WHERE wait_id=?1",
        params![row.wait_id.to_string(), card.board_id.to_string(), db::integer(card.number)?, since.0, db::encode(&data)?],
    )
    .map_err(db::error)?;
    Ok(())
}

/// Syncs `item.card` (single-wait fields + `waits`) and `item.active_waits` from `item_waits`.
pub(crate) fn sync_projection(conn: &Connection, item: &mut ItemDetail) -> Result<()> {
    let active = active_for_item(conn, item.card.id)?;
    project_card(&mut item.card, &active);
    item.active_waits = active.iter().map(WaitRow::to_view).collect();
    Ok(())
}

fn project_card(card: &mut ItemCard, active: &[WaitRow]) {
    card.waits = active.iter().map(WaitRow::to_card_entry).collect();
    if let Some(oldest) = active.first() {
        card.waiting_on = Some(oldest.data.agent.clone());
        card.waiting_by.clone_from(&oldest.data.asker);
        card.waiting_question = Some(oldest.question.clone());
        card.waiting_questions.clone_from(&oldest.data.questions);
        card.wait_id = Some(oldest.wait_id);
        card.waiting_since = Some(oldest.since);
    } else {
        card.waiting_on = None;
        card.waiting_by = None;
        card.waiting_question = None;
        card.waiting_questions = None;
        card.wait_id = None;
        card.waiting_since = None;
    }
}

fn agent_ref_by_id(conn: &Connection, id: &str) -> Result<Option<AgentRef>> {
    let raw: Option<String> = conn
        .query_row("SELECT data FROM agents WHERE id=?", [id], |r| r.get(0))
        .optional()
        .map_err(db::error)?;
    raw.map(|json| Ok(AgentRef::from(&db::decode::<board_core::Agent>(&json)?)))
        .transpose()
}

fn decode_wait_item<T: serde::de::DeserializeOwned>(
    value: rusqlite::Result<String>,
    item_id: ItemId,
    column: &str,
) -> Result<T> {
    let invalid = || {
        board_store::StoreError::Internal(format!(
            "cannot decode items.{column} for item {item_id} during wait migration"
        ))
    };
    let text = value.map_err(|_| invalid())?;
    db::decode(&text).map_err(|_| invalid())
}

/// Backfills `item_waits` and `card.waits` from active single-wait columns on
/// `items` without changing `version`, `events`, or `store_id`.
pub(crate) fn backfill_item_waits(conn: &Connection) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "SELECT id,board_id,waiting_on,waiting_by,waiting_question,waiting_since,card,data \
             FROM items WHERE id>?1 AND waiting_on IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM item_waits w WHERE w.item_id=items.id) ORDER BY id LIMIT 1",
        )
        .map_err(db::error)?;
    let mut marker = conn
        .prepare(
            "SELECT COALESCE(json_extract(c.value,'$.target_expired')=1 \
         AND json_extract(c.value,'$.to.wait_id') IS ?2 \
         AND json_extract(c.value,'$.to.agent.id')=?3 \
         AND json_extract(c.value,'$.to.asker.id') IS ?4 \
         AND json_extract(c.value,'$.to.question')=?5,0) \
         FROM events e CROSS JOIN json_each(e.data,'$.changes') c \
         WHERE e.item_id=?1 AND e.kind IN ('item_updated','item_moved','item_released') \
         AND json_extract(c.value,'$.field')='waiting_on' ORDER BY e.seq DESC LIMIT 1",
        )
        .map_err(db::error)?;
    let mut cursor = String::new();
    while let Some((id_s, board_s, on_s, by_s, q_col, since_col, card_json, data_json)) = stmt
        .query_row([&cursor], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, String>(6),
                row.get::<_, String>(7),
            ))
        })
        .optional()
        .map_err(db::error)?
    {
        let item_id: ItemId = id_s.parse().map_err(db::invalid)?;
        let mut card: ItemCard = decode_wait_item(card_json, item_id, "card")?;
        let mut detail: ItemDetail = decode_wait_item(data_json, item_id, "data")?;
        let agent = match card.waiting_on.clone() {
            Some(a) => a,
            None => match agent_ref_by_id(conn, &on_s)? {
                Some(a) => a,
                None => AgentRef {
                    id: on_s.parse().map_err(db::invalid)?,
                    name: board_core::AgentName::parse("unknown").map_err(db::invalid)?,
                    presence: None,
                },
            },
        };
        let asker = match card.waiting_by.clone() {
            Some(a) => Some(a),
            None => match by_s.as_deref() {
                Some(s) => agent_ref_by_id(conn, s)?,
                None => None,
            },
        };
        let question = card.waiting_question.clone().or(q_col).unwrap_or_default();
        let target_expired = marker
            .query_row(
                params![
                    id_s,
                    card.wait_id.map(|id| id.to_string()),
                    on_s,
                    by_s,
                    question
                ],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map_err(db::error)?
            .unwrap_or(false);
        let row = WaitRow {
            wait_id: card.wait_id.unwrap_or_default(),
            item_id,
            board_id: board_s.parse().map_err(db::invalid)?,
            agent_id: agent.id,
            asker_id: asker.as_ref().map(|a| a.id),
            state: "active".to_owned(),
            question,
            since: card
                .waiting_since
                .or_else(|| since_col.map(Timestamp))
                .unwrap_or(card.updated_at),
            ended_at: None,
            ended_by: None,
            ended_comment: None,
            target_expired,
            data: StoredWaitData {
                agent,
                asker,
                questions: card.waiting_questions.clone(),
                clear_kind: None,
                clear_reason: None,
            },
        };
        insert_active(conn, &row, card.number)?;
        let active = std::slice::from_ref(&row);
        project_card(&mut card, active);
        project_card(&mut detail.card, active);
        detail.active_waits.clear();
        conn.execute(
            "UPDATE items SET card=?1,data=?2 WHERE id=?3",
            params![db::encode(&card)?, db::encode(&detail)?, id_s],
        )
        .map_err(db::error)?;
        cursor = id_s;
    }
    Ok(())
}
