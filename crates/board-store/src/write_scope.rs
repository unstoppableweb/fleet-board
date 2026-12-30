//! Reference checks for one hosted agent dispatch. The writer rechecks every
//! resolved target with the mutation, including when the write finds a replay.

use crate::StoreError;
use board_core::{AgentId, AttachmentId, BoardId, BoardRef, CommentId, ItemId, ItemRef};
use std::{cell::RefCell, future::Future};

/// The primary target of a request, before resolution.
#[derive(Debug, Clone)]
pub enum Target {
    /// A mutation with no board target.
    Global,
    /// The board of a create or board-scoped claim.
    Board(BoardRef),
    /// The board of a membership administration request.
    AdminBoard(BoardRef),
    /// The item targeted by a mutation.
    Item(ItemRef, Option<CommentId>),
    /// Both endpoints of an item relation.
    Relation(ItemRef, ItemRef),
    /// An item and the destination of a board move.
    Move(ItemRef, BoardRef),
    /// The item containing a comment targeted by a mutation.
    Comment(CommentId, Option<CommentId>),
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

#[derive(Debug)]
pub struct Scope {
    agent: AgentId,
    /// Stable RPC method name.
    pub method: &'static str,
    /// Required resources before the mutation.
    pub target: Target,
    references: RefCell<References>,
}

tokio::task_local! { static SCOPE: Scope; }
tokio::task_local! { static SEEN: RefCell<References>; }

/// Runs `future` and returns the bindings that its hosted dispatch resolved,
/// as the dispatch authorized them. A write in a task that the request
/// spawns records none.
pub async fn collect<F: Future>(future: F) -> (F::Output, References) {
    SEEN.scope(RefCell::default(), async {
        let output = future.await;
        (output, SEEN.with(|seen| seen.borrow().clone()))
    })
    .await
}

/// Runs one hosted dispatch without spawning or sharing its reference bindings.
pub async fn run<F: Future>(
    agent: AgentId,
    method: &'static str,
    target: Target,
    future: F,
) -> F::Output {
    resume(
        Some(Scope {
            agent,
            method,
            target,
            references: RefCell::default(),
        }),
        future,
    )
    .await
}

/// Restores the captured request in a task that owns the work.
pub async fn resume<F: Future>(scope: Option<Scope>, future: F) -> F::Output {
    match scope {
        Some(scope) => SCOPE.scope(scope, future).await,
        None => future.await,
    }
}

/// Copies the request and exact bindings before handing off a write.
pub fn capture() -> Option<Scope> {
    SCOPE
        .try_with(|scope| Scope {
            agent: scope.agent,
            method: scope.method,
            target: scope.target.clone(),
            references: RefCell::new(scope.references()),
        })
        .ok()
}

/// The hosted agent for the current dispatch, if one is active.
pub fn agent() -> Option<AgentId> {
    SCOPE.try_with(|scope| scope.agent).ok()
}

/// Returns the error for a hosted agent job without a dispatch scope.
pub fn missing_scope() -> StoreError {
    StoreError::Internal("hosted agent write has no request scope".into())
}

impl Scope {
    pub fn replay_agent(&self, actor: &board_core::ActorRef) -> Result<AgentId, StoreError> {
        let member = match self.method {
            "favorite" | "unfavorite" | "set_board_order" => crate::personal_owner(actor)?,
            _ => actor.id().ok_or(StoreError::Unauthorized)?,
        };
        self.check_agent(member)?;
        Ok(member)
    }

    /// Checks that the captured request belongs to this actor.
    pub fn check_agent(&self, agent: AgentId) -> Result<(), StoreError> {
        if self.agent != agent {
            return Err(missing_scope());
        }
        Ok(())
    }

    /// Copies the resolved reference bindings.
    pub fn references(&self) -> References {
        self.references.borrow().clone()
    }
}

/// Records a board binding for the write transaction to recheck.
pub fn record_board(reference: BoardRef, board: BoardId) {
    let _ = SEEN.try_with(|seen| seen.borrow_mut().boards.push((reference.clone(), board)));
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
    let _ = SEEN.try_with(|seen| seen.borrow_mut().items.push((reference.clone(), item)));
    let _ = SCOPE.try_with(|scope| scope.references.borrow_mut().items.push((reference, item)));
}
