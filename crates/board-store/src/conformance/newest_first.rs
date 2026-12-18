//! Newest-first lists: the comments and the history of an item, read in
//! descending order.
//!
//! - the order is the exact reverse of the forward read, with the same
//!   content, also for items with the same timestamp
//! - the pages chain to older items, once each. The walk is live: each page
//!   reads the rows that exist when it runs, below its token.
//! - `since` stays the lower bound of the history
//! - a token of the other order is refused, and so is a token that another
//!   read, another item or another `since` made

use std::sync::Arc;

use board_core::{
    ActivitySince, CommentBody, CommentId, CommentKind, Cursor, EventKind, ItemId, PageRequest,
    input::Precondition,
};

use super::{CaseResult, context, make_board, make_item};
use crate::{Store, StoreError};

fn internal(error: impl std::fmt::Display) -> StoreError {
    StoreError::Internal(error.to_string())
}

fn all() -> CaseResult<PageRequest> {
    Ok(PageRequest::new(Some(500), None)?)
}

fn small(after: Option<board_core::PageToken>) -> CaseResult<PageRequest> {
    Ok(PageRequest::new(Some(3), after)?)
}

/// Adds a comment; its id and the cursor after the write.
async fn comment(
    store: &Arc<dyn Store>,
    item: ItemId,
    now: i64,
) -> CaseResult<(CommentId, Cursor)> {
    let written = store
        .add_comment(
            &context(store.as_ref(), now).await?,
            item,
            CommentBody::parse(&format!("note at {now}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    Ok((written.value.comment.id, written.cursor))
}

/// Comments and history, newest first.
pub async fn newest_first_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "newest-first", 1).await?;
    let item = make_item(&store, board.board.id, None, "Busy item", 2)
        .await?
        .item
        .id;
    // Seven comments. The third, the fourth and the fifth have the same
    // timestamp, so the first page of three ends inside the tie.
    let mut after_third = None;
    for (n, now) in [10, 20, 30, 30, 30, 50, 60].into_iter().enumerate() {
        let (_, cursor) = comment(&store, item, now).await?;
        if n == 2 {
            after_third = Some(cursor);
        }
    }

    // The comments: the newest-first list is the forward list, reversed.
    let forward = store.list_comments(item, all()?).await?.items;
    let newest = store.list_comments_newest_first(item, all()?).await?.items;
    let mut reversed = forward.clone();
    reversed.reverse();
    if forward.len() != 7 || newest != reversed {
        return Err(internal(format!(
            "comments: newest first {:?} is not the reverse of {:?}",
            newest.iter().map(|c| c.id).collect::<Vec<_>>(),
            forward.iter().map(|c| c.id).collect::<Vec<_>>()
        )));
    }

    // The pages chain to older comments, once each, and the last has no token.
    let mut seen = Vec::new();
    let mut sizes = Vec::new();
    let mut token = None;
    let mut ended = false;
    for _ in 0..=forward.len() {
        let page = store
            .list_comments_newest_first(item, small(token)?)
            .await?;
        sizes.push(page.items.len());
        seen.extend(page.items.iter().map(|c| c.id));
        token = page.next;
        if token.is_none() {
            ended = true;
            break;
        }
    }
    if !ended {
        return Err(internal(
            "comment pages: the token did not end within one page per comment",
        ));
    }
    let want: Vec<CommentId> = reversed.iter().map(|c| c.id).collect();
    if seen != want || sizes != [3, 3, 1] {
        return Err(internal(format!(
            "comment pages: {seen:?} in {sizes:?}, want {want:?} in [3, 3, 1]"
        )));
    }

    // The walk is live: each page reads the rows that exist when it runs, below its token.
    let first = store.list_comments_newest_first(item, small(None)?).await?;
    let (newcomer, _) = comment(&store, item, 70).await?;
    let second = store
        .list_comments_newest_first(item, small(first.next.clone())?)
        .await?;
    let got: Vec<CommentId> = second.items.iter().map(|c| c.id).collect();
    if got != want[3..6] || got.contains(&newcomer) {
        return Err(internal(format!(
            "after a write between pages: {got:?}, want {:?}",
            &want[3..6]
        )));
    }
    let fresh = store.list_comments_newest_first(item, small(None)?).await?;
    if fresh.items.first().map(|c| c.id) != Some(newcomer) {
        return Err(internal("the newest comment is not first"));
    }

    // An item without comments: an empty page and no token.
    let empty = make_item(&store, board.board.id, None, "Quiet item", 80)
        .await?
        .item
        .id;
    let page = store.list_comments_newest_first(empty, all()?).await?;
    if !page.items.is_empty() || page.next.is_some() {
        return Err(internal("an item without comments is not an empty page"));
    }

    // The history: the same, with `since` as the lower bound.
    let history = store.item_history(item, all()?).await?;
    let mut history_reversed: Vec<_> = history.items.iter().map(|e| e.seq).collect();
    history_reversed.reverse();
    let newest_history = store.item_history_newest_first(item, None, all()?).await?;
    let got: Vec<_> = newest_history.items.iter().map(|e| e.seq).collect();
    if history.items.len() < 9 || got != history_reversed {
        return Err(internal(format!(
            "history: newest first {got:?} is not the reverse of the forward list"
        )));
    }
    let mut seen = Vec::new();
    let mut token = None;
    let mut ended = false;
    for _ in 0..=history.items.len() {
        let page = store
            .item_history_newest_first(item, None, small(token)?)
            .await?;
        seen.extend(page.items.iter().map(|e| e.seq));
        token = page.next;
        if token.is_none() {
            ended = true;
            break;
        }
    }
    if !ended {
        return Err(internal(
            "history pages: the token did not end within one page per event",
        ));
    }
    if seen != history_reversed {
        return Err(internal(format!(
            "history pages: {seen:?}, want {history_reversed:?}"
        )));
    }
    let since = after_third.ok_or_else(|| internal("no cursor of the third comment"))?;
    let forward_since = store
        .item_history_since(item, Some(ActivitySince::Cursor(since)), all()?)
        .await?;
    let newest_since = store
        .item_history_newest_first(item, Some(ActivitySince::Cursor(since)), all()?)
        .await?;
    let mut forward_seqs: Vec<_> = forward_since.items.iter().map(|e| e.seq).collect();
    forward_seqs.reverse();
    let newest_seqs: Vec<_> = newest_since.items.iter().map(|e| e.seq).collect();
    if forward_seqs.is_empty() || newest_seqs != forward_seqs {
        return Err(internal(format!(
            "history since a cursor: {newest_seqs:?}, want {forward_seqs:?}"
        )));
    }
    if newest_since.items.iter().any(|e| e.seq <= since.seq) {
        return Err(internal("an event at or before `since` is in the list"));
    }
    // The same bounds page by page: `since` is sent again with each token, so
    // no page reaches an event at or before it.
    let mut paged = Vec::new();
    let mut pages = 0;
    let mut token = None;
    let mut ended = false;
    for _ in 0..=forward_seqs.len() {
        let page = store
            .item_history_newest_first(item, Some(ActivitySince::Cursor(since)), small(token)?)
            .await?;
        pages += 1;
        paged.extend(page.items.iter().map(|e| e.seq));
        token = page.next;
        if token.is_none() {
            ended = true;
            break;
        }
    }
    if !ended || pages < 2 || paged != forward_seqs {
        return Err(internal(format!(
            "history since a cursor, by page: {paged:?} in {pages} pages (ended: {ended}), want {forward_seqs:?}"
        )));
    }
    // The history of the newest comment: the last event is the comment.
    if newest_history.items.first().map(|e| e.body.kind()) != Some(EventKind::CommentAdded) {
        return Err(internal("the newest event is not the new comment"));
    }

    // A page token is bound to its read, its item and its `since`: a token
    // that another read, item or `since` made is refused.
    let other = make_item(&store, board.board.id, None, "Other item", 90)
        .await?
        .item
        .id;
    for now in [91, 92, 93] {
        comment(&store, other, now).await?;
    }
    let two = || PageRequest::new(Some(2), None);
    let comment_token = store.list_comments_newest_first(item, two()?).await?.next;
    let history_token = store
        .item_history_newest_first(item, None, two()?)
        .await?
        .next;
    let cursor_token = store
        .item_history_newest_first(item, Some(ActivitySince::Cursor(since)), two()?)
        .await?
        .next;
    let time = board_core::Timestamp(0);
    let time_token = store
        .item_history_newest_first(item, Some(ActivitySince::Timestamp(time)), two()?)
        .await?
        .next;
    if comment_token.is_none()
        || history_token.is_none()
        || cursor_token.is_none()
        || time_token.is_none()
    {
        return Err(internal("a first page of two has no token"));
    }
    for (what, refused) in [
        (
            "a comment token of one item, on another item",
            store
                .list_comments_newest_first(other, small(comment_token.clone())?)
                .await
                .map(|_| ()),
        ),
        (
            "a history token of one item, on another item",
            store
                .item_history_newest_first(other, None, small(history_token.clone())?)
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a cursor, with another cursor",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Cursor(newest_history.cursor)),
                    small(cursor_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a time, with another time",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Timestamp(board_core::Timestamp(1))),
                    small(time_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a cursor, with only the store id changed",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Cursor(board_core::Cursor {
                        store_id: board_core::StoreId::new(),
                        ..since
                    })),
                    small(cursor_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a cursor, with only the tag changed",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Cursor(board_core::Cursor {
                        tag: board_core::EventTag(since.tag.0 ^ 1),
                        ..since
                    })),
                    small(cursor_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a cursor, with a time",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Timestamp(time)),
                    small(cursor_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a history token with a cursor, without a since",
            store
                .item_history_newest_first(item, None, small(cursor_token.clone())?)
                .await
                .map(|_| ()),
        ),
        (
            "a history token without a since, with a cursor",
            store
                .item_history_newest_first(
                    item,
                    Some(ActivitySince::Cursor(since)),
                    small(history_token.clone())?,
                )
                .await
                .map(|_| ()),
        ),
        (
            "a comment token, on the history read",
            store
                .item_history_newest_first(item, None, small(comment_token.clone())?)
                .await
                .map(|_| ()),
        ),
        (
            "a history token, on the comments read",
            store
                .list_comments_newest_first(item, small(history_token.clone())?)
                .await
                .map(|_| ()),
        ),
    ] {
        if !matches!(refused, Err(StoreError::Invalid(_))) {
            return Err(internal(format!("{what}: {refused:?}")));
        }
    }

    // A token of the other order is refused, in both reads and both ways.
    let forward_page = store
        .list_comments(item, PageRequest::new(Some(2), None)?)
        .await?;
    let newest_page = store
        .list_comments_newest_first(item, PageRequest::new(Some(2), None)?)
        .await?;
    let forward_history = store
        .item_history(item, PageRequest::new(Some(2), None)?)
        .await?;
    let newest_history_page = store
        .item_history_newest_first(item, None, PageRequest::new(Some(2), None)?)
        .await?;
    for (what, refused) in [
        (
            "a forward comment token, newest first",
            store
                .list_comments_newest_first(item, small(forward_page.next)?)
                .await
                .map(|_| ()),
        ),
        (
            "a newest-first comment token, forward",
            store
                .list_comments(item, small(newest_page.next)?)
                .await
                .map(|_| ()),
        ),
        (
            "a forward history token, newest first",
            store
                .item_history_newest_first(item, None, small(forward_history.next)?)
                .await
                .map(|_| ()),
        ),
        (
            "a newest-first history token, forward",
            store
                .item_history(item, small(newest_history_page.next)?)
                .await
                .map(|_| ()),
        ),
    ] {
        if !matches!(refused, Err(StoreError::Invalid(_))) {
            return Err(internal(format!("{what}: {refused:?}")));
        }
    }
    Ok(())
}
