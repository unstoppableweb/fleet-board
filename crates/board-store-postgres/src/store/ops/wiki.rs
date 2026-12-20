use std::borrow::Cow;

use board_core::{
    ActorRef, Board, BoardId, BoardRef, ConflictReason, EventBody, Fingerprint, Page, PageRequest,
    StoreId, WikiLimits, WikiPath, id::WikiPageId,
};
use board_store::{Snapshot, StoreError, WikiPage, WikiPageHead, WikiRevision, WriteCtx};
use postgres::error::SqlState;
use sha2::{Digest, Sha256};

use super::{Conn, Mutation, Result, member, page, require_member, token};
use crate::store::{
    db::{self, col, error, integer, invalid, unsigned},
    hosted,
};

const PAGE_NOT_FOUND: StoreError = StoreError::NotFound { what: "wiki page" };

#[derive(Clone, Copy)]
pub(in crate::store) enum ReplayTarget<'a> {
    Create(&'a WikiPath),
    Update(WikiPageId, u64),
    Append(WikiPageId, u64),
}

pub(in crate::store) fn bind_key(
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
            ReplayTarget::Update(page_id, expected_revision) => {
                digest.update([1]);
                digest.update(page_id.as_uuid().as_bytes());
                digest.update(expected_revision.to_be_bytes());
            }
            ReplayTarget::Append(page_id, expected_revision) => {
                digest.update([2]);
                digest.update(page_id.as_uuid().as_bytes());
                digest.update(expected_revision.to_be_bytes());
            }
        }
        digest.update(markdown.as_bytes());
        key.fingerprint = Fingerprint::from_bytes(digest.finalize().into());
    }
    ctx
}

fn is_wiki_path_conflict(e: &postgres::Error) -> bool {
    e.as_db_error().is_some_and(|db| {
        db.code() == &SqlState::UNIQUE_VIOLATION
            && (db.message() == "wiki_path_exists"
                || db.constraint() == Some("wiki_pages_board_id_path_key"))
    })
}

pub(in crate::store) fn authorize_write_gate(
    c: &mut Conn<'_, '_>,
    ctx: &WriteCtx,
    board: BoardId,
    method: &str,
) -> Result<()> {
    let _: Board = c.data("boards", board, "board")?;
    if !ctx.actor.is_local_admin() {
        let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
        require_member(c, board, agent)?;
    }
    if ctx
        .idempotency
        .as_ref()
        .is_some_and(|key| key.method != method)
    {
        return Err(invalid("idempotency method does not match wiki write"));
    }
    Ok(())
}

/// Runs inside the mutation after replay lookup so `member(m, board)` records
/// `(board, false)` in `m.checked_boards` for hosted keyed replay proof.
fn authorize_write(m: &mut Mutation<'_, '_>, board: BoardId, method: &str) -> Result<()> {
    if m.ctx.actor.is_local_admin() {
        let _: Board = m.c.data("boards", board, "board")?;
    } else {
        member(m, board)?;
    }
    if m.ctx
        .idempotency
        .as_ref()
        .is_some_and(|key| key.method != method)
    {
        return Err(invalid("idempotency method does not match wiki write"));
    }
    Ok(())
}

fn check_page_bytes(bytes: usize, limits: WikiLimits) -> Result<u64> {
    let bytes = u64::try_from(bytes).map_err(invalid)?;
    if bytes > limits.max_page_bytes() {
        return Err(StoreError::Invalid(format!(
            "wiki page exceeds {} Markdown bytes",
            limits.max_page_bytes()
        )));
    }
    Ok(bytes)
}

fn projected_usage(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    markdown_bytes: u64,
    pruned: u64,
    limits: WikiLimits,
) -> Result<u64> {
    if markdown_bytes > limits.max_page_bytes() {
        return Err(StoreError::Invalid(format!(
            "wiki page exceeds {} Markdown bytes",
            limits.max_page_bytes()
        )));
    }
    let previous = c
        .opt(
            "SELECT markdown_bytes FROM @.wiki_vault_usage WHERE board_id=$1",
            &[&board.to_string()],
        )?
        .map(|row| unsigned(col(&row, 0)?))
        .transpose()?
        .unwrap_or(0_u64);
    let total = previous
        .checked_sub(pruned)
        .and_then(|retained| retained.checked_add(markdown_bytes))
        .ok_or_else(|| StoreError::Internal("inconsistent wiki vault byte usage".into()))?;
    if total > limits.max_vault_bytes() {
        return Err(StoreError::Invalid(format!(
            "wiki vault exceeds {} Markdown bytes",
            limits.max_vault_bytes()
        )));
    }
    Ok(total)
}

fn save_usage(c: &mut Conn<'_, '_>, board: BoardId, bytes: u64) -> Result<()> {
    c.exec(
        "INSERT INTO @.wiki_vault_usage(board_id,markdown_bytes) VALUES($1,$2) \
         ON CONFLICT(board_id) DO UPDATE SET markdown_bytes=excluded.markdown_bytes",
        &[&board.to_string(), &integer(bytes)?],
    )?;
    Ok(())
}

pub(in crate::store) fn create_wiki_page(
    m: &mut Mutation<'_, '_>,
    (board, path, markdown, limits): (BoardId, WikiPath, String, WikiLimits),
) -> Result<WikiPageHead> {
    authorize_write(m, board, "wiki.create")?;
    let id = WikiPageId::new();
    let markdown_bytes = check_page_bytes(markdown.len(), limits)?;
    let used = projected_usage(&mut m.c, board, markdown_bytes, 0, limits)?;
    let md_bytes = markdown.as_bytes();
    let result = m.c.guarded(
        "INSERT INTO @.wiki_pages(id,board_id,path,revision,markdown) VALUES($1,$2,$3,1,$4)",
        &[
            &id.to_string(),
            &board.to_string(),
            &path.as_str(),
            &md_bytes,
        ],
    )?;
    match result {
        Ok(1) => {}
        Ok(_) => {
            return Err(StoreError::Internal(
                "wiki page insert count unexpected".into(),
            ));
        }
        Err(e) if is_wiki_path_conflict(&e) => {
            return Err(StoreError::Conflict(ConflictReason::NameTaken));
        }
        Err(e) => return Err(error(e)),
    }
    save_usage(&mut m.c, board, used)?;
    m.emit(
        Some(board),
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

pub(in crate::store) fn update_wiki_page(
    m: &mut Mutation<'_, '_>,
    (board, page_id, expected, markdown, limits): (BoardId, WikiPageId, u64, String, WikiLimits),
) -> Result<WikiPageHead> {
    authorize_write(m, board, "wiki.update")?;
    edit(
        m,
        board,
        page_id,
        expected,
        Edit::Replace(&markdown),
        limits,
    )
}

pub(in crate::store) fn append_wiki_page(
    m: &mut Mutation<'_, '_>,
    (board, page_id, expected, suffix, limits): (BoardId, WikiPageId, u64, String, WikiLimits),
) -> Result<WikiPageHead> {
    authorize_write(m, board, "wiki.append")?;
    edit(m, board, page_id, expected, Edit::Append(&suffix), limits)
}

#[derive(Clone, Copy)]
enum Edit<'a> {
    Replace(&'a str),
    Append(&'a str),
}

fn edit(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    id: WikiPageId,
    expected: u64,
    edit: Edit<'_>,
    limits: WikiLimits,
) -> Result<WikiPageHead> {
    let page_str = id.to_string();
    let board_str = board.to_string();
    let row =
        m.c.opt(
            "SELECT path, revision FROM @.wiki_pages WHERE board_id=$1 AND id=$2",
            &[&board_str, &page_str],
        )?
        .ok_or(PAGE_NOT_FOUND)?;
    let path = WikiPath::parse(col::<&str>(&row, 0)?).map_err(invalid)?;
    let current = unsigned(col(&row, 1)?)?;
    if current != expected {
        return Err(StoreError::Conflict(ConflictReason::WikiRevisionMismatch {
            current_revision: current,
        }));
    }
    let markdown: Cow<'_, str> = match edit {
        Edit::Replace(text) => Cow::Borrowed(text),
        Edit::Append(suffix) => {
            let row = m.c.row(
                "SELECT markdown FROM @.wiki_pages WHERE id=$1",
                &[&page_str],
            )?;
            let current_bytes: Vec<u8> = col(&row, 0)?;
            let mut text = String::from_utf8(current_bytes).map_err(invalid)?;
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
    // `WikiLimits::new` enforces `max_prior_revisions >= 1`, so `cutoff_revision`
    // is strictly less than `current` and the newly archived `current` row is
    // never pruned by the DELETE below.
    let max_prior = u64::from(limits.max_prior_revisions());
    let cutoff_revision = current.saturating_sub(max_prior);
    let cutoff = integer(cutoff_revision)?;
    let pruned_row = m.c.row(
        "SELECT COALESCE(SUM(octet_length(markdown)),0) FROM @.wiki_revisions \
         WHERE page_id=$1 AND revision<=$2",
        &[&page_str, &cutoff],
    )?;
    let pruned = unsigned(col::<i64>(&pruned_row, 0)?)?;
    let markdown_bytes = check_page_bytes(markdown.len(), limits)?;
    let used = projected_usage(&mut m.c, board, markdown_bytes, pruned, limits)?;
    m.c.exec(
        "INSERT INTO @.wiki_revisions(page_id,revision,markdown) \
         SELECT id,revision,markdown FROM @.wiki_pages WHERE id=$1",
        &[&page_str],
    )?;
    let md_bytes = markdown.as_bytes();
    m.c.exec(
        "UPDATE @.wiki_pages SET revision=$1,markdown=$2 WHERE id=$3",
        &[&integer(revision)?, &md_bytes, &page_str],
    )?;
    m.c.exec(
        "DELETE FROM @.wiki_revisions WHERE page_id=$1 AND revision<=$2",
        &[&page_str, &cutoff],
    )?;
    save_usage(&mut m.c, board, used)?;
    m.emit(
        Some(board),
        EventBody::WikiPageUpdated {
            page_id: id,
            revision,
        },
    )?;
    Ok(WikiPageHead { id, path, revision })
}

fn ensure_board(c: &mut Conn<'_, '_>, board: BoardId) -> Result<()> {
    let _: Board = c.data("boards", board, "board")?;
    Ok(())
}

fn authorize_wiki_read(
    c: &mut Conn<'_, '_>,
    grants_only: bool,
    actor: &ActorRef,
    board: BoardId,
) -> Result<()> {
    if grants_only {
        if let Some(agent) = actor.id() {
            hosted::board(c, &BoardRef::Id(board), agent)?;
        } else {
            ensure_board(c, board)?;
        }
    } else {
        ensure_board(c, board)?;
    }
    Ok(())
}

pub(in crate::store) fn read_wiki_page(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    grants_only: bool,
    actor: &ActorRef,
    board: BoardId,
    path: &WikiPath,
) -> Result<Snapshot<WikiPage>> {
    authorize_wiki_read(c, grants_only, actor, board)?;
    let row = c
        .opt(
            "SELECT id, revision, markdown FROM @.wiki_pages \
             WHERE board_id=$1 AND pg_catalog.left(path, 256)=pg_catalog.left($2, 256) AND path=$2",
            &[&board.to_string(), &path.as_str()],
        )?
        .ok_or(PAGE_NOT_FOUND)?;
    let id: WikiPageId = col::<&str>(&row, 0)?.parse().map_err(invalid)?;
    let revision = unsigned(col(&row, 1)?)?;
    let markdown = String::from_utf8(col::<Vec<u8>>(&row, 2)?).map_err(invalid)?;
    let cursor = db::head(c, store)?;
    Ok(Snapshot {
        value: WikiPage {
            head: WikiPageHead {
                id,
                path: path.clone(),
                revision,
            },
            markdown,
        },
        cursor,
    })
}

pub(in crate::store) fn list_wiki_pages(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    grants_only: bool,
    actor: &ActorRef,
    board: BoardId,
    request: &PageRequest,
) -> Result<Page<WikiPageHead>> {
    authorize_wiki_read(c, grants_only, actor, board)?;
    let invalid_token = || StoreError::Invalid("invalid wiki page token".into());
    let after = match token::<WikiPageId>(request).map_err(|_| invalid_token())? {
        None => String::new(),
        Some(id) => {
            let path_row = c
                .opt(
                    "SELECT path FROM @.wiki_pages WHERE board_id=$1 AND id=$2",
                    &[&board.to_string(), &id.to_string()],
                )?
                .ok_or_else(invalid_token)?;
            col::<String>(&path_row, 0)?
        }
    };
    let rows = c.rows(
        "SELECT id, path, revision FROM @.wiki_pages \
         WHERE board_id=$1 AND path COLLATE \"C\">$2 ORDER BY path COLLATE \"C\" LIMIT $3",
        &[&board.to_string(), &after, &i64::from(request.limit + 1)],
    )?;
    let pages = rows
        .iter()
        .map(|row| {
            let id: WikiPageId = col::<&str>(row, 0)?.parse().map_err(invalid)?;
            let path = WikiPath::parse(col::<&str>(row, 1)?).map_err(invalid)?;
            let revision = unsigned(col(row, 2)?)?;
            Ok(WikiPageHead { id, path, revision })
        })
        .collect::<Result<Vec<_>>>()?;
    page(pages, request, db::head(c, store)?, |p| p.id)
}

pub(in crate::store) fn list_wiki_revisions(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    grants_only: bool,
    actor: &ActorRef,
    board: BoardId,
    page_id: WikiPageId,
) -> Result<Snapshot<Vec<WikiRevision>>> {
    authorize_wiki_read(c, grants_only, actor, board)?;
    let page_str = page_id.to_string();
    let board_str = board.to_string();
    if !c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.wiki_pages WHERE board_id=$1 AND id=$2)",
        &[&board_str, &page_str],
    )? {
        return Err(PAGE_NOT_FOUND);
    }
    let rows = c.rows(
        "SELECT revision, markdown FROM @.wiki_revisions \
         WHERE page_id=$1 ORDER BY revision DESC",
        &[&page_str],
    )?;
    let revisions = rows
        .iter()
        .map(|row| {
            let revision = unsigned(col(row, 0)?)?;
            let markdown = String::from_utf8(col::<Vec<u8>>(row, 1)?).map_err(invalid)?;
            Ok(WikiRevision { revision, markdown })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Snapshot {
        value: revisions,
        cursor: db::head(c, store)?,
    })
}
