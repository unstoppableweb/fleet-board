//! The hosted write scope for board targets, as in the SQLite store: the
//! targets of a dispatch are checked again in the write transaction, and a
//! keyed result keeps the proof of access, so its replay is refused after
//! the caller lost that access. Item targets come with the items.

use board_core::{AgentId, BoardId, BoardRef, ConflictReason, ItemId};
use board_store::{
    ForbiddenReason, StoreError, StoredResult, WriteCtx,
    write_scope::{Scope, Target},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Conn, Result,
    db::{col, decode, deferred, encode, invalid},
    ops,
};

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Proof {
    boards: Vec<(BoardId, bool)>,
    named: Vec<BoardId>,
    items: Vec<ItemId>,
}

#[derive(Deserialize, Serialize)]
struct Ledger {
    hosted_scope: Proof,
    payload: Value,
}

/// The start of a stored hosted result. The text after it is the JSON
/// [`Ledger`]. A reader that decodes the whole column as JSON (the non-hosted
/// lookup, or an older build) refuses it, so it never returns the proof.
const LEDGER: &str = "hosted:";

/// A stored result for a reader with no hosted scope. A hosted result is
/// refused: the stored form is not JSON, and a bare JSON ledger (as an older
/// build stored it) has the proof.
pub(crate) fn plain(stored: &str) -> Result<Value> {
    let value: Value = decode(stored)?;
    if value.get("hosted_scope").is_some() && value.get("payload").is_some() {
        return Err(StoreError::Internal(
            "stored result needs the hosted scope".into(),
        ));
    }
    Ok(value)
}

/// An outsider sees a missing board, never a membership conflict.
fn hidden(error: StoreError) -> StoreError {
    match error {
        StoreError::NotFound { .. } | StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what: "board" }
        }
        error => error,
    }
}

/// What a refused write tells a member about a board it cannot see, as in
/// the SQLite store: a reserved slug is only taken, and a board conflict is
/// a missing item. A failed membership check (an aborted transaction too)
/// hides the board as well.
pub(crate) fn error(c: &mut Conn<'_, '_>, member: AgentId, error: StoreError) -> StoreError {
    let board = match &error {
        StoreError::Conflict(
            ConflictReason::SlugReserved { board }
            | ConflictReason::LastAdmin { board }
            | ConflictReason::NotAMember { board },
        )
        | StoreError::Forbidden(ForbiddenReason::AdminRequired { board }) => *board,
        _ => return error,
    };
    match (ops::require_member(c, board, member), error) {
        (Ok(()), error) => error,
        (Err(_), StoreError::Conflict(ConflictReason::SlugReserved { .. })) => {
            StoreError::Conflict(ConflictReason::SlugTaken)
        }
        (Err(_), _) => StoreError::NotFound { what: "item" },
    }
}

/// Resolves a board reference for a member only.
pub(crate) fn board(
    c: &mut Conn<'_, '_>,
    reference: &BoardRef,
    member: AgentId,
) -> Result<BoardId> {
    let board = ops::resolve_board(c, reference).map_err(hidden)?;
    ops::require_member(c, board, member).map_err(hidden)?;
    Ok(board)
}

fn bind(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    board: &BoardRef,
    admin: bool,
    proof: &mut Proof,
) -> Result<()> {
    let board = self::board(c, board, member)?;
    if admin {
        ops::require_board_admin(c, board, member)?;
    }
    proof.boards.push((board, admin));
    proof.named.push(board);
    Ok(())
}

/// Checks the dispatch target and every board resolved for it.
pub(crate) fn authorize(c: &mut Conn<'_, '_>, member: AgentId, scope: &Scope) -> Result<Proof> {
    let mut proof = Proof::default();
    match &scope.target {
        Target::Global => {}
        Target::Board(board) => bind(c, member, board, false, &mut proof)?,
        Target::AdminBoard(board) => bind(c, member, board, true, &mut proof)?,
        _ => return Err(deferred("hosted item targets")),
    }
    let references = scope.references();
    if !references.items.is_empty() {
        return Err(deferred("hosted item targets"));
    }
    for (reference, id) in references.boards {
        if board(c, &reference, member)? != id {
            return Err(StoreError::NotFound { what: "board" });
        }
        proof.boards.push((id, false));
    }
    Ok(proof)
}

/// The stored form of a keyed hosted result: the payload and its proof.
pub(crate) fn remember(
    mut proof: Proof,
    checked_boards: Vec<(BoardId, bool)>,
    payload: Value,
) -> Result<String> {
    for grant in checked_boards {
        if !proof.boards.contains(&grant) {
            proof.boards.push(grant);
        }
    }
    let ledger = Ledger {
        hosted_scope: proof,
        payload,
    };
    Ok(format!("{LEDGER}{}", encode(&ledger)?))
}

/// Replays a keyed result only while the caller still has the access that
/// the first write proved, checked in this transaction.
pub(crate) fn replay(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    ctx: &WriteCtx,
    scope: &Scope,
) -> Result<Option<StoredResult>> {
    let Some(identity) = &ctx.idempotency else {
        return Ok(None);
    };
    let Some(row) = super::ops::idempotency_row(c, member, &identity.key, ctx.now)? else {
        return Ok(None);
    };
    let method: &str = col(&row, 0)?;
    let matched =
        method == scope.method && col::<&str>(&row, 1)? == identity.fingerprint.to_string();
    // The first write freed the alias that a matched retry names. The retry
    // checks the boards of the saved proof and does not resolve the alias.
    let current = if matched && method == "release_board_alias" {
        None
    } else {
        Some(authorize(c, member, scope)?)
    };
    // A result written without a hosted scope has no proof: refused.
    let saved: Ledger = col::<&str>(&row, 2)?
        .strip_prefix(LEDGER)
        .and_then(|ledger| decode(ledger).ok())
        .ok_or(StoreError::NotFound { what: "board" })?;
    if matched
        && let Some(current) = &current
        && !current
            .named
            .iter()
            .all(|board| saved.hosted_scope.named.contains(board))
    {
        return Err(StoreError::NotFound { what: "board" });
    }
    for (board, admin) in &saved.hosted_scope.boards {
        ops::require_member(c, *board, member).map_err(hidden)?;
        if *admin {
            ops::require_board_admin(c, *board, member)?;
        }
    }
    if !matched {
        return Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused));
    }
    Ok(Some(StoredResult {
        erasure: None,
        value: saved.payload,
        cursor: col::<&str>(&row, 3)?.parse().map_err(invalid)?,
        inbox_cursor: col::<Option<&str>>(&row, 4)?
            .map(|cursor| cursor.parse().map_err(invalid))
            .transpose()?,
    }))
}
