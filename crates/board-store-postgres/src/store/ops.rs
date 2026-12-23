//! PostgreSQL operations for agents, boards and their catalog.

pub(super) mod agents;
pub(super) mod items;
pub(super) mod labels;
pub(super) mod members;
pub(super) mod wiki;

use board_core::{
    Agent, AgentId, AgentLookup, AgentRef, AgentState, Board, BoardChange, BoardId, BoardRef,
    BoardRole, BoardSlug, ConflictReason, EventBody, ItemKind, MovePolicy, NewAgent, Page,
    PageRequest, PageToken, Status, StatusCategory, StatusId, StatusRole, Timestamp, TokenDigest,
    filter::{CatalogBoard, CatalogLabel, CatalogStatus},
    input::{BoardPatch, NewBoard, NewStatus, StatusPatch},
};
use board_store::{AgentListQuery, BoardWithStatuses, CatalogQuery, ScopeCatalog, StoreError};
use postgres::types::ToSql;
use serde::{Serialize, de::DeserializeOwned};

use super::{
    Conn, Mutation, Result,
    db::{
        Params, col, decode, encode, enum_text, error, integer, invalid, slug_guard,
        unique_violation,
    },
};

fn token<T: DeserializeOwned>(page: &PageRequest) -> Result<Option<T>> {
    PageRequest::new(Some(page.limit), page.after.clone()).map_err(invalid)?;
    page.after
        .as_ref()
        .map(|t| serde_json::from_str(&t.0).map_err(invalid))
        .transpose()
}

fn page<T, K: Serialize>(
    mut items: Vec<T>,
    request: &PageRequest,
    cursor: board_core::Cursor,
    key: impl Fn(&T) -> K,
) -> Result<Page<T>> {
    let limit = usize::try_from(request.limit).map_err(invalid)?;
    let more = items.len() > limit;
    items.truncate(limit);
    let next = if more {
        items
            .last()
            .map(|i| encode(&key(i)).map(PageToken))
            .transpose()?
    } else {
        None
    };
    Ok(Page {
        items,
        next,
        cursor,
    })
}

// --- Agents -----------------------------------------------------------------

pub(crate) fn resolve_agent_id(c: &mut Conn<'_, '_>, lookup: &AgentLookup) -> Result<AgentId> {
    let row = match lookup {
        AgentLookup::Id(id) => c.opt("SELECT id FROM @.agents WHERE id=$1", &[&id.to_string()])?,
        AgentLookup::Name(name) => c.opt(
            "SELECT id FROM @.agents WHERE lower(name)=lower($1)",
            &[&name.as_str()],
        )?,
    };
    col::<&str>(&row.ok_or(StoreError::NotFound { what: "agent" })?, 0)?
        .parse()
        .map_err(invalid)
}

pub(crate) fn get_agent(c: &mut Conn<'_, '_>, lookup: &AgentLookup) -> Result<Agent> {
    let id = resolve_agent_id(c, lookup)?;
    c.data("agents", id, "agent")
}

pub(crate) fn register_agent(
    m: &mut Mutation<'_, '_>,
    (new, digest): (NewAgent, TokenDigest),
) -> Result<Agent> {
    let new = new.validate().map_err(invalid)?;
    if !new.delivery_channels.is_empty() && !m.ctx.actor.is_local_admin() {
        return Err(StoreError::Invalid(
            "delivery channels require the local administrator".into(),
        ));
    }
    let parent = new
        .parent
        .as_ref()
        .map(|lookup| agents::resolve_parent(&mut m.c, lookup, m.now_at_write))
        .transpose()?;
    let expires_at = new
        .ttl_secs
        .map(|ttl| agents::expiry(m.ctx.now, ttl))
        .transpose()?;
    let mut agent = Agent {
        id: AgentId::new(),
        parent,
        expires_at,
        name: new.name,
        kind: new.kind,
        display_name: new.display_name,
        harness: new.harness,
        harness_ref: new.harness_ref,
        state: AgentState::Active,
        created_at: m.ctx.now,
        last_seen_at: None,
        delivery_channels: Vec::new(),
        delivery: None,
        delivery_prefs: board_core::DeliveryPrefs::default(),
    };
    // Writers are serialized, so these checks stand until commit. A refused
    // insert would make the server log the row's values, the digest too.
    if m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.agents WHERE token_sha256=$1 OR lower(name)=lower($2))",
        &[&digest.as_bytes().as_slice(), &agent.name.as_str()],
    )? {
        // SQLite refuses a taken name or token digest as `name_taken`.
        return Err(StoreError::Conflict(ConflictReason::NameTaken));
    }
    #[rustfmt::skip]
    let params: Params<'_> = &[
        &agent.id.to_string(), &agent.name.as_str(), &digest.as_bytes().as_slice(),
        &enum_text(&agent.kind)?, &agent.display_name,
        &agent.harness.map(|h| enum_text(&h)).transpose()?,
        &agent.harness_ref.as_ref().map(String::as_bytes), &enum_text(&agent.state)?,
        &agent.created_at.0, &agent.parent.as_ref().map(|parent| parent.id.to_string()),
        &agent.expires_at.map(|at| at.0), &encode(&agent)?,
    ];
    m.c.exec(
        "INSERT INTO @.agents(id,name,token_sha256,kind,display_name,harness,harness_ref,state,\
         created_at,parent,expires_at,data) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        params,
    )?;
    if !new.delivery_channels.is_empty() {
        agent.delivery_channels = super::delivery::replace(m, agent.id, new.delivery_channels)?;
        agents::save_agent(&mut m.c, &agent)?;
    }
    m.emit(
        None,
        EventBody::AgentRegistered {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

pub(crate) fn rotate_agent_token(
    m: &mut Mutation<'_, '_>,
    (id, digest): (AgentId, TokenDigest),
) -> Result<Agent> {
    let agent: Agent = m.c.data("agents", id, "agent")?;
    // As at registration: no refused statement, so no digest in server logs.
    if m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.agents WHERE token_sha256=$1 AND id<>$2)",
        &[&digest.as_bytes().as_slice(), &id.to_string()],
    )? {
        return Err(StoreError::Internal("token digest already in use".into()));
    }
    m.c.exec(
        "UPDATE @.agents SET token_sha256=$1 WHERE id=$2",
        &[&digest.as_bytes().as_slice(), &id.to_string()],
    )?;
    m.revoked_agents.push(id);
    m.emit(
        None,
        EventBody::AgentUpdated {
            agent: agent.clone(),
        },
    )?;
    Ok(agent)
}

pub(crate) fn agent_page(
    c: &mut Conn<'_, '_>,
    store: board_core::StoreId,
    query: &AgentListQuery,
) -> Result<Page<Agent>> {
    let presence = query
        .presence
        .as_ref()
        .map(|states| {
            if states.len() > board_core::limits::MAX_PRESENCE_FILTER_STATES {
                return Err(invalid(format!(
                    "presence accepts at most {} values",
                    board_core::limits::MAX_PRESENCE_FILTER_STATES
                )));
            }
            states
                .iter()
                .map(|state| match state {
                    board_core::PresenceState::Active => Ok(0_i32),
                    board_core::PresenceState::Inactive => Ok(1),
                    board_core::PresenceState::Disabled => Ok(2),
                    board_core::PresenceState::Expired => Ok(3),
                    board_core::PresenceState::Unknown => {
                        Err(invalid("presence contains an unknown state"))
                    }
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let parent = query
        .parent
        .as_ref()
        .map(|lookup| resolve_agent_id(c, lookup).map(|id| id.to_string()))
        .transpose()?;
    let after: String = token(&query.page)?.unwrap_or_default();
    let board = query.board.map(|board| board.to_string());
    let limit = i64::from(query.page.limit + 1);
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&after, &parent, &board, &limit];
    let active = members::presence_ids(&query.recent_agents, &query.connected_agents);
    let filter = presence.as_ref().map_or_else(String::new, |ranks| {
        params.extend([&query.now.0 as &(dyn ToSql + Sync), &active, ranks]);
        let rank = members::presence_rank("$5", "$6");
        format!(" AND ({rank})=ANY($7)")
    });
    let agents = c.datas(
        &format!(
            "SELECT a.data FROM @.agents a WHERE lower(a.name)>lower($1) \
         AND ($2::text IS NULL OR a.parent=$2) AND ($3::text IS NULL OR EXISTS(\
         SELECT 1 FROM @.board_members m WHERE m.agent_id=a.id AND m.board_id=$3)) \
         {filter} ORDER BY lower(a.name) LIMIT $4"
        ),
        &params,
    )?;
    page(
        agents,
        &query.page,
        super::db::head(c, store)?,
        |a: &Agent| a.name.to_string(),
    )
}

// --- Boards -----------------------------------------------------------------

pub(crate) fn statuses(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    kind: ItemKind,
) -> Result<Vec<Status>> {
    if kind == ItemKind::Unknown {
        return Err(StoreError::Invalid("unknown item kind".into()));
    }
    let _: Board = c.data("boards", board, "board")?;
    c.datas(
        "SELECT data FROM @.statuses WHERE board_id=$1 AND kind=$2 ORDER BY position,id",
        &[&board.to_string(), &enum_text(&kind)?],
    )
}

pub(crate) fn board_with_statuses(
    c: &mut Conn<'_, '_>,
    board: BoardId,
) -> Result<BoardWithStatuses> {
    let aliases = c
        .rows(
            "SELECT slug FROM @.board_aliases WHERE board_id=$1 ORDER BY lower(slug),slug",
            &[&board.to_string()],
        )?
        .iter()
        .map(|row| BoardSlug::parse(col(row, 0)?).map_err(invalid))
        .collect::<Result<_>>()?;
    Ok(BoardWithStatuses {
        board: c.data("boards", board, "board")?,
        task_statuses: statuses(c, board, ItemKind::Task)?,
        project_statuses: statuses(c, board, ItemKind::Project)?,
        aliases,
    })
}

pub(crate) fn resolve_board(c: &mut Conn<'_, '_>, reference: &BoardRef) -> Result<BoardId> {
    match reference {
        BoardRef::Id(id) => {
            let _: Board = c.data("boards", id, "board")?;
            Ok(*id)
        }
        // The current slug, else an alias, from one snapshot.
        BoardRef::Slug(slug) => col::<Option<&str>>(
            &c.row(
                "SELECT COALESCE((SELECT id FROM @.boards WHERE lower(slug)=lower($1)), \
                 (SELECT board_id FROM @.board_aliases WHERE lower(slug)=lower($1)))",
                &[&slug.as_str()],
            )?,
            0,
        )?
        .ok_or(StoreError::NotFound { what: "board" })?
        .parse()
        .map_err(invalid),
    }
}

pub(crate) fn board_page(
    c: &mut Conn<'_, '_>,
    store: board_core::StoreId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Board>> {
    let after: String = token(request)?.unwrap_or_default();
    let limit = i64::from(request.limit + 1);
    let boards: Vec<Board> = if let Some(member) = member {
        // JOIN to also retrieve the viewer's role in the same read.
        let rows = c.rows(
            "SELECT b.data, m.role \
             FROM @.boards b \
             JOIN @.board_members m ON m.board_id=b.id AND m.agent_id=$1 \
             WHERE b.slug>$2 \
             ORDER BY b.slug LIMIT $3",
            &[&member.to_string(), &after, &limit],
        )?;
        rows.iter()
            .map(|row| {
                let mut b: Board = decode(col::<&str>(row, 0)?)?;
                let role_str: &str = col(row, 1)?;
                b.viewer_role = Some(parse_board_role(role_str));
                Ok(b)
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        c.datas(
            "SELECT b.data FROM @.boards b WHERE b.slug>$1 ORDER BY b.slug LIMIT $2",
            &[&after, &limit],
        )?
    };
    page(boards, request, super::db::head(c, store)?, |b: &Board| {
        b.slug.to_string()
    })
}

pub(super) fn parse_board_role(role: &str) -> BoardRole {
    match role {
        "admin" => BoardRole::Admin,
        "member" => BoardRole::Member,
        _ => BoardRole::Unknown,
    }
}
/// The board other than `board` that holds `slug` as its slug or an alias.
fn slug_holder(c: &mut Conn<'_, '_>, slug: &str, board: BoardId) -> Result<StoreError> {
    let holder = col::<Option<&str>>(
        &c.row(
            "SELECT COALESCE(\
             (SELECT board_id FROM @.board_aliases WHERE lower(slug)=lower($1) AND board_id<>$2), \
             (SELECT id FROM @.boards WHERE lower(slug)=lower($1) AND id<>$2))",
            &[&slug, &board.to_string()],
        )?,
        0,
    )?
    .map(|holder| holder.parse().map_err(invalid))
    .transpose()?;
    Ok(
        holder.map_or(StoreError::Conflict(ConflictReason::SlugTaken), |board| {
            StoreError::Conflict(ConflictReason::SlugReserved { board })
        }),
    )
}

/// Writes a board row. The slug is in the statement only for a new board or
/// a new slug: the slug guard trigger then locks only a slug that changes.
/// An expected conflict is refused before the write, so the server never
/// logs the refused row; the unique indexes and slug guard stay as backstop.
fn slug_conflict(
    c: &mut Conn<'_, '_>,
    slug: &str,
    board: BoardId,
    alias: bool,
) -> Result<Option<StoreError>> {
    let other = board.to_string();
    let taken = c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.boards WHERE lower(slug)=lower($1) AND id<>$2)",
        &[&slug, &other],
    )?;
    if taken && !alias {
        return Ok(Some(StoreError::Conflict(ConflictReason::SlugTaken)));
    }
    let reserved = c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_aliases WHERE lower(slug)=lower($1) AND board_id<>$2)",
        &[&slug, &other],
    )?;
    if taken || reserved {
        return slug_holder(c, slug, board).map(Some);
    }
    Ok(None)
}
/// Writes a board row: an insert, or an update of exactly that row with the
/// slug in the statement only when it changes (the slug guard then locks
/// only a changed slug).
fn save_board(c: &mut Conn<'_, '_>, p: &Board, old_slug: Option<&BoardSlug>) -> Result<()> {
    let new_slug = old_slug.is_none_or(|old| *old != p.slug);
    if new_slug && let Some(conflict) = slug_conflict(c, p.slug.as_str(), p.id, false)? {
        return Err(conflict);
    }
    // `viewer_role` is per-viewer read metadata and must never be persisted
    // inside `boards.data`.
    let encoded = if p.viewer_role.is_some() {
        let mut stored = p.clone();
        stored.viewer_role = None;
        encode(&stored)?
    } else {
        encode(p)?
    };
    let (id, data) = (p.id.to_string(), encoded);
    let (instructions_version, version) = (integer(p.instructions_version)?, integer(p.version)?);
    let (creator, instructions) = (p.created_by.id.to_string(), p.instructions.as_str());
    let written = if old_slug.is_none() {
        #[rustfmt::skip]
        let params: Params<'_> = &[
            &id, &p.slug.as_str(), &p.name, &p.description, &instructions,
            &instructions_version, &version, &creator, &p.created_at.0, &p.updated_at.0, &data,
        ];
        c.guarded(
            "INSERT INTO @.boards(id,slug,name,description,instructions,instructions_version,\
             version,created_by,created_at,updated_at,data) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
            params,
        )?
    } else {
        #[rustfmt::skip]
        let mut params: Vec<&(dyn ToSql + Sync)> = vec![
            &id, &p.name, &p.description, &instructions, &instructions_version,
            &version, &p.updated_at.0, &data,
        ];
        let slug = p.slug.as_str();
        let set_slug = if new_slug {
            params.push(&slug);
            ",slug=$9"
        } else {
            ""
        };
        c.guarded(
            &format!(
                "UPDATE @.boards SET name=$2,description=$3,instructions=$4,\
                 instructions_version=$5,version=$6,updated_at=$7,data=$8{set_slug} WHERE id=$1"
            ),
            &params,
        )?
    };
    match written {
        Ok(1) => Ok(()),
        // The transaction rolls back: no event for a row that did not change.
        Ok(_) => Err(StoreError::Internal("the board row did not change".into())),
        Err(e) if slug_guard(&e) => Err(slug_holder(c, p.slug.as_str(), p.id)?),
        Err(e) if unique_violation(&e).is_some() => {
            Err(StoreError::Conflict(ConflictReason::SlugTaken))
        }
        Err(e) => Err(error(e)),
    }
}
fn insert_board_alias(c: &mut Conn<'_, '_>, slug: &BoardSlug, board: BoardId) -> Result<()> {
    if let Some(conflict) = slug_conflict(c, slug.as_str(), board, true)? {
        return Err(conflict);
    }
    match c.guarded(
        "INSERT INTO @.board_aliases(slug,board_id) VALUES($1,$2)",
        &[&slug.as_str(), &board.to_string()],
    )? {
        Ok(_) => Ok(()),
        Err(e) if slug_guard(&e) || unique_violation(&e).is_some() => {
            Err(slug_holder(c, slug.as_str(), board)?)
        }
        Err(e) => Err(error(e)),
    }
}
fn is_member(c: &mut Conn<'_, '_>, board: BoardId, agent: AgentId) -> Result<bool> {
    c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2)",
        &[&board.to_string(), &agent.to_string()],
    )
}
pub(crate) fn require_member(c: &mut Conn<'_, '_>, board: BoardId, agent: AgentId) -> Result<()> {
    if is_member(c, board, agent)? {
        Ok(())
    } else {
        Err(StoreError::Conflict(ConflictReason::NotAMember { board }))
    }
}
pub(crate) fn require_board_admin(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    agent: AgentId,
) -> Result<()> {
    require_member(c, board, agent)?;
    if c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$2 \
         AND role='admin')",
        &[&board.to_string(), &agent.to_string()],
    )? {
        Ok(())
    } else {
        Err(StoreError::Forbidden(
            board_store::ForbiddenReason::AdminRequired { board },
        ))
    }
}
fn member(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<()> {
    let _: Board = m.c.data("boards", board, "board")?;
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    require_member(&mut m.c, board, agent)?;
    if m.admin_grants_only {
        m.checked_boards.push((board, false));
    }
    Ok(())
}
fn require_admin(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<()> {
    let _: Board = m.c.data("boards", board, "board")?;
    if m.ctx.actor.is_local_admin() {
        return Ok(());
    }
    let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    require_board_admin(&mut m.c, board, agent)?;
    // A keyed hosted result keeps this proof, so its replay checks it again.
    if m.admin_grants_only {
        m.checked_boards.push((board, true));
    }
    Ok(())
}

pub(crate) fn create_board(m: &mut Mutation<'_, '_>, new: NewBoard) -> Result<BoardWithStatuses> {
    if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
        return Err(StoreError::LocalAdminRequired);
    }
    new.validate().map_err(invalid)?;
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
    save_board(&mut m.c, &board, None)?;
    m.emit(
        Some(board.id),
        EventBody::BoardCreated {
            board: board.summary(),
            fields: ["slug", "name", "description", "instructions", "move_policy"]
                .map(String::from)
                .into(),
            instructions_version: board.instructions_version,
        },
    )?;
    join(m, board.id, board.created_by.id, false)?;
    // The creator is admin by definition; its member_joined is the event.
    m.c.exec(
        "UPDATE @.board_members SET role='admin' WHERE board_id=$1 AND agent_id=$2",
        &[&board.id.to_string(), &board.created_by.id.to_string()],
    )?;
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
                position: u32::try_from(position).map_err(invalid)?,
            };
            check_status_name(&mut m.c, &status)?;
            save_status(&mut m.c, &status)?;
            m.emit(Some(board.id), EventBody::StatusCreated { status })?;
        }
    }
    board_with_statuses(&mut m.c, board.id)
}

pub(crate) fn update_board(
    m: &mut Mutation<'_, '_>,
    (id, patch): (BoardId, BoardPatch),
) -> Result<BoardWithStatuses> {
    let mut p: Board = m.c.data("boards", id, "board")?;
    let old = p.clone();
    // An append always changes the text (an empty one is invalid).
    let changes_instructions = patch.append_instructions.is_some()
        || patch
            .instructions
            .as_ref()
            .is_some_and(|instructions| instructions != &old.instructions);
    if changes_instructions
        || patch.move_policy.is_some_and(|v| v != old.move_policy)
        || patch
            .estimate_scale
            .is_some_and(|v| v != old.estimate_scale)
        || patch.icon.is_some()
        || patch.color.is_some()
        || patch.slug.is_some()
        || patch.name.is_some()
        || patch.description.is_some()
    {
        require_admin(m, id)?;
    } else {
        member(m, id)?;
    }
    patch.validate().map_err(invalid)?;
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
        p.instructions = old.instructions.appended(addition).map_err(invalid)?;
    }
    if let Some(move_policy) = patch.move_policy {
        p.move_policy = move_policy;
    }
    if let Some(scale) = patch.estimate_scale {
        p.estimate_scale = scale;
    }
    if let Some(icon) = patch.icon {
        p.icon = icon;
    }
    if let Some(color) = patch.color {
        p.color = color.map(board_core::Color::into_rgb);
    }
    if p == old {
        return board_with_statuses(&mut m.c, id);
    }
    let mut fields = Vec::new();
    for (name, changed) in [
        ("slug", p.slug != old.slug),
        ("name", p.name != old.name),
        ("description", p.description != old.description),
        ("instructions", p.instructions != old.instructions),
    ] {
        if changed {
            fields.push(name.to_owned());
        }
    }
    if p.instructions != old.instructions {
        p.instructions_version += 1;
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
        changes.push(BoardChange::Icon {
            from: old.icon,
            to: p.icon.clone(),
        });
    }
    if p.color != old.color {
        fields.push("color".into());
        changes.push(BoardChange::Color {
            from: old.color,
            to: p.color.clone(),
        });
    }
    p.version += 1;
    p.updated_at = m.ctx.now;
    let previous_slug = if p.slug == old.slug {
        save_board(&mut m.c, &p, Some(&old.slug))?;
        None
    } else {
        let reclaims_own_alias = m.c.flag(
            "SELECT EXISTS(SELECT 1 FROM @.board_aliases WHERE board_id=$1 AND slug=$2)",
            &[&id.to_string(), &p.slug.as_str()],
        )?;
        let aliases: i64 = col(
            &m.c.row(
                "SELECT COUNT(*) FROM @.board_aliases WHERE board_id=$1",
                &[&id.to_string()],
            )?,
            0,
        )?;
        let after_rename = super::db::unsigned(aliases)? + u64::from(!reclaims_own_alias);
        if after_rename > board_core::limits::MAX_BOARD_ALIASES {
            return Err(StoreError::Conflict(ConflictReason::TooManyAliases {
                limit: board_core::limits::MAX_BOARD_ALIASES,
            }));
        }
        // Reclaiming our own alias frees that row; the old slug becomes an
        // alias in the same transaction.
        m.c.exec(
            "DELETE FROM @.board_aliases WHERE slug=$1 AND board_id=$2",
            &[&p.slug.as_str(), &id.to_string()],
        )?;
        save_board(&mut m.c, &p, Some(&old.slug))?;
        insert_board_alias(&mut m.c, &old.slug, id)?;
        Some(old.slug)
    };
    m.emit(
        Some(id),
        EventBody::BoardUpdated {
            previous_slug,
            released_alias: None,
            board: p.summary(),
            fields,
            changes,
            instructions_version: p.instructions_version,
        },
    )?;
    board_with_statuses(&mut m.c, id)
}

// --- Membership -------------------------------------------------------------

/// Hosted enrollment is a grant: only the local administrator changes it.
fn require_enrollment_admin(m: &Mutation<'_, '_>) -> Result<()> {
    if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
        return Err(StoreError::Forbidden(
            board_store::ForbiddenReason::MembershipGrantRequired,
        ));
    }
    Ok(())
}

/// Joins `agent`. An `auto` join (an owner or subscriber of an item)
/// needs a board admin in hosted mode; any other is enrollment.
pub(crate) fn join(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    agent: AgentId,
    auto: bool,
) -> Result<()> {
    if !auto {
        require_enrollment_admin(m)?;
    }
    let record: Agent = m.c.data("agents", agent, "agent")?;
    if record.state != AgentState::Active {
        return Err(StoreError::Invalid(
            "owners, subscribers and waited-on agents must be active".into(),
        ));
    }
    let _: Board = m.c.data("boards", board, "board")?;
    if is_member(&mut m.c, board, agent)? {
        return Ok(());
    }
    if auto && m.admin_grants_only {
        require_admin(m, board)?;
    }
    check_member_limit(&mut m.c, board)?;
    m.c.exec(
        "INSERT INTO @.board_members(board_id,agent_id,joined_at,role) VALUES($1,$2,$3,'member')",
        &[&board.to_string(), &agent.to_string(), &m.ctx.now.0],
    )?;
    m.emit(
        Some(board),
        EventBody::MemberJoined {
            board_id: board,
            agent: AgentRef::from(&record),
            auto,
            admin: false,
            role: None,
        },
    )
}

fn check_member_limit(c: &mut Conn<'_, '_>, board: BoardId) -> Result<()> {
    let count: i64 = col(
        &c.row(
            "SELECT count(*) FROM @.board_members WHERE board_id=$1",
            &[&board.to_string()],
        )?,
        0,
    )?;
    let limit = board_core::limits::MAX_BOARD_MEMBERS;
    if count >= i64::try_from(limit).map_err(invalid)? {
        return Err(invalid(format!("at most {limit} members per board")));
    }
    Ok(())
}

pub(crate) fn leave_board(m: &mut Mutation<'_, '_>, board: BoardId) -> Result<()> {
    require_enrollment_admin(m)?;
    let _: Board = m.c.data("boards", board, "board")?;
    let agent = m
        .ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    members::guard_departure(m, board, agent.id)?;
    members::remove_membership(m, board, agent, false, false)
}

pub(super) fn release_board_alias(
    m: &mut Mutation<'_, '_>,
    (id, alias): (BoardId, BoardSlug),
) -> Result<BoardWithStatuses> {
    let mut board: Board = m.c.data("boards", id, "board")?;
    require_admin(m, id)?;
    if m.c.exec(
        "DELETE FROM @.board_aliases WHERE board_id=$1 AND lower(slug)=lower($2)",
        &[&id.to_string(), &alias.as_str()],
    )? == 0
    {
        return Err(StoreError::NotFound {
            what: "board alias",
        });
    }
    board.version += 1;
    board.updated_at = m.ctx.now;
    save_board(&mut m.c, &board, Some(&board.slug))?;
    m.emit(
        Some(id),
        EventBody::BoardUpdated {
            previous_slug: None,
            released_alias: Some(alias),
            board: board.summary(),
            fields: vec!["aliases".into()],
            changes: Vec::new(),
            instructions_version: board.instructions_version,
        },
    )?;
    board_with_statuses(&mut m.c, id)
}

pub(super) fn set_settings(
    m: &mut Mutation<'_, '_>,
    patch: &board_core::SettingsPatch,
) -> Result<board_core::Settings> {
    if let Some(Some(target)) = &patch.delivery.escalate_to
        && !m.c.flag(
            "SELECT EXISTS(SELECT 1 FROM @.agents WHERE lower(name)=lower($1) AND state='active')",
            &[&target.as_str()],
        )?
    {
        return Err(invalid(
            "delivery.escalate_to must name an existing active agent",
        ));
    }
    if patch.delivery.urgent_senders.is_some() && !m.ctx.actor.is_local_admin() {
        return Err(StoreError::LocalAdminRequired);
    }
    let old = super::db::settings(&mut m.c)?;
    let settings = patch.apply(&old);
    settings.validate()?;
    if !m.ctx.actor.is_local_admin()
        && let Some(id) = m.ctx.actor.id()
    {
        let identity: Agent = m.c.data("agents", id, "agent")?;
        if identity.kind != board_core::AgentKind::Human {
            return Err(invalid(
                "set_settings requires a human or local administrator",
            ));
        }
    }
    if settings != old {
        m.c.exec("INSERT INTO @.settings(key,value) VALUES('inbox',$1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            &[&encode(&settings)?])?;
        for (changed, key, value) in [
            (
                old.inbox.read_retention != settings.inbox.read_retention,
                "inbox.read_retention",
                serde_json::to_value(settings.inbox.read_retention),
            ),
            (
                old.inbox.notify_self != settings.inbox.notify_self,
                "inbox.notify_self",
                serde_json::to_value(settings.inbox.notify_self),
            ),
            (
                old.delivery.escalate_to != settings.delivery.escalate_to,
                "delivery.escalate_to",
                serde_json::to_value(&settings.delivery.escalate_to),
            ),
            (
                old.delivery.urgent_senders != settings.delivery.urgent_senders,
                "delivery.urgent_senders",
                serde_json::to_value(&settings.delivery.urgent_senders),
            ),
            (
                old.subscription.creator_level != settings.subscription.creator_level,
                "subscription.creator_level",
                serde_json::to_value(settings.subscription.creator_level.as_str()),
            ),
        ] {
            if changed {
                m.emit(
                    None,
                    EventBody::SettingsChanged {
                        key: key.into(),
                        value: value.map_err(super::db::json_error)?,
                    },
                )?;
            }
        }
    }
    Ok(settings)
}

// --- Statuses ---------------------------------------------------------------

/// Refuses a new or changed status name that the board's set of this kind
/// already holds, before the write (the unique index stays as backstop).
fn check_status_name(c: &mut Conn<'_, '_>, s: &Status) -> Result<()> {
    // ASCII-only folding on both sides, like `statuses_name_nocase`.
    if c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.statuses WHERE board_id=$1 AND kind=$2 \
         AND lower(name COLLATE \"C\")=lower($3 COLLATE \"C\") AND id<>$4)",
        &[
            &s.board_id.to_string(),
            &enum_text(&s.kind)?,
            &s.name.as_str(),
            &s.id.to_string(),
        ],
    )? {
        return Err(StoreError::Conflict(ConflictReason::NameTaken));
    }
    Ok(())
}

pub(crate) fn save_status(c: &mut Conn<'_, '_>, s: &Status) -> Result<()> {
    #[rustfmt::skip]
    let params: Params<'_> = &[
        &s.id.to_string(), &s.board_id.to_string(), &enum_text(&s.kind)?, &s.name.as_str(),
        &s.category.as_str(), &i64::from(s.position),
        &s.color.as_ref().map(board_core::Color::as_str),
        &s.role.map(|role| enum_text(&role)).transpose()?, &encode(s)?,
    ];
    let written = c.guarded(
        "INSERT INTO @.statuses(id,board_id,kind,name,category,position,color,role,data) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(id) DO UPDATE SET name=excluded.name,\
         category=excluded.category,position=excluded.position,color=excluded.color,\
         role=excluded.role,data=excluded.data",
        params,
    )?;
    written.map(|_| ()).map_err(|e| {
        if unique_violation(&e).is_some() {
            StoreError::Conflict(ConflictReason::NameTaken)
        } else {
            error(e)
        }
    })
}

pub(crate) fn resolve_status(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    kind: ItemKind,
    reference: &board_core::StatusRef,
) -> Result<StatusId> {
    statuses(c, board, kind)?
        .into_iter()
        .find(|s| match reference {
            board_core::StatusRef::Id(id) => s.id == *id,
            board_core::StatusRef::Name(name) => {
                s.name.as_str().eq_ignore_ascii_case(name.as_str())
            }
        })
        .map(|s| s.id)
        .ok_or(StoreError::NotFound { what: "status" })
}

pub(crate) fn create_status(
    m: &mut Mutation<'_, '_>,
    (board, kind, new, after): (BoardId, ItemKind, NewStatus, Option<StatusId>),
) -> Result<Status> {
    require_admin(m, board)?;
    if new.category == StatusCategory::Unknown {
        return Err(StoreError::Invalid("unknown category".into()));
    }
    let mut all = statuses(&mut m.c, board, kind)?;
    if all
        .iter()
        .filter(|status| status.role != Some(StatusRole::Duplicate))
        .count()
        >= 32
    {
        return Err(StoreError::Invalid("at most 32 statuses".into()));
    }
    let position = after
        .map(|id| {
            all.iter()
                .position(|s| s.id == id)
                .map(|i| i + 1)
                .ok_or_else(|| StoreError::Invalid("after status belongs to another board".into()))
        })
        .transpose()?
        .unwrap_or(all.len());
    let status = Status {
        id: StatusId::new(),
        board_id: board,
        kind,
        role: None,
        name: new.name,
        category: new.category,
        color: new.color,
        position: u32::try_from(position).map_err(invalid)?,
    };
    check_status_name(&mut m.c, &status)?;
    all.insert(position, status.clone());
    for (i, s) in all.iter_mut().enumerate() {
        s.position = u32::try_from(i).map_err(invalid)?;
        save_status(&mut m.c, s)?;
    }
    m.emit(
        Some(board),
        EventBody::StatusCreated {
            status: status.clone(),
        },
    )?;
    if position + 1 < all.len() {
        m.emit(
            Some(board),
            EventBody::StatusesReordered {
                kind,
                statuses: all,
            },
        )?;
    }
    Ok(status)
}

/// A category change of a status that holds items moves their counters,
/// times, duplicate relations and dependent counts, as in the SQLite store.
pub(crate) fn update_status(
    m: &mut Mutation<'_, '_>,
    (id, patch): (StatusId, StatusPatch),
) -> Result<Status> {
    let mut s: Status = m.c.data("statuses", id, "status")?;
    require_admin(m, s.board_id)?;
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
        if s.name != old.name {
            check_status_name(&mut m.c, &s)?;
        }
        let done = |category| category == StatusCategory::Done;
        if done(s.category) != done(old.category) {
            let open = if done(s.category) { -1 } else { 1 };
            items::status_counters(m, id, open, false)?;
        }
        save_status(&mut m.c, &s)?;
        m.emit(
            Some(s.board_id),
            EventBody::StatusUpdated { status: s.clone() },
        )?;
        if s.category != old.category {
            items::recategorized(m, &s, old.category)?;
        }
    }
    Ok(s)
}

pub(crate) fn reorder_statuses(
    m: &mut Mutation<'_, '_>,
    (board, kind, ids): (BoardId, ItemKind, Vec<StatusId>),
) -> Result<Vec<Status>> {
    require_admin(m, board)?;
    let old = statuses(&mut m.c, board, kind)?;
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
        s.position = u32::try_from(i).map_err(invalid)?;
        result.push(s);
    }
    if result != old {
        for s in &result {
            save_status(&mut m.c, s)?;
        }
        m.emit(
            Some(board),
            EventBody::StatusesReordered {
                kind,
                statuses: result.clone(),
            },
        )?;
    }
    Ok(result)
}

/// Deletes a status; its items move to `move_to`, which a status that
/// holds items needs.
pub(crate) fn delete_status(
    m: &mut Mutation<'_, '_>,
    (id, move_to): (StatusId, Option<StatusId>),
) -> Result<u64> {
    let s: Status = m.c.data("statuses", id, "status")?;
    require_admin(m, s.board_id)?;
    if s.role == Some(StatusRole::Duplicate) {
        return Err(StoreError::Conflict(ConflictReason::DuplicateStatus));
    }
    let all = statuses(&mut m.c, s.board_id, s.kind)?;
    if all.iter().filter(|status| status.role.is_none()).count() == 1 {
        return Err(StoreError::Conflict(ConflictReason::LastStatus));
    }
    let to = move_to
        .map(|to| all.iter().find(|status| status.id == to).cloned())
        .map(|to| to.ok_or_else(|| invalid("status must belong to the board")))
        .transpose()?;
    if to.as_ref().is_some_and(|to| to.id == id) {
        return Err(StoreError::Invalid("move_to must be another status".into()));
    }
    let row = m.c.row(
        "SELECT count(*) FROM @.items WHERE status_id=$1",
        &[&id.to_string()],
    )?;
    let count = crate::store::db::unsigned(col(&row, 0)?)?;
    let remove = |m: &mut Mutation<'_, '_>| -> Result<()> {
        m.c.exec("DELETE FROM @.statuses WHERE id=$1", &[&id.to_string()])?;
        let mut remaining = statuses(&mut m.c, s.board_id, s.kind)?;
        for (i, status) in remaining.iter_mut().enumerate() {
            status.position = u32::try_from(i).map_err(invalid)?;
            save_status(&mut m.c, status)?;
        }
        Ok(())
    };
    match &to {
        Some(to) if count > 0 => {
            items::evacuate(m, (&s, to), remove)?;
        }
        None if count > 0 => return Err(StoreError::Conflict(ConflictReason::NotEmpty { count })),
        _ => remove(m)?,
    }
    m.emit(
        Some(s.board_id),
        EventBody::StatusDeleted {
            status_id: id,
            kind: s.kind,
            moved_to: move_to,
            moved: count,
        },
    )?;
    Ok(count)
}

// --- Idempotency reads ------------------------------------------------------

/// The stored result of `key`, if it is still inside the retention window.
pub(crate) fn idempotency_row(
    c: &mut Conn<'_, '_>,
    agent: AgentId,
    key: &board_core::IdempotencyKey,
    now: Timestamp,
) -> Result<Option<postgres::Row>> {
    let since = now
        .0
        .saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS);
    c.opt(
        "SELECT method,fingerprint,result,cursor,inbox_cursor,created_at FROM @.idempotency \
         WHERE agent=$1 AND key=$2 AND created_at>=$3",
        &[&agent.to_string(), &key.as_str(), &since],
    )
}

pub(crate) fn lookup_idempotency(
    c: &mut Conn<'_, '_>,
    (agent, key, method, fingerprint, now): (
        AgentId,
        board_core::IdempotencyKey,
        String,
        board_core::Fingerprint,
        Timestamp,
    ),
) -> Result<Option<board_store::StoredResult>> {
    // A wiki write's key is bound to its write path: never a direct lookup.
    if matches!(
        method.as_str(),
        "wiki.create" | "wiki.update" | "wiki.append"
    ) {
        return Ok(None);
    }
    let Some(row) = idempotency_row(c, agent, &key, now)? else {
        return Ok(None);
    };
    if col::<&str>(&row, 0)? != method || col::<&str>(&row, 1)? != fingerprint.to_string() {
        return Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused));
    }
    let value = super::hosted::plain(col(&row, 2)?)?;
    items::check_replay(&method, &value)?;
    Ok(Some(board_store::StoredResult {
        erasure: None,
        value,
        created_at: Timestamp(col(&row, 5)?),
        cursor: col::<&str>(&row, 3)?.parse().map_err(invalid)?,
        inbox_cursor: col::<Option<&str>>(&row, 4)?
            .map(|cursor| cursor.parse().map_err(invalid))
            .transpose()?,
    }))
}

// --- Catalog ----------------------------------------------------------------

/// The board id and current slug for a board reference, following aliases.
fn catalog_board(c: &mut Conn<'_, '_>, reference: &BoardRef) -> Result<(BoardId, String)> {
    let row = match reference {
        BoardRef::Id(id) => c.opt(
            "SELECT id,slug FROM @.boards WHERE id=$1",
            &[&id.to_string()],
        )?,
        BoardRef::Slug(slug) => c.opt(
            "SELECT b.id,b.slug FROM @.boards b \
             WHERE b.id=COALESCE(\
             (SELECT id FROM @.boards WHERE lower(slug)=lower($1)),\
             (SELECT board_id FROM @.board_aliases WHERE lower(slug)=lower($1)))",
            &[&slug.as_str()],
        )?,
    };
    let row = row.ok_or(StoreError::NotFound { what: "board" })?;
    Ok((
        col::<&str>(&row, 0)?.parse().map_err(invalid)?,
        col::<&str>(&row, 1)?.to_owned(),
    ))
}

/// A board that the agent has not joined reads as a missing board: the same
/// `NotFound`, with no board id.
fn ungranted_board(error: StoreError) -> StoreError {
    match error {
        StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what: "board" }
        }
        error => error,
    }
}

/// The boards, their statuses and labels, and resolved item names for a
/// catalog query. Explicit board references are resolved in request order
/// with duplicates (by id) skipped. A member-scoped read leaves out
/// ungranted boards, and an explicit reference to one is `NotFound`, the
/// same as a missing board. Item names that do not parse or resolve are
/// silently dropped.
pub(crate) fn filter_catalog(c: &mut Conn<'_, '_>, query: &CatalogQuery) -> Result<ScopeCatalog> {
    let member = query.member;
    let mut catalog = ScopeCatalog::default();
    if let Some(boards) = &query.boards {
        if boards.len() > board_core::limits::MAX_UNIFIED_BOARDS {
            return Err(invalid("too many board references"));
        }
        let mut seen = std::collections::HashSet::new();
        for reference in boards {
            let (id, slug) = catalog_board(c, reference)?;
            if !seen.insert(id) {
                continue;
            }
            if let Some(agent) = member {
                require_member(c, id, agent).map_err(ungranted_board)?;
            }
            catalog.boards.push(CatalogBoard { id, slug });
        }
    } else if let Some(agent) = member {
        let rows = c.rows(
            "SELECT b.id,b.slug FROM @.board_members m \
             JOIN @.boards b ON b.id=m.board_id \
             WHERE m.agent_id=$1 ORDER BY b.slug COLLATE \"C\"",
            &[&agent.to_string()],
        )?;
        for row in &rows {
            catalog.boards.push(CatalogBoard {
                id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
                slug: col::<&str>(row, 1)?.to_owned(),
            });
        }
    } else {
        let rows = c.rows(
            "SELECT id,slug FROM @.boards ORDER BY slug COLLATE \"C\"",
            &[],
        )?;
        for row in &rows {
            catalog.boards.push(CatalogBoard {
                id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
                slug: col::<&str>(row, 1)?.to_owned(),
            });
        }
    }
    if let Some(agent) = member {
        let default_board = match catalog.boards.as_slice() {
            [board] => Some(BoardRef::Id(board.id)),
            _ => None,
        };
        for name in &query.item_names {
            let Ok(reference) =
                board_core::ItemRef::parse_with_default(name, default_board.as_ref())
            else {
                continue;
            };
            match items::member_item(c, &reference, agent) {
                Ok(id) => {
                    catalog.items.insert(name.clone(), id);
                }
                Err(StoreError::NotFound { .. } | StoreError::Invalid(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    for board in &catalog.boards {
        let id = board.id.to_string();
        if query.statuses {
            for kind in [ItemKind::Task, ItemKind::Project] {
                let rows = c.rows(
                    "SELECT id,name FROM @.statuses \
                     WHERE board_id=$1 AND kind=$2 ORDER BY position,id COLLATE \"C\"",
                    &[&id, &enum_text(&kind)?],
                )?;
                for row in &rows {
                    catalog.statuses.push(CatalogStatus {
                        id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
                        name: col::<String>(row, 1)?,
                    });
                }
            }
        }
        if query.labels {
            let rows = c.rows(
                "SELECT id,name,group_id FROM @.labels \
                 WHERE board_id=$1 ORDER BY name_fold COLLATE \"C\",id COLLATE \"C\"",
                &[&id],
            )?;
            for row in &rows {
                catalog.labels.push(CatalogLabel {
                    id: col::<&str>(row, 0)?.parse().map_err(invalid)?,
                    name: col::<String>(row, 1)?,
                    group: col::<Option<&str>>(row, 2)?
                        .map(|g| g.parse().map_err(invalid))
                        .transpose()?,
                });
            }
        }
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::parse_board_role;
    use board_core::BoardRole;

    #[test]
    fn parse_board_role_maps_unrecognized_strings_to_unknown() {
        assert_eq!(parse_board_role("admin"), BoardRole::Admin);
        assert_eq!(parse_board_role("member"), BoardRole::Member);
        assert_eq!(parse_board_role("observer"), BoardRole::Unknown);
        assert_eq!(parse_board_role(""), BoardRole::Unknown);
    }
}
