//! The hosted write scope for board targets, as in the SQLite store: the
//! targets of a dispatch are checked again in the write transaction, and a
//! keyed result keeps the proof of access, so its replay is refused when
//! the caller does not hold that access. Item targets and the items that a request
//! resolved are checked for the member, and a keyed replay checks them again.

use board_core::{AgentId, BoardId, BoardRef, CommentId, ConflictReason, ItemId, ItemRef};
use board_store::{
    ForbiddenReason, StoreError, StoredResult, WriteCtx,
    write_scope::{Scope, Target},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Conn, Result,
    db::{col, decode, encode, invalid},
    ops,
};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof {
    boards: Vec<(BoardId, bool)>,
    named: Vec<BoardId>,
    items: Vec<ItemId>,
    /// Dependency endpoints with their boards.
    #[serde(default)]
    ends: Vec<(BoardId, ItemId)>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    hosted_scope: Proof,
    payload: Value,
}

/// The prefix that marks a PostgreSQL hosted ledger.
const LEDGER: &str = "hosted:";

fn has_envelope(value: &Value) -> bool {
    value.get("hosted_scope").is_some() && value.get("payload").is_some()
}

pub(super) fn redact_result(
    stored: &str,
    redact: impl FnOnce(&mut Value) -> Result<bool>,
) -> Result<Option<String>> {
    let raw = stored.strip_prefix(LEDGER);
    let mut value: Value = decode(raw.unwrap_or(stored))?;
    let payload = if has_envelope(&value) {
        &mut value["payload"]
    } else {
        &mut value
    };
    if !redact(payload)? {
        return Ok(None);
    }
    let encoded = encode(&value)?;
    Ok(Some(if raw.is_some() {
        format!("{LEDGER}{encoded}")
    } else {
        encoded
    }))
}

fn scoped_result_required() -> StoreError {
    StoreError::Internal("stored result needs the hosted scope".into())
}

/// Plain results reserve the hosted envelope used by legacy ledgers.
pub(super) fn remember_plain(payload: &Value) -> Result<String> {
    if has_envelope(payload) {
        return Err(scoped_result_required());
    }
    encode(payload)
}

/// Plain lookup and replay accept results without a hosted proof.
pub(crate) fn plain(stored: &str) -> Result<Value> {
    if stored.starts_with(LEDGER) {
        return Err(scoped_result_required());
    }
    let value: Value = decode(stored)?;
    if has_envelope(&value) {
        return Err(scoped_result_required());
    }
    Ok(value)
}

fn ledger(stored: &str) -> Option<Ledger> {
    let raw = stored.strip_prefix(LEDGER).unwrap_or(stored);
    let ledger: Ledger = decode(raw).ok()?;
    let proof = &ledger.hosted_scope;
    proof
        .named
        .iter()
        .all(|named| proof.boards.iter().any(|(board, _)| board == named))
        .then_some(ledger)
}

/// An outsider sees a missing board or item, never a membership conflict.
fn hidden_as(what: &'static str, error: StoreError) -> StoreError {
    match error {
        StoreError::NotFound { .. } | StoreError::Conflict(ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what }
        }
        error => error,
    }
}

fn hidden(error: StoreError) -> StoreError {
    hidden_as("board", error)
}

fn exists(c: &mut Conn<'_, '_>, table: &str, id: &str) -> Result<bool> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM @.{table} WHERE id=$1)");
    c.flag(&sql, &[&id])
}

/// Filters a write refusal by board membership. Retryable errors from
/// the check go to the caller. Other check failures give a generic reply,
/// including checks in an aborted transaction.
pub(crate) fn error(c: &mut Conn<'_, '_>, member: AgentId, error: StoreError) -> StoreError {
    let board = match &error {
        StoreError::Conflict(ConflictReason::StorageFull { limit, .. }) => {
            // Hide the storage use across all boards.
            return StoreError::Conflict(ConflictReason::StorageFull {
                used: None,
                limit: *limit,
            });
        }
        StoreError::Conflict(
            ConflictReason::SlugReserved { board }
            | ConflictReason::LastAdmin { board }
            | ConflictReason::NotAMember { board }
            | ConflictReason::BoardMismatch { board, .. }
            | ConflictReason::WikiVaultNotEmpty { board, .. },
        )
        | StoreError::Forbidden(
            ForbiddenReason::AdminRequired { board }
            | ForbiddenReason::AttachmentRemoval { board }
            | ForbiddenReason::CommentDeleteRequired { board }
            | ForbiddenReason::ProposedOwnerNotMember { board },
        ) => *board,
        StoreError::Conflict(
            ConflictReason::VersionMismatch { .. }
            | ConflictReason::InstructionsVersionMismatch { .. }
            | ConflictReason::BoardAppearanceMismatch
            | ConflictReason::BoardOrderChanged
            | ConflictReason::StatusMismatch { .. }
            | ConflictReason::AlreadyOwned { .. }
            | ConflictReason::OwnerMismatch { .. }
            | ConflictReason::ItemDone
            | ConflictReason::InboxFull { .. }
            | ConflictReason::WaitCleared
            | ConflictReason::WaitExists { .. }
            | ConflictReason::AmbiguousWait { .. }
            | ConflictReason::TooManyWaits { .. }
            | ConflictReason::IdempotencyKeyReused
            | ConflictReason::KeyExists { .. }
            | ConflictReason::DependencyCycle { .. }
            | ConflictReason::DuplicateChain { .. }
            | ConflictReason::DuplicateStatus
            | ConflictReason::TooManyRelations { .. }
            | ConflictReason::MarkDuplicateRequired { .. }
            | ConflictReason::NotEmpty { .. }
            | ConflictReason::QuotaExceeded { .. }
            | ConflictReason::TooManyAttachments { .. }
            | ConflictReason::LastStatus
            | ConflictReason::HasChildren { .. }
            | ConflictReason::NoStatusInCategory { .. }
            | ConflictReason::HasTasks { .. }
            | ConflictReason::MilestoneInUse { .. }
            | ConflictReason::MilestoneLimit { .. }
            | ConflictReason::MilestoneOrderChanged
            | ConflictReason::TaskProjectChanged
            | ConflictReason::SlugTaken
            | ConflictReason::TooManyAliases { .. }
            | ConflictReason::NameTaken
            | ConflictReason::OwnerOnly { .. }
            | ConflictReason::CommentDeleted
            | ConflictReason::RevisionMismatch { .. }
            | ConflictReason::WikiRevisionMismatch { .. }
            | ConflictReason::WaitContextOtherItem
            | ConflictReason::Unknown,
        )
        | StoreError::Forbidden(
            ForbiddenReason::MembershipGrantRequired
            | ForbiddenReason::WaitTargetOnly
            | ForbiddenReason::WaitClearRequiresForce { .. }
            | ForbiddenReason::MoveBoardSource { .. }
            | ForbiddenReason::AuthorRequired
            | ForbiddenReason::StructuredAnswer
            | ForbiddenReason::UrgentSenderRequired
            | ForbiddenReason::Unknown,
        )
        | StoreError::Unauthorized
        | StoreError::NotFound { .. }
        | StoreError::LocalAdminRequired
        | StoreError::Invalid(_)
        | StoreError::TokenInText { .. }
        | StoreError::SnapshotRequired
        | StoreError::Unavailable(_)
        | StoreError::WriteOutcomeUnknown
        | StoreError::SchemaMismatch(_)
        | StoreError::Unsupported(_)
        | StoreError::QueryBudget(_)
        | StoreError::QueryBusy(_)
        | StoreError::Internal(_) => return error,
    };
    match (ops::require_member(c, board, member), error) {
        (Ok(()), error) => error,
        (
            Err(
                check @ (StoreError::Unavailable(_)
                | StoreError::QueryBusy(_)
                | StoreError::QueryBudget(_)),
            ),
            _,
        ) => check,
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
        Target::Item(item, comment) => bind_item(c, member, item, *comment, &mut proof)?,
        Target::Relation(item, other) => {
            bind_item(c, member, item, None, &mut proof)?;
            bind_item(c, member, other, None, &mut proof)?;
        }
        Target::Move(item, board) => {
            bind_item(c, member, item, None, &mut proof)?;
            bind(c, member, board, false, &mut proof)?;
        }
        Target::Comment(comment, secondary) => {
            let item = ItemRef::Id(parent(c, "comments", &comment.to_string())?);
            bind_item(c, member, &item, *secondary, &mut proof)?;
        }
        Target::Attachment(attachment) => {
            let item = ItemRef::Id(parent(c, "attachments", &attachment.to_string())?);
            bind_item(c, member, &item, None, &mut proof)?;
        }
    }
    bind_references(c, member, scope, None, &mut proof)?;
    Ok(proof)
}

fn bind_references(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    scope: &Scope,
    deleted_project_saved: Option<&Proof>,
    proof: &mut Proof,
) -> Result<()> {
    let references = scope.references();
    for (reference, id) in references.boards {
        if board(c, &reference, member)? != id {
            return Err(StoreError::NotFound { what: "board" });
        }
        proof.boards.push((id, false));
    }
    for (reference, id) in references.items {
        match ops::items::member_item(c, &reference, member) {
            Ok(found) if found == id => bind_item(c, member, &reference, None, proof)?,
            Ok(_) => return Err(item_missing()),
            Err(StoreError::NotFound { .. })
                if deleted_project_saved.is_some_and(|saved| {
                    matches!(id, ItemId::Project(_)) && saved.items.contains(&id)
                }) && !exists(c, "items", &id.to_string())? =>
            {
                if let ItemRef::Number(board, _) | ItemRef::Key(board, _) = &reference {
                    bind(c, member, board, false, proof).map_err(|e| hidden_as("item", e))?;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn authorize_milestone_replay(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    scope: &Scope,
    saved: &Proof,
) -> Result<Proof> {
    let Target::Relation(task, project) = &scope.target else {
        return authorize(c, member, scope);
    };
    let mut proof = Proof::default();
    bind_item(c, member, task, None, &mut proof)?;
    match bind_item(c, member, project, None, &mut proof) {
        Ok(()) => {}
        Err(StoreError::NotFound { .. }) => {
            let deleted = match project {
                ItemRef::Id(id @ ItemId::Project(_)) => {
                    saved.items.contains(id) && !exists(c, "items", &id.to_string())?
                }
                ItemRef::Number(board, _) | ItemRef::Key(board, _) => {
                    bind(c, member, board, false, &mut proof).map_err(|e| hidden_as("item", e))?;
                    let proj = saved
                        .items
                        .iter()
                        .find(|id| matches!(id, ItemId::Project(_)));
                    match proj {
                        Some(id) => !exists(c, "items", &id.to_string())?,
                        None => false,
                    }
                }
                ItemRef::Id(ItemId::Task(_)) => false,
            };
            if !deleted {
                return Err(item_missing());
            }
        }
        Err(error) => return Err(error),
    }
    bind_references(c, member, scope, Some(saved), &mut proof)?;
    Ok(proof)
}

fn item_missing() -> StoreError {
    StoreError::NotFound { what: "item" }
}

/// Checks a dependency endpoint of a saved proof in one statement that
/// always reads all three facts: the member holds the recorded board, the
/// item exists and the member holds the item's current board. Every failure
/// is the same missing item, and a replay runs the same statements for each
/// failure. A fresh dependency write runs different statements for a missing
/// item and for a board that the member does not hold.
fn endpoint_held(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    (board, item): (BoardId, ItemId),
) -> Result<()> {
    let row = c.row(
        "SELECT EXISTS(SELECT 1 FROM @.board_members WHERE board_id=$1 AND agent_id=$3), \
         EXISTS(SELECT 1 FROM @.items WHERE id=$2), \
         EXISTS(SELECT 1 FROM @.items i JOIN @.board_members b ON b.board_id=i.board_id \
         WHERE i.id=$2 AND b.agent_id=$3)",
        &[&board.to_string(), &item.to_string(), &member.to_string()],
    )?;
    let facts = [
        col::<bool>(&row, 0)?,
        col::<bool>(&row, 1)?,
        col::<bool>(&row, 2)?,
    ];
    if facts.iter().all(|fact| *fact) {
        Ok(())
    } else {
        Err(item_missing())
    }
}

/// The item of a comment or an attachment.
fn parent(c: &mut Conn<'_, '_>, table: &str, id: &str) -> Result<ItemId> {
    let sql = format!("SELECT item_id FROM @.{table} WHERE id=$1");
    let row = c.opt(&sql, &[&id])?.ok_or_else(item_missing)?;
    col::<&str>(&row, 0)?.parse().map_err(invalid)
}

/// Checks an item target for the member: the item (and a comment on it),
/// the board that its reference names and the item's own board.
fn bind_item(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    item: &ItemRef,
    comment: Option<CommentId>,
    proof: &mut Proof,
) -> Result<()> {
    let id = ops::items::member_item(c, item, member)?;
    if let Some(comment) = comment
        && parent(c, "comments", &comment.to_string())? != id
    {
        return Err(item_missing());
    }
    if let ItemRef::Number(board, _) | ItemRef::Key(board, _) = item {
        bind(c, member, board, false, proof)?;
    }
    let row = c.row(
        "SELECT board_id FROM @.items WHERE id=$1",
        &[&id.to_string()],
    )?;
    proof
        .boards
        .push((col::<&str>(&row, 0)?.parse().map_err(invalid)?, false));
    if !proof.items.contains(&id) {
        proof.items.push(id);
    }
    Ok(())
}

/// Whether `member` holds `board`.
fn holds(c: &mut Conn<'_, '_>, member: AgentId, board: &str) -> Result<bool> {
    match ops::require_member(c, board.parse().map_err(invalid)?, member) {
        Ok(()) => Ok(true),
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. })) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The item references of a result: a key, and the paths of the board
/// that it records and of the item that it names.
type Refs<'a> = &'a [(&'a str, (&'a str, &'a str))];

/// Whether `member` holds the board that a reference records and the
/// current board of its `item`; `None` without an item.
fn shown(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    item: Option<&str>,
    recorded: Option<&str>,
) -> Result<Option<bool>> {
    let Some(item) = item else {
        return Ok(None);
    };
    let row = c.opt("SELECT board_id FROM @.items WHERE id=$1", &[&item])?;
    let current = row.map(|row| col::<String>(&row, 0)).transpose()?;
    let mut shown = current.is_some();
    for board in recorded.into_iter().chain(current.as_deref()) {
        shown = shown && holds(c, member, board)?;
    }
    Ok(Some(shown))
}

/// The item and the recorded board at the paths `(board, id)` of `value`.
fn at<'v>(value: &'v Value, (board, id): (&str, &str)) -> (Option<&'v str>, Option<&'v str>) {
    let text = |path| value.pointer(path).and_then(Value::as_str);
    (text(id), text(board))
}

/// Sets each reference of `refs` to null when `member` does not hold the
/// board that it records or the current board of its item.
fn keep(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    map: &mut serde_json::Map<String, Value>,
    refs: Refs<'_>,
) -> Result<()> {
    for &(key, paths) in refs {
        let Some(reference) = map.get(key) else {
            continue;
        };
        let (item, recorded) = at(reference, paths);
        if shown(c, member, item, recorded)? == Some(false) {
            map.insert(key.into(), Value::Null);
        }
    }
    Ok(())
}

/// Keeps the entries of the list at `key` whose references at `paths` are
/// all shown.
fn filter(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    (map, key): (&mut serde_json::Map<String, Value>, &str),
    paths: &[(&str, &str)],
) -> Result<()> {
    let Some(Value::Array(list)) = map.get_mut(key) else {
        return Ok(());
    };
    for entry in std::mem::take(list) {
        let mut all = true;
        for &path in paths {
            let (item, recorded) = at(&entry, path);
            all = all && shown(c, member, item, recorded)? == Some(true);
        }
        if all {
            list.push(entry);
        }
    }
    Ok(())
}

const NESTED_CARDS: [&str; 2] = ["item", "canonical"];

/// Returns the card ID if the member holds its recorded and current boards.
fn visible_card<'a>(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    map: &'a serde_json::Map<String, Value>,
) -> Result<Option<&'a str>> {
    let id = map
        .get("id")
        .and_then(Value::as_str)
        .filter(|_| map.contains_key("status_id"));
    let Some(id) = id else {
        return Ok(None);
    };
    let recorded = map.get("board_id").and_then(Value::as_str);
    if shown(c, member, Some(id), recorded)? != Some(true) {
        return Err(item_missing());
    }
    Ok(Some(id))
}

/// Sets the visible card's canonical and dependency counts from the live
/// item. Keeps the canonical and parent only while the member holds their
/// recorded and current boards.
fn card(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    map: &mut serde_json::Map<String, Value>,
    replayed: bool,
) -> Result<()> {
    let Some(id) = visible_card(c, member, map)?.map(str::to_owned) else {
        return Ok(());
    };
    if replayed {
        let saved_project = map
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let project_visible = match saved_project.as_deref() {
            Some(project) => shown(c, member, Some(project), None)? == Some(true),
            None => false,
        };
        if !project_visible {
            map.remove("project_id");
        }
        match (saved_project.as_deref(), map.get_mut("milestone")) {
            (Some(project), Some(Value::Object(ms))) if project_visible => {
                if let Some(mid) = ms.get("id").and_then(Value::as_str)
                    && let Some(row) = c.opt(
                        "SELECT name FROM @.project_milestones WHERE id=$1 AND project_id=$2",
                        &[&mid, &project],
                    )?
                {
                    ms.insert("name".into(), Value::String(col::<String>(&row, 0)?));
                }
            }
            (Some(project), Some(Value::Object(_))) if !exists(c, "items", project)? => {}
            _ => {
                map.remove("milestone");
            }
        }
    }
    let sql = "SELECT (card::jsonb->'duplicate_of')::text FROM @.items WHERE id=$1";
    if let Some(row) = c.opt(sql, &[&id])? {
        let live = col::<Option<String>>(&row, 0)?
            .map(|text| decode(&text))
            .transpose()?;
        map.insert("duplicate_of".into(), live.unwrap_or(Value::Null));
    }
    let (count, open) =
        ops::items::dependency_counts(c, id.parse().map_err(invalid)?, Some(member))?;
    for (key, value) in [("dep_count", count), ("open_deps", open)] {
        match count {
            0 => map.remove(key),
            _ => map.insert(key.into(), value.into()),
        };
    }
    keep(
        c,
        member,
        map,
        &[
            ("duplicate_of", ("/board_id", "/id")),
            ("parent_id", ("/-", "")),
        ],
    )
}

/// Drops what a hosted result names outside the member's grants, as the
/// SQLite gate does, at the positions where an item write's result holds
/// item references: the result as a card, its `item` and `canonical`
/// cards, the dependents of a duplicate mark, its cleared duplicate
/// relation with the dependency transfers that it records, and the
/// cleared project and parent of a board move. No other part of a result
/// is read.
pub(crate) fn project(
    c: &mut Conn<'_, '_>,
    member: AgentId,
    value: &mut Value,
    replayed: bool,
) -> Result<()> {
    let Value::Object(map) = value else {
        return Ok(());
    };
    card(c, member, map, replayed)?;
    for key in NESTED_CARDS {
        if let Some(Value::Object(inner)) = map.get_mut(key) {
            card(c, member, inner, replayed)?;
        }
    }
    filter(c, member, (map, "repointed"), &[("/board_id", "/id")])?;
    let skipped = (&mut *map, "not_repointed");
    filter(c, member, skipped, &[("/item/board_id", "/item/id")])?;
    if let Some(Value::Object(cleared)) = map.get_mut("cleared_relation") {
        let ends = [
            ("/dependent/board_id", "/dependent/id"),
            ("/to/board_id", "/to/id"),
        ];
        filter(c, member, (cleared, "repointed"), &ends)?;
    }
    keep(
        c,
        member,
        map,
        &[("cleared_relation", ("/canonical/board_id", "/canonical/id"))],
    )?;
    if let Some(Value::Object(cleared)) = map.get_mut("cleared") {
        let refs = [
            ("project", ("/board/id", "/id")),
            ("parent", ("/board/id", "/id")),
        ];
        keep(c, member, cleared, &refs)?;
    }
    Ok(())
}

/// The board grants and the dependency endpoints that a write checked.
pub(crate) type Checked = (Vec<(BoardId, bool)>, Vec<(BoardId, ItemId)>);

/// The stored form of a keyed hosted result: the payload and its proof.
/// The proof of a duplicate mark holds both of its tasks.
pub(crate) fn remember(
    mut proof: Proof,
    (checked_boards, checked_ends): Checked,
    (method, payload): (&str, Value),
) -> Result<String> {
    for grant in checked_boards {
        if !proof.boards.contains(&grant) {
            proof.boards.push(grant);
        }
    }
    for end in checked_ends {
        if !proof.ends.contains(&end) {
            proof.ends.push(end);
        }
    }
    let ends = ["/item/id", "/canonical/id"];
    for path in ends.into_iter().filter(|_| method == "mark_duplicate") {
        let id = payload.pointer(path).and_then(Value::as_str);
        let id: ItemId = id
            .ok_or_else(scoped_result_required)?
            .parse()
            .map_err(invalid)?;
        if !proof.items.contains(&id) {
            proof.items.push(id);
        }
    }
    let ledger = Ledger {
        hosted_scope: proof,
        payload,
    };
    Ok(format!("{LEDGER}{}", encode(&ledger)?))
}

fn data_free_delete(method: &str, payload: &Value) -> bool {
    fn placeholder(attachment: &board_core::Attachment) -> bool {
        let mut safe = attachment.clone();
        safe.redact_file_metadata();
        safe == *attachment
    }
    match method {
        "delete_board" | "delete_item" => payload.is_u64(),
        "delete_project_milestone" => {
            serde_json::from_value::<board_core::MilestoneId>(payload.clone()).is_ok()
        }
        "delete_attachment" => serde_json::from_value::<board_core::Attachment>(payload.clone())
            .is_ok_and(|attachment| placeholder(&attachment)),
        "delete_comment" => serde_json::from_value::<board_store::CommentDeleted>(payload.clone())
            .is_ok_and(|reply| {
                let comment = &reply.comment;
                comment.is_deleted()
                    && comment.body.as_str() == board_core::DELETED_COMMENT_TEXT
                    && comment.mentions.is_empty()
                    && comment.structured.is_none()
                    && comment.attachments.is_empty()
                    && reply.removed_attachments.iter().all(placeholder)
            }),
        _ => false,
    }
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
    let what = if matches!(
        method,
        "create_project_milestone"
            | "rename_project_milestone"
            | "reorder_project_milestones"
            | "delete_project_milestone"
            | "set_task_milestone"
    ) {
        "item"
    } else {
        "board"
    };
    // The first write freed the alias that a matched retry names. The retry
    // checks the boards of the saved proof and does not resolve the alias.
    // A matched retry of a write that removes its own target checks the
    // saved proof and does not resolve the target again.
    let removed = matches!(
        method,
        "release_board_alias"
            | "delete_item"
            | "delete_board"
            | "delete_attachment"
            | "delete_comment"
            | "delete_project_milestone"
    );
    let deleted_project_ok = matched && method == "set_task_milestone";
    let (mut saved, current) = if deleted_project_ok {
        let saved = ledger(col(&row, 2)?).ok_or(StoreError::NotFound { what })?;
        let current = authorize_milestone_replay(c, member, scope, &saved.hosted_scope)?;
        (saved, Some(current))
    } else {
        let current = if matched && removed {
            None
        } else {
            Some(authorize(c, member, scope)?)
        };
        // A result written without a hosted scope has no proof: refused.
        let saved = ledger(col(&row, 2)?).ok_or(StoreError::NotFound { what })?;
        (saved, current)
    };
    // A keyed create's proof holds the item that it created, and a keyed
    // claim-next's proof the item that it claimed or moved: a retry that
    // resolves the item by its key matches, and the grant check below
    // covers that item too.
    let created = method == "create_item"
        && saved.payload.get("created").and_then(Value::as_bool) == Some(true);
    if (created || matches!(method, "claim_next_task" | "claim_next_owned_task"))
        && let Some(item) = saved.payload.pointer("/item/id").and_then(Value::as_str)
    {
        saved
            .hosted_scope
            .items
            .push(item.parse().map_err(invalid)?);
    }
    if matched
        && let Some(current) = &current
        && !current
            .named
            .iter()
            .all(|board| saved.hosted_scope.named.contains(board))
    {
        return Err(StoreError::NotFound { what });
    }
    if matched
        && let Some(current) = &current
        && !current
            .items
            .iter()
            .all(|item| saved.hosted_scope.items.contains(item))
    {
        return Err(item_missing());
    }
    let data_free = matched && data_free_delete(method, &saved.payload);
    for (board, admin) in &saved.hosted_scope.boards {
        if data_free && !exists(c, "boards", &board.to_string())? {
            continue;
        }
        ops::require_member(c, *board, member).map_err(|e| hidden_as(what, e))?;
        if *admin {
            ops::require_board_admin(c, *board, member)?;
        }
    }
    // A dependency endpoint reads as a missing item when the caller does not
    // hold its recorded board or its current board.
    for end in &saved.hosted_scope.ends {
        endpoint_held(c, member, *end)?;
    }
    for item in &saved.hosted_scope.items {
        if (data_free || (deleted_project_ok && matches!(item, ItemId::Project(_))))
            && !exists(c, "items", &item.to_string())?
        {
            continue;
        }
        ops::items::member_item(c, &ItemRef::Id(*item), member)?;
    }
    if !matched {
        // Check access to the saved cards before reporting a key conflict.
        let cards = std::iter::once(&saved.payload).chain(
            NESTED_CARDS
                .into_iter()
                .filter_map(|key| saved.payload.get(key)),
        );
        for card in cards.filter_map(Value::as_object) {
            visible_card(c, member, card)?;
        }
        return Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused));
    }
    ops::items::check_replay(method, &saved.payload)?;
    project(c, member, &mut saved.payload, true)?;
    Ok(Some(StoredResult {
        erasure: if method == "delete_item" {
            Some(board_store::ErasureSource::Item(
                *saved.hosted_scope.items.first().ok_or_else(item_missing)?,
            ))
        } else {
            None
        },
        value: saved.payload,
        created_at: board_core::Timestamp(col(&row, 5)?),
        cursor: col::<&str>(&row, 3)?.parse().map_err(invalid)?,
        inbox_cursor: col::<Option<&str>>(&row, 4)?
            .map(|cursor| cursor.parse().map_err(invalid))
            .transpose()?,
    }))
}
