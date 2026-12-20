use std::collections::HashSet;

use board_core::{
    Agent, AgentId, AgentLookup, AgentRef, Board, BoardId, BoardMember, BoardRef, BoardRole,
    BoardWatch, BoardWatchLevel, ConflictReason, DeliveryReach, EventBody, Page, PageRequest,
    StoreId, Timestamp,
};
use board_store::{DeliveryReader, MemberListQuery, StoreError};
use postgres::Row;

use super::{Conn, Mutation, Result, member, page, require_admin, resolve_agent_id, token};
use crate::store::{
    db::{col, decode, enum_text, head, invalid},
    hosted,
};

const MEMBER_ROWS: &str = "FROM @.board_members m JOIN @.agents a ON a.id=m.agent_id";
const ACTIVE: &str = "a.state='active' AND (a.expires_at IS NULL OR a.expires_at>$2)";
const SHARES_BOARD: &str = "EXISTS(SELECT 1 FROM @.board_members theirs JOIN @.board_members mine \
    ON mine.board_id=theirs.board_id";

fn member_row(row: &Row, reader_time: Option<Timestamp>) -> Result<BoardMember> {
    let agent: Agent = decode(col(row, 0)?)?;
    Ok(BoardMember {
        agent: AgentRef::from(&agent),
        delivery: reader_time.map(|now| DeliveryReach::for_agent(&agent, now)),
        parent: agent.parent,
        joined_at: Timestamp(col(row, 1)?),
        role: match col::<&str>(row, 2)? {
            "admin" => BoardRole::Admin,
            "member" => BoardRole::Member,
            _ => BoardRole::Unknown,
        },
    })
}

fn find_member(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    lookup: &AgentLookup,
) -> Result<Option<BoardMember>> {
    let (column, value) = match lookup {
        AgentLookup::Id(id) => ("a.id", id.to_string()),
        AgentLookup::Name(name) => ("lower(a.name)", name.as_str().to_ascii_lowercase()),
    };
    c.opt(
        &format!(
            "SELECT a.data,m.joined_at,m.role {MEMBER_ROWS} WHERE m.board_id=$1 AND {column}=$2"
        ),
        &[&board.to_string(), &value],
    )?
    .map(|row| member_row(&row, None))
    .transpose()
}

pub(in crate::store) fn list_members(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    board: BoardId,
    request: &PageRequest,
    reader: Option<AgentId>,
) -> Result<Page<BoardMember>> {
    check_board(c, board, reader)?;
    let after: String = token(request)?.unwrap_or_default();
    let members = c.rows(
        &format!("SELECT a.data,m.joined_at,m.role {MEMBER_ROWS} WHERE m.board_id=$1 AND a.id>$2 ORDER BY a.id LIMIT $3"),
        &[&board.to_string(), &after, &i64::from(request.limit + 1)],
    )?.iter().map(|row| member_row(row, None)).collect::<Result<Vec<_>>>()?;
    page(members, request, head(c, store)?, |member| {
        member.agent.id.to_string()
    })
}

pub(super) fn presence_ids(recent: &[AgentId], connected: &[AgentId]) -> Vec<String> {
    recent
        .iter()
        .chain(connected)
        .map(ToString::to_string)
        .collect()
}

/// Presence ranks are also the sort keys used by the member page token.
pub(super) const PRESENCE_STATES: [&str; 4] = ["active", "inactive", "disabled", "expired"];

pub(super) fn presence_rank(at: &str, active: &str) -> String {
    format!(
        "CASE WHEN a.expires_at<={at} THEN 3 WHEN a.state='disabled' THEN 2 \
        WHEN a.id=ANY({active}) THEN 0 ELSE 1 END"
    )
}

pub(in crate::store) fn list_members_with_presence(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    query: &MemberListQuery,
    reader: Option<AgentId>,
) -> Result<Page<BoardMember>> {
    check_board(c, query.board, reader)?;
    let (rank, name) = match token::<(String, String)>(&query.page)? {
        Some((state, name)) => {
            let rank = PRESENCE_STATES
                .iter()
                .position(|known| *known == state)
                .ok_or_else(|| invalid("page token has an unknown presence state"))?;
            (i32::try_from(rank).map_err(invalid)?, name)
        }
        None => (-1, String::new()),
    };
    let active = presence_ids(&query.recent_agents, &query.connected_agents);
    let delivery_reader = match query.delivery_reader {
        DeliveryReader::SharedWith(reader) => Some(reader.to_string()),
        _ => None,
    };
    let presence_rank = presence_rank("$1", "$2");
    let rows = c.rows(
        &format!(
            "WITH members AS (SELECT a.data,m.joined_at,m.role,a.name,m.agent_id, \
         {presence_rank} AS rank {MEMBER_ROWS} WHERE m.board_id=$3) \
         SELECT data,joined_at,role,rank,name,($7 OR ($8::text IS NOT NULL AND (agent_id=$8 OR \
         EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$3 AND agent_id=$8) OR \
         {SHARES_BOARD} AND mine.agent_id=$8 WHERE theirs.agent_id=members.agent_id)))) \
         FROM members WHERE rank>$4 OR (rank=$4 AND lower(name)>lower($5)) \
         ORDER BY rank,lower(name) LIMIT $6"
        ),
        &[
            &query.now.0,
            &active,
            &query.board.to_string(),
            &rank,
            &name,
            &i64::from(query.page.limit + 1),
            &(query.delivery_reader == DeliveryReader::All),
            &delivery_reader,
        ],
    )?;
    let entries = rows
        .iter()
        .map(|row| {
            let rank = usize::try_from(col::<i32>(row, 3)?).map_err(invalid)?;
            let state = PRESENCE_STATES
                .get(rank)
                .ok_or_else(|| invalid("unknown member presence rank"))?;
            let member = member_row(row, col::<bool>(row, 5)?.then_some(query.now))?;
            Ok((member, *state, col::<String>(row, 4)?))
        })
        .collect::<Result<Vec<_>>>()?;
    let Page {
        items,
        next,
        cursor,
    } = page(entries, &query.page, head(c, store)?, |(_, state, name)| {
        (*state, name.clone())
    })?;
    Ok(Page {
        items: items.into_iter().map(|(member, _, _)| member).collect(),
        next,
        cursor,
    })
}

pub(in crate::store) fn agents_sharing_a_board(
    c: &mut Conn<'_, '_>,
    caller: AgentId,
    targets: &[String],
) -> Result<HashSet<AgentId>> {
    c.rows(
        &format!(
            "SELECT target FROM unnest($1::text[]) AS target WHERE {SHARES_BOARD} \
         AND mine.agent_id=$2 WHERE theirs.agent_id=target)"
        ),
        &[&targets, &caller.to_string()],
    )?
    .iter()
    .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
    .collect()
}

fn check_board(c: &mut Conn<'_, '_>, board: BoardId, reader: Option<AgentId>) -> Result<()> {
    if let Some(reader) = reader {
        hosted::board(c, &BoardRef::Id(board), reader)?;
    } else {
        let _: Board = c.data("boards", board, "board")?;
    }
    Ok(())
}

pub(super) fn guard_departure(m: &mut Mutation<'_, '_>, board: BoardId, id: AgentId) -> Result<()> {
    if let Some(member) = find_member(&mut m.c, board, &AgentLookup::Id(id))? {
        guard_last_admin(m, board, &member)?;
    }
    Ok(())
}

/// Refuses to remove or demote the last admin of `board`. An expired admin
/// that the sweep has not disabled still holds the role: the sweep finds the
/// board through it and hands the role to an active member.
fn guard_last_admin(m: &mut Mutation<'_, '_>, board: BoardId, member: &BoardMember) -> Result<()> {
    if member.role == BoardRole::Admin && m.c.flag(
        &format!("SELECT EXISTS(SELECT 1 {MEMBER_ROWS} WHERE m.board_id=$1 AND a.id=$3 AND a.state='active') \
         AND NOT EXISTS(SELECT 1 {MEMBER_ROWS} WHERE m.board_id=$1 AND a.id<>$3 AND m.role='admin' AND {ACTIVE})"),
        &[&board.to_string(), &m.now_at_write.0, &member.agent.id.to_string()],
    )? {
        return Err(StoreError::Conflict(ConflictReason::LastAdmin { board }));
    }
    Ok(())
}

fn change_role(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    mut member: BoardMember,
    role: BoardRole,
    auto: bool,
) -> Result<BoardMember> {
    let previous_role = member.role;
    if role != previous_role {
        guard_last_admin(m, board, &member)?;
        m.c.exec(
            "UPDATE @.board_members SET role=$3 WHERE board_id=$1 AND agent_id=$2",
            &[
                &board.to_string(),
                &member.agent.id.to_string(),
                &enum_text(&role)?,
            ],
        )?;
        member.role = role;
        m.emit(
            Some(board),
            EventBody::MemberRoleChanged {
                board_id: board,
                agent: member.agent.clone(),
                role,
                previous_role,
                auto,
            },
        )?;
    }
    Ok(member)
}

pub(in crate::store) fn add_member(
    m: &mut Mutation<'_, '_>,
    (board, lookup, role): (BoardId, AgentLookup, Option<BoardRole>),
) -> Result<BoardMember> {
    require_admin(m, board)?;
    if role == Some(BoardRole::Unknown) {
        return Err(invalid("unknown board role"));
    }
    let id = resolve_agent_id(&mut m.c, &lookup)?;
    if let Some(member) = find_member(&mut m.c, board, &AgentLookup::Id(id))? {
        let role = role.unwrap_or(member.role);
        return change_role(m, board, member, role, false);
    }
    let agent: Agent = m.c.data("agents", id, "agent")?;
    if !super::agents::is_active(&agent, m.now_at_write) {
        return Err(invalid("only active agents can be added"));
    }
    super::check_member_limit(&mut m.c, board)?;
    let role = role.unwrap_or(BoardRole::Member);
    m.c.exec(
        "INSERT INTO @.board_members(board_id,agent_id,joined_at,role) VALUES($1,$2,$3,$4)",
        &[
            &board.to_string(),
            &id.to_string(),
            &m.ctx.now.0,
            &enum_text(&role)?,
        ],
    )?;
    let member = BoardMember {
        agent: AgentRef::from(&agent),
        delivery: None,
        parent: agent.parent,
        joined_at: m.ctx.now,
        role,
    };
    m.emit(
        Some(board),
        EventBody::MemberJoined {
            board_id: board,
            agent: member.agent.clone(),
            auto: false,
            admin: true,
            role: Some(role),
        },
    )?;
    Ok(member)
}

pub(in crate::store) fn set_member_role(
    m: &mut Mutation<'_, '_>,
    (board, lookup, role): (BoardId, AgentLookup, BoardRole),
) -> Result<BoardMember> {
    require_admin(m, board)?;
    if role == BoardRole::Unknown {
        return Err(invalid("unknown board role"));
    }
    let member =
        find_member(&mut m.c, board, &lookup)?.ok_or(StoreError::NotFound { what: "member" })?;
    change_role(m, board, member, role, false)
}

pub(in crate::store) fn remove_member(
    m: &mut Mutation<'_, '_>,
    (board, lookup, release): (BoardId, AgentLookup, bool),
) -> Result<()> {
    require_admin(m, board)?;
    let id = resolve_agent_id(&mut m.c, &lookup)?;
    if let Some(member) = find_member(&mut m.c, board, &AgentLookup::Id(id))? {
        guard_last_admin(m, board, &member)?;
        remove_membership(m, board, member.agent, true, release)?;
        if release {
            let reason = board_core::HandOffReason::MemberRemoved;
            super::items::release_owned_items(m, (id, Some(board)), reason, None)?;
        }
    }
    Ok(())
}

pub(super) fn remove_membership(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    agent: AgentRef,
    admin: bool,
    released: bool,
) -> Result<()> {
    if m.c.exec(
        "DELETE FROM @.board_members WHERE board_id=$1 AND agent_id=$2",
        &[&board.to_string(), &agent.id.to_string()],
    )? > 0
    {
        m.emit(
            Some(board),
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

pub(in crate::store) fn board_memberships(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    boards: &[BoardId],
) -> Result<HashSet<BoardId>> {
    let agent = agent.to_string();
    if boards.is_empty() {
        c.rows(
            "SELECT board_id FROM @.board_members WHERE agent_id=$1",
            &[&agent],
        )?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect()
    } else {
        let ids: Vec<String> = boards.iter().map(ToString::to_string).collect();
        c.rows(
            "SELECT board_id FROM @.board_members WHERE agent_id=$1 AND board_id=ANY($2::text[])",
            &[&agent, &ids],
        )?
        .iter()
        .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
        .collect()
    }
}

pub(super) fn agent_boards(
    c: &mut Conn<'_, '_>,
    id: AgentId,
    admins_only: bool,
) -> Result<Vec<BoardId>> {
    c.rows(
        "SELECT board_id FROM @.board_members WHERE agent_id=$1 AND (NOT $2 OR role='admin') ORDER BY board_id",
        &[&id.to_string(), &admins_only],
    )?.iter().map(|row| col::<&str>(row, 0)?.parse().map_err(invalid)).collect()
}

pub(super) fn promote_admins(m: &mut Mutation<'_, '_>, id: AgentId) -> Result<()> {
    let now_at_write = m.now_at_write;
    for board in agent_boards(&mut m.c, id, true)? {
        let successor = m.c.opt(
            &format!("SELECT a.data,m.joined_at,m.role {MEMBER_ROWS} WHERE m.board_id=$1 AND {ACTIVE} \
             AND NOT EXISTS(SELECT 1 {MEMBER_ROWS} WHERE m.board_id=$1 AND m.role='admin' AND {ACTIVE}) \
             ORDER BY m.joined_at,m.agent_id LIMIT 1"),
            &[&board.to_string(), &now_at_write.0],
        )?;
        if let Some(row) = successor {
            change_role(m, board, member_row(&row, None)?, BoardRole::Admin, true)?;
        }
    }
    Ok(())
}

pub(in crate::store) fn watch_board(
    m: &mut Mutation<'_, '_>,
    (board, level): (BoardId, BoardWatchLevel),
) -> Result<BoardWatch> {
    member(m, board)?;
    if level == BoardWatchLevel::Unknown {
        return Err(invalid("board watch level must be new, all or none"));
    }
    let agent = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    if m.c.exec(
        "INSERT INTO @.board_watches AS w(board_id,agent_id,level) VALUES($1,$2,$3) \
         ON CONFLICT(board_id,agent_id) DO UPDATE SET level=excluded.level WHERE w.level<>excluded.level",
        &[&board.to_string(), &agent.id.to_string(), &level.as_str()],
    )? > 0 {
        m.emit(Some(board), EventBody::BoardWatchChanged { board_id: board, agent, level: Some(level) })?;
    }
    let row: Board = m.c.data("boards", board, "board")?;
    Ok(BoardWatch {
        board_id: board,
        board_slug: row.slug,
        level,
    })
}

pub(in crate::store) fn unwatch_board(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<()> {
    member(m, board)?;
    let agent = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    if m.c.exec(
        "DELETE FROM @.board_watches WHERE board_id=$1 AND agent_id=$2",
        &[&board.to_string(), &agent.id.to_string()],
    )? > 0
    {
        m.emit(
            Some(board),
            EventBody::BoardWatchChanged {
                board_id: board,
                agent,
                level: None,
            },
        )?;
    }
    Ok(())
}

pub(in crate::store) fn list_board_watches(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    agent: AgentId,
    request: &PageRequest,
) -> Result<Page<BoardWatch>> {
    let after: String = token(request)?.unwrap_or_default();
    let watches = c
        .rows(
            "SELECT b.id,b.slug,w.level FROM @.board_watches w JOIN @.boards b ON b.id=w.board_id \
         WHERE w.agent_id=$1 AND b.slug>$2 ORDER BY b.slug LIMIT $3",
            &[&agent.to_string(), &after, &i64::from(request.limit + 1)],
        )?
        .iter()
        .map(|row| {
            Ok(BoardWatch {
                board_id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
                board_slug: board_core::BoardSlug::parse(col(row, 1)?).map_err(invalid)?,
                level: BoardWatchLevel::parse(col(row, 2)?).map_err(invalid)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    page(watches, request, head(c, store)?, |watch| {
        watch.board_slug.to_string()
    })
}
