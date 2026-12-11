//! Reference checks for one hosted agent dispatch. The writer rechecks every
//! resolved target with the mutation, including when the write finds a replay.

use board_core::{AgentId, AttachmentId, BoardId, BoardRef, CommentId, ItemId, ItemRef};
use std::{cell::RefCell, future::Future};

/// The primary target of a request, before resolution.
#[derive(Debug, Clone)]
pub enum Target {
    /// The board of a create or board-scoped claim.
    Board(BoardRef),
    /// The board of a membership administration request.
    AdminBoard(BoardRef),
    /// The item targeted by a mutation.
    Item(ItemRef),
    /// Both endpoints of an item relation.
    Relation(ItemRef, ItemRef),
    /// An item and the destination of a board move.
    Move(ItemRef, BoardRef),
    /// The item containing a comment targeted by a mutation.
    Comment(CommentId),
    /// The item containing an attachment targeted by a mutation.
    Attachment(AttachmentId),
}

/// Exact reference bindings used to prepare a mutation.
#[derive(Debug, Clone, Default)]
pub struct References {
    /// Boards resolved before the mutation.
    pub boards: Vec<(BoardRef, BoardId)>,
    /// Items resolved before the mutation.
    pub items: Vec<(ItemRef, ItemId)>,
}

struct Scope {
    agent: AgentId,
    target: Option<Target>,
    references: RefCell<References>,
}

tokio::task_local! { static SCOPE: Scope; }

/// Runs one hosted dispatch without spawning or sharing its reference bindings.
pub async fn run<F: Future>(agent: AgentId, target: Option<Target>, future: F) -> F::Output {
    SCOPE
        .scope(
            Scope {
                agent,
                target,
                references: RefCell::default(),
            },
            future,
        )
        .await
}

/// The hosted agent for the current dispatch, if one is active.
pub fn agent() -> Option<AgentId> {
    SCOPE.try_with(|scope| scope.agent).ok()
}

/// The request's primary target for a replay before resolution.
pub fn target() -> Option<Target> {
    SCOPE.try_with(|scope| scope.target.clone()).ok().flatten()
}

/// Copies the bindings before handing the work to the writer thread.
pub fn references() -> References {
    SCOPE
        .try_with(|scope| scope.references.borrow().clone())
        .unwrap_or_default()
}

/// Records a board binding for the write transaction to recheck.
pub fn record_board(reference: BoardRef, board: BoardId) {
    let _ = SCOPE.try_with(|scope| {
        scope
            .references
            .borrow_mut()
            .boards
            .push((reference, board));
    });
}

/// Records an item binding for the write transaction to recheck.
pub fn record_item(reference: ItemRef, item: ItemId) {
    let _ = SCOPE.try_with(|scope| scope.references.borrow_mut().items.push((reference, item)));
}
