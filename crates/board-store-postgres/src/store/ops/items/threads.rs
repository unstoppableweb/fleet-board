//! Comment threads, as in the SQLite store: the replies of one root
//! comment, and the resolution of a root. A resolve or a reopen changes
//! the root's row only, and writes its one event in the same
//! transaction.

use board_core::{
    AgentId, BoardId, Comment, CommentId, EventBody, ItemDetail, ItemRef, Page, PageRequest,
    StoreId,
};
use board_store::{StoreError, ThreadChanged};

use super::{comment_edits::hydrate_reactions, emit, member, member_item};
use crate::store::{
    Conn, Mutation, Result,
    db::{encode, head, invalid},
    ops::{page, token},
};

/// Refuses a reply, and names the root that it belongs to.
fn root_of(root: &Comment) -> Result<()> {
    match root.reply_to {
        Some(actual) => Err(StoreError::Invalid(format!(
            "thread id must name a root comment; root is {actual}"
        ))),
        None => Ok(()),
    }
}

/// The replies to one root comment in creation order, keyset-paged by
/// `(created_at, id)`. A hosted reader must be a member of the item's
/// board, else the comment is missing.
pub(in crate::store) fn thread(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (root_id, reader): (CommentId, Option<AgentId>),
    request: &PageRequest,
) -> Result<Page<Comment>> {
    let root: Comment = c.data("comments", root_id, "comment")?;
    if let Some(reader) = reader {
        member_item(c, &ItemRef::Id(root.item_id), reader).map_err(|error| match error {
            StoreError::NotFound { .. } => StoreError::NotFound { what: "comment" },
            error => error,
        })?;
    }
    root_of(&root)?;
    let after: Option<(i64, String)> = token(request)?;
    let (at, id) = after.unwrap_or((i64::MIN, String::new()));
    let mut rows: Vec<Comment> = c.datas(
        "SELECT data FROM @.comments WHERE item_id=$1 AND reply_to=$2 \
         AND (created_at,id)>($3::int8,$4::text) ORDER BY created_at,id LIMIT $5",
        &[
            &root.item_id.to_string(),
            &root_id.to_string(),
            &at,
            &id,
            &(i64::from(request.limit) + 1),
        ],
    )?;
    super::attachments::hydrate_comments(c, &mut rows)?;
    hydrate_reactions(c, &mut rows)?;
    let cursor = head(c, store)?;
    page(rows, request, cursor, |comment: &Comment| {
        (comment.created_at.0, comment.id.to_string())
    })
}

/// The root and the board of its item, after the checks that resolve
/// and reopen share: a root (not a reply) of an item whose board the
/// actor has joined. In hosted mode a nonexistent comment normalizes
/// to the same missing-item error as an inaccessible one, so the two
/// are indistinguishable to the caller.
fn checked_root(m: &mut Mutation<'_, '_>, root_id: CommentId) -> Result<(Comment, BoardId)> {
    let root: Comment = m
        .c
        .data("comments", root_id, "comment")
        .map_err(|e| match e {
            StoreError::NotFound { .. } if m.admin_grants_only && !m.ctx.actor.is_local_admin() => {
                StoreError::NotFound { what: "item" }
            }
            e => e,
        })?;
    let item: ItemDetail = m.c.data("items", root.item_id, "item")?;
    member(m, item.card.board_id, "item")?;
    root_of(&root)?;
    Ok((root, item.card.board_id))
}

/// Resolves one root thread, optionally with a reply of it as the
/// answer. A resolved thread again changes nothing and writes no event.
pub(in crate::store) fn resolve_thread(
    m: &mut Mutation<'_, '_>,
    (root_id, answer): (CommentId, Option<CommentId>),
) -> Result<ThreadChanged> {
    let (mut root, board) = checked_root(m, root_id)?;
    if let Some(answer) = answer {
        let reply: Comment = m.c.data("comments", answer, "comment")?;
        if reply.item_id != root.item_id {
            // In hosted mode a comment from an inaccessible board
            // normalizes to a missing comment.
            if m.admin_grants_only && !m.ctx.actor.is_local_admin() {
                let reply_item: ItemDetail = m.c.data("items", reply.item_id, "item")?;
                member(m, reply_item.card.board_id, "comment")?;
            }
            return Err(invalid(format!(
                "answer comment {answer} is not a reply in thread {}",
                root.id
            )));
        }
        if reply.reply_to != Some(root.id) {
            return Err(invalid(format!(
                "answer comment {answer} is not a reply in thread {}",
                root.id
            )));
        }
    }
    if root.resolved_at.is_some() {
        super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut root))?;
        return Ok(ThreadChanged {
            root,
            changed: Some(false),
        });
    }
    root.resolved_at = Some(m.ctx.now);
    root.resolved_by = m.ctx.actor.as_agent().cloned();
    root.resolved_by_comment = answer;
    m.c.exec(
        "UPDATE @.comments SET resolved_at=$2,resolved_by=$3,resolved_by_comment=$4,data=$5 \
         WHERE id=$1",
        &[
            &root.id.to_string(),
            &m.ctx.now.0,
            &root.resolved_by.as_ref().map(|agent| agent.id.to_string()),
            &answer.map(|answer| answer.to_string()),
            &encode(&root)?,
        ],
    )?;
    // Stored JSON keeps attachments empty; hydrate the result and event.
    super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut root))?;
    let body = EventBody::ThreadResolved { root: root.clone() };
    emit(m, board, root.item_id, body)?;
    Ok(ThreadChanged {
        root,
        changed: Some(true),
    })
}

/// Reopens one resolved root thread. An open thread again changes
/// nothing and writes no event.
pub(in crate::store) fn reopen_thread(
    m: &mut Mutation<'_, '_>,
    root_id: CommentId,
) -> Result<ThreadChanged> {
    let (mut root, board) = checked_root(m, root_id)?;
    if root.resolved_at.is_none() {
        super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut root))?;
        return Ok(ThreadChanged {
            root,
            changed: Some(false),
        });
    }
    root.resolved_at = None;
    root.resolved_by = None;
    root.resolved_by_comment = None;
    m.c.exec(
        "UPDATE @.comments SET resolved_at=NULL,resolved_by=NULL,resolved_by_comment=NULL,\
         data=$2 WHERE id=$1",
        &[&root.id.to_string(), &encode(&root)?],
    )?;
    // Stored JSON keeps attachments empty; hydrate the result and event.
    super::attachments::hydrate_comments(&mut m.c, std::slice::from_mut(&mut root))?;
    let body = EventBody::ThreadReopened { root: root.clone() };
    emit(m, board, root.item_id, body)?;
    Ok(ThreadChanged {
        root,
        changed: Some(true),
    })
}
