use std::borrow::Cow;

use board_core::{
    ActorRef, Board, BoardId, ConflictReason, Cursor, EventBody, Fingerprint, Page, PageRequest,
    Timestamp, WikiLimits, WikiPath, id::WikiPageId,
};
use board_store::{StoreError, WikiPage, WikiPageHead, WikiRevision, WriteCtx};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::{
    Result,
    db::{self, Mutation},
    queries,
};

const PAGE_NOT_FOUND: StoreError = StoreError::NotFound { what: "wiki page" };

pub(crate) fn is_write_method(method: &str) -> bool {
    matches!(method, "wiki.create" | "wiki.update" | "wiki.append")
}

#[derive(Clone, Copy)]
pub(crate) enum ReplayTarget<'a> {
    Create(&'a WikiPath),
    Update(WikiPageId, u64),
    Append(WikiPageId, u64),
}

pub(crate) fn bind_key(
    ctx: &WriteCtx,
    board: BoardId,
    target: ReplayTarget<'_>,
    markdown: &str,
) -> WriteCtx {
    let mut ctx = ctx.clone();
    if let Some(key) = &mut ctx.idempotency {
        let mut digest = Sha256::new();
        digest.update(b"fleet-board/wiki-replay/v1\0");
        digest.update(key.fingerprint.as_bytes());
        digest.update(board.as_uuid().as_bytes());
        match target {
            ReplayTarget::Create(path) => {
                digest.update([0]);
                digest.update(path.as_str().as_bytes());
                digest.update([0]);
            }
            ReplayTarget::Update(page, expected_revision) => {
                digest.update([1]);
                digest.update(page.as_uuid().as_bytes());
                digest.update(expected_revision.to_be_bytes());
            }
            ReplayTarget::Append(page, expected_revision) => {
                digest.update([2]);
                digest.update(page.as_uuid().as_bytes());
                digest.update(expected_revision.to_be_bytes());
            }
        }
        digest.update(markdown.as_bytes());
        key.fingerprint = Fingerprint::from_bytes(digest.finalize().into());
    }
    ctx
}

pub(crate) fn authorize(
    conn: &Connection,
    ctx: &WriteCtx,
    board: BoardId,
    method: &str,
    now: Timestamp,
) -> Result<()> {
    db::authorize_actor(conn, &ctx.actor, now)?;
    if ctx.actor.is_local_admin() {
        db::one::<Board>(conn, "boards", board, "board")?;
    } else {
        db::member(conn, ctx, board)?;
    }
    if ctx
        .idempotency
        .as_ref()
        .is_some_and(|key| key.method != method)
    {
        return Err(StoreError::Invalid(
            "idempotency method does not match wiki write".into(),
        ));
    }
    Ok(())
}

pub(crate) fn authorize_read(
    conn: &Connection,
    actor: &ActorRef,
    board: BoardId,
    now: Timestamp,
) -> Result<()> {
    db::authorize_actor(conn, actor, now)?;
    db::one::<Board>(conn, "boards", board, "board")?;
    Ok(())
}

pub(crate) fn authorize_page_read(
    conn: &Connection,
    actor: &ActorRef,
    board: BoardId,
    now: Timestamp,
    require_member: bool,
) -> Result<()> {
    authorize_read(conn, actor, board, now)?;
    if require_member && let ActorRef::Agent { agent, .. } = actor {
        db::require_board_member(conn, board, agent.id)
            .map_err(|error| queries::hosted_target_error(error, "board"))?;
    }
    Ok(())
}

pub(crate) fn require_empty(conn: &Connection, board: BoardId) -> Result<()> {
    let pages = conn
        .query_row(
            "SELECT count(*) FROM wiki_pages WHERE board_id=?",
            [board.to_string()],
            |row| db::unsigned(row, 0),
        )
        .map_err(db::error)?;
    if pages != 0 {
        return Err(ConflictReason::WikiVaultNotEmpty { board, pages }.into());
    }
    Ok(())
}

pub(crate) fn create(
    mutation: &mut Mutation<'_>,
    board: BoardId,
    path: WikiPath,
    markdown: &str,
    limits: WikiLimits,
) -> Result<WikiPageHead> {
    let id = WikiPageId::new();
    let used = projected_usage(mutation.conn, board, markdown, 0, limits)?;
    let inserted = mutation.conn.execute(
        "INSERT INTO wiki_pages(id,board_id,path,revision,markdown) VALUES(?,?,?,1,?) ON CONFLICT(board_id,path) DO NOTHING",
        params![id.to_string(), board.to_string(), path.as_str(), markdown],
    ).map_err(db::error)?;
    if inserted == 0 {
        return Err(ConflictReason::NameTaken.into());
    }
    save_usage(mutation.conn, board, used)?;
    mutation.emit(
        board,
        None,
        EventBody::WikiPageCreated {
            page_id: id,
            revision: 1,
        },
    )?;
    Ok(WikiPageHead {
        id,
        path,
        revision: 1,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum Edit<'a> {
    Replace(&'a str),
    Append(&'a str),
}

pub(crate) fn edit(
    mutation: &mut Mutation<'_>,
    board: BoardId,
    id: WikiPageId,
    expected: u64,
    edit: Edit<'_>,
    limits: WikiLimits,
) -> Result<WikiPageHead> {
    let page = id.to_string();
    let (path, current) = mutation
        .conn
        .query_row(
            "SELECT path,revision FROM wiki_pages WHERE board_id=? AND id=?",
            params![board.to_string(), page],
            |row| Ok((row.get::<_, String>(0)?, db::unsigned(row, 1)?)),
        )
        .optional()
        .map_err(db::error)?
        .ok_or(PAGE_NOT_FOUND)?;
    let path = WikiPath::parse(&path).map_err(db::invalid)?;
    if current != expected {
        return Err(ConflictReason::WikiRevisionMismatch {
            current_revision: current,
        }
        .into());
    }
    let markdown = match edit {
        Edit::Replace(text) => Cow::Borrowed(text),
        Edit::Append(suffix) => {
            let mut text: String = mutation
                .conn
                .query_row(
                    "SELECT markdown FROM wiki_pages WHERE id=?",
                    [&page],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            check_page_bytes(text.len().saturating_add(suffix.len()), limits)?;
            text.push_str(suffix);
            if board_core::holds_token(text.trim()) {
                return Err(StoreError::TokenInText {
                    field: "wiki.markdown",
                });
            }
            Cow::Owned(text)
        }
    };
    let revision = current
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("wiki revision overflow".into()))?;
    let cutoff = db::integer(current.saturating_sub(u64::from(limits.max_prior_revisions())))?;
    let pruned = mutation.conn.query_row(
        "SELECT COALESCE(sum(length(CAST(markdown AS BLOB))),0) FROM wiki_revisions WHERE page_id=? AND revision<=?",
        params![page, cutoff], |row| db::unsigned(row, 0),
    ).map_err(db::error)?;
    let used = projected_usage(mutation.conn, board, &markdown, pruned, limits)?;
    mutation.conn.execute(
        "INSERT INTO wiki_revisions(page_id,revision,markdown) SELECT id,revision,markdown FROM wiki_pages WHERE id=?",
        [&page],
    ).map_err(db::error)?;
    mutation
        .conn
        .execute(
            "UPDATE wiki_pages SET revision=?,markdown=? WHERE id=?",
            params![db::integer(revision)?, markdown.as_ref(), page],
        )
        .map_err(db::error)?;
    mutation
        .conn
        .execute(
            "DELETE FROM wiki_revisions WHERE page_id=? AND revision<=?",
            params![page, cutoff],
        )
        .map_err(db::error)?;
    save_usage(mutation.conn, board, used)?;
    mutation.emit(
        board,
        None,
        EventBody::WikiPageUpdated {
            page_id: id,
            revision,
        },
    )?;
    Ok(WikiPageHead { id, path, revision })
}

pub(crate) fn read(conn: &Connection, board: BoardId, path: WikiPath) -> Result<WikiPage> {
    let (id, revision, markdown) = conn
        .query_row(
            "SELECT id,revision,markdown FROM wiki_pages WHERE board_id=? AND path=?",
            params![board.to_string(), path.as_str()],
            |row| Ok((row.get::<_, String>(0)?, db::unsigned(row, 1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db::error)?
        .ok_or(PAGE_NOT_FOUND)?;
    let id = id.parse().map_err(db::invalid)?;
    Ok(WikiPage {
        head: WikiPageHead { id, path, revision },
        markdown,
    })
}

pub(crate) fn list(
    conn: &Connection,
    board: BoardId,
    request: &PageRequest,
    cursor: Cursor,
) -> Result<Page<WikiPageHead>> {
    let invalid_token = || StoreError::Invalid("invalid wiki page token".into());
    let after = match queries::token::<WikiPageId>(request).map_err(|_| invalid_token())? {
        None => String::new(),
        Some(id) => conn
            .query_row(
                "SELECT path FROM wiki_pages WHERE board_id=? AND id=?",
                params![board.to_string(), id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?
            .ok_or_else(invalid_token)?,
    };
    let mut statement = conn
        .prepare("SELECT id,path,revision FROM wiki_pages WHERE board_id=? AND path>? ORDER BY path LIMIT ?")
        .map_err(db::error)?;
    let rows = statement
        .query_map(
            params![board.to_string(), after, i64::from(request.limit + 1)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    db::unsigned(row, 2)?,
                ))
            },
        )
        .map_err(db::error)?;
    let pages = rows
        .map(|row| {
            let (id, path, revision) = row.map_err(db::error)?;
            Ok(WikiPageHead {
                id: id.parse().map_err(db::invalid)?,
                path: WikiPath::parse(&path).map_err(db::invalid)?,
                revision,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    queries::page(pages, request, cursor, |page| page.id)
}

pub(crate) fn history(
    conn: &Connection,
    board: BoardId,
    page: WikiPageId,
) -> Result<Vec<WikiRevision>> {
    let page = page.to_string();
    conn.query_row(
        "SELECT 1 FROM wiki_pages WHERE board_id=? AND id=?",
        params![board.to_string(), page],
        |_| Ok(()),
    )
    .optional()
    .map_err(db::error)?
    .ok_or(PAGE_NOT_FOUND)?;
    let mut statement = conn
        .prepare(
            "SELECT revision,markdown FROM wiki_revisions WHERE page_id=? ORDER BY revision DESC",
        )
        .map_err(db::error)?;
    let rows = statement
        .query_map([page], |row| {
            Ok(WikiRevision {
                revision: db::unsigned(row, 0)?,
                markdown: row.get(1)?,
            })
        })
        .map_err(db::error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db::error)
}

fn projected_usage(
    conn: &Connection,
    board: BoardId,
    markdown: &str,
    pruned: u64,
    limits: WikiLimits,
) -> Result<u64> {
    let added = check_page_bytes(markdown.len(), limits)?;
    let previous = conn
        .query_row(
            "SELECT markdown_bytes FROM wiki_vault_usage WHERE board_id=?",
            [board.to_string()],
            |row| db::unsigned(row, 0),
        )
        .optional()
        .map_err(db::error)?
        .unwrap_or_default();
    let total = previous
        .checked_sub(pruned)
        .and_then(|retained| retained.checked_add(added))
        .ok_or_else(|| StoreError::Internal("inconsistent wiki vault byte usage".into()))?;
    if total > limits.max_vault_bytes() {
        return Err(StoreError::Invalid(format!(
            "wiki vault exceeds {} Markdown bytes",
            limits.max_vault_bytes()
        )));
    }
    Ok(total)
}

fn check_page_bytes(bytes: usize, limits: WikiLimits) -> Result<u64> {
    let bytes = u64::try_from(bytes).map_err(db::invalid)?;
    if bytes > limits.max_page_bytes() {
        return Err(StoreError::Invalid(format!(
            "wiki page exceeds {} Markdown bytes",
            limits.max_page_bytes()
        )));
    }
    Ok(bytes)
}

fn save_usage(conn: &Connection, board: BoardId, bytes: u64) -> Result<()> {
    conn.execute("INSERT INTO wiki_vault_usage(board_id,markdown_bytes) VALUES(?,?) ON CONFLICT(board_id) DO UPDATE SET markdown_bytes=excluded.markdown_bytes", params![board.to_string(), db::integer(bytes)?]).map_err(db::error)?;
    Ok(())
}
