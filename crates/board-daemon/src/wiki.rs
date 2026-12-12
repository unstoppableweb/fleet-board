use board_core::{
    BoardId, BoardRef, ConflictReason, Fingerprint, IdempotencyKey, Surface, Timestamp, WikiPath,
    id::WikiPageId,
};
use board_protocol::{ApiError, wiki::WikiWriteResult};
use board_store::{Idempotency, StoreError, WriteCtx, write_scope};

use crate::{Authenticated, Board, board::token_refused, map_store_error};

/// The page and revision addressed by a wiki write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WikiWriteTarget {
    /// Create a page at an unused path.
    Create(WikiPath),
    /// Replace the page's full content at the expected revision.
    Replace(WikiPageId, u64),
    /// Append exact text at the expected revision.
    Append(WikiPageId, u64),
}

impl Board {
    /// Writes raw Markdown after transport validation. The Store checks access,
    /// the revision, and any retry key in the same transaction as the edit.
    pub async fn write_wiki(
        &self,
        auth: &Authenticated,
        board: BoardId,
        target: WikiWriteTarget,
        markdown: String,
        key: Option<IdempotencyKey>,
        surface: Surface,
    ) -> Result<WikiWriteResult, ApiError> {
        let method = match target {
            WikiWriteTarget::Create(_) => "wiki.create",
            WikiWriteTarget::Replace(_, _) => "wiki.update",
            WikiWriteTarget::Append(_, _) => "wiki.append",
        };
        if let WikiWriteTarget::Create(path) = &target
            && board_core::holds_token(path.as_str())
        {
            return Err(token_refused(method, "wiki.path"));
        }
        if board_core::holds_token(markdown.trim()) {
            return Err(token_refused(method, "wiki.markdown"));
        }
        if key
            .as_ref()
            .is_some_and(|key| board_core::holds_token(key.as_str()))
        {
            return Err(token_refused(method, "idempotency_key"));
        }
        let context = WriteCtx {
            actor: auth.actor(),
            now: Timestamp::now(),
            idempotency: key.map(|key| Idempotency {
                key,
                method: method.into(),
                fingerprint: Fingerprint::from_bytes([0; 32]),
            }),
            surface: Some(surface),
        };
        let store = self.store();
        let limits = self.wiki_limits();
        let member = self.hosted_read_member(&context.actor);
        let write = match target {
            WikiWriteTarget::Create(path) => {
                store.create_wiki_page(&context, board, path, markdown, limits)
            }
            WikiWriteTarget::Replace(page, revision) => {
                store.update_wiki_page(&context, board, page, revision, markdown, limits)
            }
            WikiWriteTarget::Append(page, revision) => {
                store.append_wiki_page(&context, board, page, revision, markdown, limits)
            }
        };
        let written = if let Some(member) = member {
            write_scope::run(
                member,
                method,
                write_scope::Target::Board(BoardRef::Id(board)),
                write,
            )
            .await
        } else {
            write.await
        }
        .map_err(|error| match error {
            StoreError::TokenInText { field } => token_refused(method, field),
            StoreError::Conflict(ConflictReason::NotAMember { .. }) if member.is_some() => {
                ApiError::not_found("board not found")
            }
            error => map_store_error(error),
        })?;
        Ok(WikiWriteResult {
            id: written.value.id,
            revision: written.value.revision,
            cursor: written.cursor,
            replayed: written.replayed,
        })
    }
}
