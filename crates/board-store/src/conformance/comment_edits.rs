//! Comment edits, revisions, deletes and reactions, shared by every
//! backend. The delete cases are security boundaries: after a delete the
//! text is in no event payload, keyed result, notice, revision or mention.

use super::{
    AgentId, Arc, CaseResult, CommentBody, CommentKind, ConflictReason, EventBody, EventKind,
    PageRequest, Precondition, Seq, Store, StoreError, Timestamp, WriteCtx, context, context_as,
    make_board, make_item,
};
use crate::{ForbiddenReason, InboxFilter, ReactionTarget};
use board_core::{
    ActorRef, Comment, CommentId, DELETED_COMMENT_TEXT, Event, ItemChange, ItemId, MentionSource,
    ReactionName, SubscriptionLevel, Topic,
};

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

fn keyed(mut ctx: WriteCtx, key: &str, method: &str, fingerprint: u8) -> CaseResult<WriteCtx> {
    ctx.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse(key)?,
        method: method.to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([fingerprint; 32]),
    });
    Ok(ctx)
}

fn at(mut ctx: WriteCtx, now: i64) -> WriteCtx {
    ctx.now = Timestamp(now);
    ctx
}

fn local_admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

fn all() -> CaseResult<PageRequest> {
    Ok(PageRequest::new(Some(500), None)?)
}

async fn add(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    body: &str,
    reply_to: Option<CommentId>,
) -> CaseResult<Comment> {
    Ok(store
        .add_comment(
            ctx,
            item,
            CommentBody::parse(body)?,
            CommentKind::Comment,
            reply_to,
            Precondition::default(),
        )
        .await?
        .value
        .comment)
}

async fn edit(
    store: &dyn Store,
    ctx: &WriteCtx,
    comment: CommentId,
    body: &str,
    if_revision: Option<u64>,
) -> CaseResult<crate::Written<crate::CommentEdited>> {
    store
        .edit_comment(ctx, comment, CommentBody::parse(body)?, if_revision)
        .await
}

async fn history(store: &dyn Store, item: ItemId) -> CaseResult<Vec<Event>> {
    Ok(store.item_history(item, all()?).await?.items)
}

async fn comment_mentions(
    store: &dyn Store,
    agent: AgentId,
    comment: CommentId,
) -> CaseResult<usize> {
    Ok(store
        .mentions_of(agent, all()?)
        .await?
        .items
        .iter()
        .filter(|mention| {
            mention.source
                == MentionSource::Comment {
                    comment_id: comment,
                }
        })
        .count())
}

async fn notices(
    store: &dyn Store,
    agent: AgentId,
    topic: Topic,
    comment: CommentId,
) -> CaseResult<Vec<board_core::Message>> {
    Ok(store
        .list_inbox(
            agent,
            InboxFilter {
                topic: Some(topic),
                ..InboxFilter::default()
            },
            all()?,
        )
        .await?
        .items
        .into_iter()
        .filter(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(comment))
        })
        .collect())
}

fn text_of(value: &impl serde::Serialize) -> CaseResult<String> {
    serde_json::to_string(value).map_err(|error| StoreError::Internal(error.to_string()))
}

/// Edits are author-only, keep revisions, re-index mentions, honour
/// `if_revision`, and refuse a structured wait answer.
pub async fn comment_edit_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(edits(store, true, true)).await
}

/// The edit contract with inbox notices but without the final comment
/// delete check, for a store that serves edits and inbox fan-out while
/// comment deletion remains deferred.
#[doc(hidden)]
pub async fn comment_edit_without_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(edits(store, true, false)).await
}

/// The edit contract without inbox notice, structured answer and delete
/// checks, for a store that serves edits without inbox fan-out.
#[doc(hidden)]
pub async fn comment_edit_without_inbox_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(edits(store, false, false)).await
}

async fn edits(store: Arc<dyn Store>, inbox: bool, deletes: bool) -> CaseResult {
    let author = context_as(store.as_ref(), "edit-author", 100).await?;
    let member = context_as(store.as_ref(), "edit-member", 100).await?;
    let first = context_as(store.as_ref(), "edit-mention-x", 100).await?;
    let second = context_as(store.as_ref(), "edit-mention-y", 100).await?;
    let admin = context(store.as_ref(), 100).await?;
    let board = make_board(&store, "comment-edits", 100).await?.board;
    for agent in [&author, &member, &first, &second] {
        store.join_board(agent, board.id).await?;
    }
    let item = make_item(&store, board.id, None, "Edited comments", 101)
        .await?
        .item;
    let (first_id, second_id) = (actor_id(&first)?, actor_id(&second)?);
    let comment = add(
        store.as_ref(),
        &at(author.clone(), 110),
        item.id,
        "First text @edit-mention-x",
        None,
    )
    .await?;
    assert_eq!(comment.revision, 0);
    assert_eq!(comment.edited_at, None);
    assert_eq!(
        comment_mentions(store.as_ref(), first_id, comment.id).await?,
        1
    );

    // C1, C6: the edit saves the old text, notifies the new mention once
    // (also on a keyed replay) and stops counting the removed one.
    let keyed_edit = keyed(at(author.clone(), 120), "edit-one", "edit_comment", 1)?;
    let edited = edit(
        store.as_ref(),
        &keyed_edit,
        comment.id,
        "Second text @edit-mention-y",
        Some(0),
    )
    .await?;
    assert!(!edited.replayed);
    assert_eq!(edited.value.comment.revision, 1);
    assert_eq!(edited.value.comment.edited_at, Some(Timestamp(120)));
    assert_eq!(
        edited.value.comment.body.as_str(),
        "Second text @edit-mention-y"
    );
    // The edit, then the new mention's auto-subscription.
    let kinds = edited
        .events
        .iter()
        .map(|event| event.body.kind())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![EventKind::CommentEdited, EventKind::SubscribersChanged]
    );
    let event = &edited.events[0];
    match &event.body {
        EventBody::CommentEdited {
            comment: payload,
            revision: 1,
            changes: Some(changes),
        } => {
            assert_eq!(payload.body.as_str(), "Second text @edit-mention-y");
            assert!(changes.iter().any(|change| matches!(change,
                ItemChange::Mentions { added, removed, .. }
                    if added.iter().any(|agent| agent.id == second_id)
                        && removed.iter().any(|agent| agent.id == first_id))));
        }
        other => {
            return Err(StoreError::Internal(format!(
                "unexpected edit event {other:?}"
            )));
        }
    }
    assert!(
        !text_of(event.as_ref())?.contains("First text"),
        "comment_edited never carries the replaced text"
    );
    let replay = edit(
        store.as_ref(),
        &keyed_edit,
        comment.id,
        "Second text @edit-mention-y",
        Some(0),
    )
    .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events, Vec::new());
    if inbox {
        assert_eq!(
            notices(store.as_ref(), second_id, Topic::Mentioned, comment.id)
                .await?
                .len(),
            1,
            "an added mention is notified once"
        );
        // The newly auto-subscribed agent gets exactly the mention
        // notice; the subscription change fires no additional notice.
        assert_eq!(
            store
                .list_inbox(second_id, InboxFilter::default(), all()?)
                .await?
                .items
                .len(),
            1,
            "one notice for the newly subscribed mention, no subscription duplicate"
        );
    }
    assert_eq!(
        comment_mentions(store.as_ref(), first_id, comment.id).await?,
        0
    );
    assert_eq!(
        comment_mentions(store.as_ref(), second_id, comment.id).await?,
        1
    );

    // `if_revision` refuses a stale edit; the same text is a no-op.
    edit(
        store.as_ref(),
        &at(author.clone(), 130),
        comment.id,
        "Third text",
        Some(1),
    )
    .await?;
    let stale = edit(
        store.as_ref(),
        &at(author.clone(), 131),
        comment.id,
        "Stale text",
        Some(1),
    )
    .await;
    assert!(matches!(
        stale,
        Err(StoreError::Conflict(ConflictReason::RevisionMismatch {
            current_revision: 2
        }))
    ));
    let head = store.head().await?;
    let same = edit(
        store.as_ref(),
        &at(author.clone(), 132),
        comment.id,
        "Third text",
        None,
    )
    .await?;
    assert_eq!(same.events, Vec::new());
    assert_eq!(same.value.comment.revision, 2);
    assert_eq!(store.head().await?, head);

    let revisions = store.list_comment_revisions(comment.id).await?.value;
    assert_eq!(
        revisions
            .iter()
            .map(|revision| (revision.revision, revision.body.as_str(), revision.at))
            .collect::<Vec<_>>(),
        vec![
            (1, "First text @edit-mention-x", Timestamp(110)),
            (2, "Second text @edit-mention-y", Timestamp(120)),
        ]
    );

    // C2: only the author edits; a board admin and the local administrator
    // are refused too.
    for ctx in [member.clone(), admin.clone(), local_admin(140)] {
        let refused = edit(store.as_ref(), &ctx, comment.id, "Not yours", None).await;
        assert!(
            matches!(
                refused,
                Err(StoreError::Forbidden(ForbiddenReason::AuthorRequired))
            ),
            "{refused:?}"
        );
    }

    // The newest 20 revisions stay.
    for index in 0..21 {
        edit(
            store.as_ref(),
            &at(author.clone(), 200 + index),
            comment.id,
            &format!("Text number {index}"),
            None,
        )
        .await?;
    }
    let revisions = store.list_comment_revisions(comment.id).await?.value;
    assert_eq!(revisions.len(), board_core::limits::MAX_COMMENT_REVISIONS);
    assert_eq!(revisions.first().map(|revision| revision.revision), Some(4));
    assert_eq!(revisions.last().map(|revision| revision.revision), Some(23));

    structured_answer_edit_contract(store.as_ref(), (board.id, item.id), inbox, deletes).await?;
    Ok(())
}

/// A structured wait answer cannot be edited, and its author can delete
/// it: the answer's text leaves every event and notice. The edit
/// refusal runs for all backends; the inbox and delete assertions run
/// only when `inbox` is true.
async fn structured_answer_edit_contract(
    store: &dyn Store,
    (board_id, item_id): (board_core::BoardId, ItemId),
    inbox: bool,
    deletes: bool,
) -> CaseResult {
    // C10: a structured wait answer cannot be edited; its author can delete it.
    let asker = context_as(store, "structured-wait-asker", 300).await?;
    let target = context_as(store, "structured-wait-target", 300).await?;
    for agent in [&asker, &target] {
        store.join_board(agent, board_id).await?;
    }
    // Capture the inbox cursor before the answer is created so that
    // inbox_after can find the answer notice. The cursor is only used
    // in the inbox assertions below, which are skipped when inbox is false.
    let asker_cursor = if inbox {
        Some(
            store
                .list_inbox(actor_id(&asker)?, InboxFilter::default(), all()?)
                .await?
                .cursor,
        )
    } else {
        None
    };
    let (questions, rendered) =
        board_core::render_wait_questions(super::inbox::structured_questions())?;
    let wait_id = store
        .set_waiting(
            &asker,
            item_id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let answer = store
        .answer_wait(
            &target,
            item_id,
            board_core::AnswerWait {
                wait: wait_id,
                answers: super::inbox::structured_answers(),
            },
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert!(answer.structured.is_some());
    let refused = edit(store, &target, answer.id, "Changed answer", None).await;
    assert!(matches!(
        refused,
        Err(StoreError::Forbidden(ForbiddenReason::StructuredAnswer))
    ));
    let Some(asker_cursor) = asker_cursor else {
        return Ok(());
    };
    let freeform = "The existing clients depend on the current shape.";
    // The private event that copies the answer, before the delete.
    let answer_notice = store
        .inbox_after(actor_id(&asker)?, &asker_cursor, 500)
        .await?
        .into_iter()
        .find(|event| {
            serde_json::to_string(event.as_ref()).is_ok_and(|text| text.contains(freeform))
        })
        .ok_or_else(|| StoreError::Internal("an inbox event copies the answer".into()))?;
    assert!(!answer_notice.redacted);
    if !deletes {
        return Ok(());
    }
    let deleted = store
        .delete_comment(&target, answer.id)
        .await?
        .value
        .comment;
    assert!(deleted.structured.is_none());
    // The waiting-on change that the answer cleared lost its answers, and
    // its event carries the redaction marker.
    let events = history(store, item_id).await?;
    let cleared = events
        .iter()
        .find(|event| {
            matches!(&event.body, EventBody::ItemUpdated { changes: Some(changes), .. }
                if changes.iter().any(|change| matches!(change,
                    ItemChange::WaitingOn { comment: Some(id), .. } if *id == answer.id)))
        })
        .ok_or(StoreError::NotFound {
            what: "wait-clear event",
        })?;
    assert!(cleared.redacted, "a rewritten waiting-on event is marked");
    let history = text_of(&history(store, item_id).await?)?;
    assert!(
        !history.contains(freeform),
        "a deleted answer's freeform text is in no event"
    );
    let asker_inbox = store
        .list_inbox(actor_id(&asker)?, InboxFilter::default(), all()?)
        .await?
        .items;
    assert!(
        !text_of(&asker_inbox)?.contains(freeform),
        "a deleted answer's freeform text is in no notice"
    );
    // The asker's inbox replay after an older cursor serves no answer text.
    let replay = store
        .inbox_after(actor_id(&asker)?, &asker_cursor, 500)
        .await?;
    assert!(
        replay.iter().any(|event| matches!(
            event.body,
            board_core::InboxEventBody::MessageReceived { .. }
        )),
        "the replay holds the wait-clear notice"
    );
    let replay = replay.iter().map(AsRef::as_ref).collect::<Vec<_>>();
    assert!(
        !text_of(&replay)?.contains(freeform),
        "a deleted answer's freeform text is in no inbox event"
    );
    // The rewritten private event carries the typed marker, with
    // its seq and tag unchanged; the events that were not rewritten have
    // none.
    let notice = replay
        .iter()
        .find(|event| event.seq == answer_notice.seq)
        .ok_or_else(|| StoreError::Internal("the replay holds the answer's notice".into()))?;
    assert!(notice.redacted, "a rewritten private event is marked");
    assert_eq!(notice.tag, answer_notice.tag);
    assert!(
        replay
            .iter()
            .filter(|event| event.seq != notice.seq)
            .all(|event| !event.redacted),
        "no other private event is marked"
    );
    Ok(())
}

/// A delete keeps a tombstone, removes the text from every stored copy
/// without changing any event's `seq`, kind or order, and follows the
/// author / board admin / local administrator rule.
pub async fn comment_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    const SECRET: &str = "sk-live-0123456789abcdefSECRET";
    let author = context_as(store.as_ref(), "delete-author", 100).await?;
    let member = context_as(store.as_ref(), "delete-member", 100).await?;
    let reactor = context_as(store.as_ref(), "delete-reactor", 100).await?;
    let mentioned = context_as(store.as_ref(), "delete-mentioned", 100).await?;
    let watcher = context_as(store.as_ref(), "delete-watcher", 100).await?;
    let admin = context(store.as_ref(), 100).await?;
    let board = make_board(&store, "comment-deletes", 100).await?.board;
    for agent in [&author, &member, &reactor, &mentioned, &watcher] {
        store.join_board(agent, board.id).await?;
    }
    let item = make_item(&store, board.id, None, "Deleted comments", 101)
        .await?
        .item;
    let watcher_id = actor_id(&watcher)?;
    let mentioned_id = actor_id(&mentioned)?;
    store
        .add_subscribers(
            &watcher,
            item.id,
            vec![watcher_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;

    // C4: a keyed comment with a secret, edited once, mentioned, reacted to
    // and notified.
    let keyed_add = keyed(at(author.clone(), 110), "secret-add", "add_comment", 2)?;
    let secret = store
        .add_comment(
            &keyed_add,
            item.id,
            CommentBody::parse(&format!("Token {SECRET} for @delete-mentioned"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    edit(
        store.as_ref(),
        &at(author.clone(), 111),
        secret.id,
        &format!("Edited token {SECRET} for @delete-mentioned"),
        None,
    )
    .await?;
    store
        .react(
            &at(reactor.clone(), 112),
            ReactionTarget {
                item: item.id,
                comment: Some(secret.id),
            },
            ReactionName::Eyes,
        )
        .await?;
    assert_ne!(
        notices(store.as_ref(), watcher_id, Topic::Comment, secret.id).await?,
        Vec::new()
    );
    assert_eq!(
        comment_mentions(store.as_ref(), mentioned_id, secret.id).await?,
        1
    );
    let count_before = store.get_item(item.id).await?.value.card.comment_count;
    let before = history(store.as_ref(), item.id).await?;
    assert!(text_of(&before)?.contains(SECRET));

    // C3: another member cannot delete.
    let refused = store.delete_comment(&member, secret.id).await;
    assert!(matches!(
        refused,
        Err(StoreError::Forbidden(ForbiddenReason::CommentDeleteRequired { board: id })) if id == board.id
    ));

    let deleted = store
        .delete_comment(&at(author.clone(), 120), secret.id)
        .await?;
    let tombstone = &deleted.value.comment;
    assert_eq!(tombstone.body.as_str(), DELETED_COMMENT_TEXT);
    assert_eq!(tombstone.deleted_at, Some(Timestamp(120)));
    assert_eq!(
        tombstone.deleted_by.as_ref().map(|agent| agent.id),
        Some(actor_id(&author)?)
    );
    assert_eq!(tombstone.mentions, Vec::new());
    assert_eq!(deleted.value.comment_count, count_before - 1);
    assert_eq!(
        deleted
            .events
            .iter()
            .map(|event| event.body.kind())
            .collect::<Vec<_>>(),
        vec![EventKind::CommentDeleted, EventKind::ItemCounters]
    );
    assert!(matches!(
        &deleted.events[0].body,
        EventBody::CommentDeleted { comment_id, deleted_by: Some(agent), at: Timestamp(120), .. }
            if *comment_id == secret.id && agent.id == actor_id(&author).unwrap_or(agent.id)
    ));
    assert!(
        !text_of(
            &deleted
                .events
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&Event>>()
        )?
        .contains(SECRET)
    );

    // The redaction keeps every event's seq, kind and order, and removes the
    // text from every payload.
    let after = history(store.as_ref(), item.id).await?;
    let shape = |events: &[Event]| -> Vec<(Seq, EventKind, Option<AgentId>, Timestamp)> {
        events
            .iter()
            .map(|event| (event.seq, event.body.kind(), event.actor, event.at))
            .collect()
    };
    assert_eq!(shape(&after[..before.len()]), shape(&before));
    // Every rewritten event carries the typed redaction marker; the others
    // do not.
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(
            new.redacted,
            text_of(old)?.contains(SECRET),
            "the marker of event {} ({})",
            new.seq.0,
            new.body.kind().as_str()
        );
    }
    assert!(
        !text_of(&after)?.contains(SECRET),
        "the secret is in no event"
    );
    for event in &after {
        if let EventBody::CommentAdded { comment, .. } | EventBody::CommentEdited { comment, .. } =
            &event.body
            && comment.id == secret.id
        {
            assert!(comment.redacted);
            assert_eq!(comment.body.as_str(), DELETED_COMMENT_TEXT);
            assert_eq!(comment.mentions, Vec::new());
        }
    }

    // A replay of the add key answers the tombstone, never the text.
    let replay = store
        .add_comment(
            &keyed_add,
            item.id,
            CommentBody::parse(&format!("Token {SECRET} for @delete-mentioned"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.value.comment.body.as_str(), DELETED_COMMENT_TEXT);
    assert!(replay.value.comment.is_deleted());

    // Revisions, mentions, reactions and notices hold no text.
    assert_eq!(
        store.list_comment_revisions(secret.id).await?.value,
        Vec::new()
    );
    assert_eq!(
        comment_mentions(store.as_ref(), mentioned_id, secret.id).await?,
        0
    );
    let target = ReactionTarget {
        item: item.id,
        comment: Some(secret.id),
    };
    assert_eq!(store.list_reactions(target).await?.value, Vec::new());
    for agent in [watcher_id, mentioned_id] {
        let inbox = store
            .list_inbox(agent, InboxFilter::default(), all()?)
            .await?
            .items;
        assert!(
            !text_of(&inbox)?.contains(SECRET),
            "the secret is in no notice"
        );
    }
    let quoted = notices(store.as_ref(), watcher_id, Topic::Comment, secret.id).await?;
    assert!(
        quoted
            .iter()
            .all(|message| message.body.as_str() == DELETED_COMMENT_TEXT)
    );
    let page = store.list_comments(item.id, all()?).await?.items;
    let listed = page
        .iter()
        .find(|comment| comment.id == secret.id)
        .ok_or(StoreError::NotFound { what: "tombstone" })?;
    assert!(listed.is_deleted());
    assert_eq!(listed.reactions, Vec::new());
    assert_eq!(&store.get_comment(secret.id).await?, listed);
    assert!(!text_of(&page)?.contains(SECRET));

    // An edit or a reaction on a tombstone conflicts; a second delete is a no-op.
    assert!(matches!(
        edit(store.as_ref(), &author, secret.id, "Back again", None).await,
        Err(StoreError::Conflict(ConflictReason::CommentDeleted))
    ));
    assert!(matches!(
        store.react(&reactor, target, ReactionName::PlusOne).await,
        Err(StoreError::Conflict(ConflictReason::CommentDeleted))
    ));
    let head = store.head().await?;
    let again = store.delete_comment(&author, secret.id).await?;
    assert_eq!(again.events, Vec::new());
    assert_eq!(store.head().await?, head);

    // C5: a deleted root keeps its replies; a board admin and the local
    // administrator can delete another agent's comment.
    let root = add(
        store.as_ref(),
        &at(author.clone(), 130),
        item.id,
        "Root text",
        None,
    )
    .await?;
    let first = add(
        store.as_ref(),
        &at(member.clone(), 131),
        item.id,
        "First reply",
        Some(root.id),
    )
    .await?;
    let second = add(
        store.as_ref(),
        &at(member.clone(), 132),
        item.id,
        "Second reply",
        Some(root.id),
    )
    .await?;
    assert_eq!(store.get_comment(first.id).await?, first);
    assert!(matches!(
        store.get_comment(board_core::CommentId::new()).await,
        Err(StoreError::NotFound { what: "comment" })
    ));
    store
        .delete_comment(&at(admin.clone(), 133), root.id)
        .await?;
    let replies = store.list_thread(root.id, all()?).await?.items;
    assert_eq!(
        replies.iter().map(|reply| reply.id).collect::<Vec<_>>(),
        vec![first.id, second.id]
    );
    let by_admin = store.delete_comment(&local_admin(134), second.id).await?;
    assert!(by_admin.value.comment.is_deleted());
    assert_eq!(by_admin.value.comment.deleted_by, None);
    assert!(matches!(
        &by_admin.events[0].body,
        EventBody::CommentDeleted { reply_to: Some(id), deleted_by: None, .. } if *id == root.id
    ));
    let listed = store.list_comments(item.id, all()?).await?.items;
    assert!(
        listed
            .iter()
            .any(|comment| comment.id == root.id && comment.is_deleted())
    );

    // A delete of the reply that resolved a thread succeeds; the thread stays
    // resolved and `resolved_by_comment` names the tombstone.
    let question = add(
        store.as_ref(),
        &at(author.clone(), 135),
        item.id,
        "Question",
        None,
    )
    .await?;
    let answer = add(
        store.as_ref(),
        &at(member.clone(), 136),
        item.id,
        "The answer",
        Some(question.id),
    )
    .await?;
    store
        .resolve_thread(&at(author.clone(), 137), question.id, Some(answer.id))
        .await?;
    store
        .delete_comment(&at(member.clone(), 138), answer.id)
        .await?;
    let listed = store.list_comments(item.id, all()?).await?.items;
    let resolved = listed
        .iter()
        .find(|comment| comment.id == question.id)
        .ok_or(StoreError::NotFound { what: "root" })?;
    assert!(resolved.resolved_at.is_some());
    assert_eq!(resolved.resolved_by_comment, Some(answer.id));
    assert!(
        listed
            .iter()
            .any(|comment| comment.id == answer.id && comment.is_deleted())
    );

    // Purge: the access rule of a delete; earlier texts go from revisions and
    // from every stored copy, and the current text stays.
    let purged = add(
        store.as_ref(),
        &at(author.clone(), 140),
        item.id,
        "Old secret one",
        None,
    )
    .await?;
    edit(
        store.as_ref(),
        &at(author.clone(), 141),
        purged.id,
        "Old secret two",
        None,
    )
    .await?;
    edit(
        store.as_ref(),
        &at(author.clone(), 142),
        purged.id,
        "Current text",
        None,
    )
    .await?;
    assert!(matches!(
        store.purge_comment_revisions(&member, purged.id).await,
        Err(StoreError::Forbidden(
            ForbiddenReason::CommentDeleteRequired { .. }
        ))
    ));
    let result = store
        .purge_comment_revisions(&at(author.clone(), 143), purged.id)
        .await?;
    assert_eq!(result.value, 2);
    assert!(matches!(
        result.events.as_slice(),
        [event] if matches!(&event.body, EventBody::CommentRevisionsPurged { comment_id, purged: 2, .. } if *comment_id == purged.id)
    ));
    assert_eq!(
        store.list_comment_revisions(purged.id).await?.value,
        Vec::new()
    );
    let events = history(store.as_ref(), item.id).await?;
    for event in &events {
        if let EventBody::CommentAdded { comment, .. } | EventBody::CommentEdited { comment, .. } =
            &event.body
            && comment.id == purged.id
        {
            // A purge marks the events of earlier texts, never the current one.
            assert_eq!(event.redacted, comment.body.as_str() != "Current text");
        }
    }
    let history = text_of(&events)?;
    assert!(!history.contains("Old secret"));
    assert!(history.contains("Current text"));
    let again = store.purge_comment_revisions(&author, purged.id).await?;
    assert_eq!(again.value, 0);
    assert_eq!(again.events, Vec::new());
    Ok(())
}

/// Reactions: the fixed names, one per (agent, target, name), no event on
/// a repeat, one `reaction` notice per (reactor, comment, name) to the
/// comment's author only, and none for a description.
pub async fn comment_reactions_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(reactions(store, true)).await
}

/// The reaction contract without its notice checks, for a store that
/// has no inbox yet.
#[doc(hidden)]
pub async fn comment_reactions_without_inbox_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(reactions(store, false)).await
}

async fn reactions(store: Arc<dyn Store>, inbox: bool) -> CaseResult {
    let author = context_as(store.as_ref(), "reaction-author", 100).await?;
    let reactor = context_as(store.as_ref(), "reaction-reactor", 100).await?;
    let outsider = context_as(store.as_ref(), "reaction-outsider", 100).await?;
    let board = make_board(&store, "comment-reactions", 100).await?.board;
    for agent in [&author, &reactor] {
        store.join_board(agent, board.id).await?;
    }
    let item = make_item(&store, board.id, None, "Reactions", 101)
        .await?
        .item;
    let other = make_item(&store, board.id, None, "Other item", 102)
        .await?
        .item;
    let author_id = actor_id(&author)?;
    let reactor_id = actor_id(&reactor)?;
    let comment = add(
        store.as_ref(),
        &at(author.clone(), 110),
        item.id,
        "React to me",
        None,
    )
    .await?;
    let target = ReactionTarget {
        item: item.id,
        comment: Some(comment.id),
    };

    // C8: one reaction_added, a repeat is a no-op, then one reaction_removed.
    let added = store
        .react(&at(reactor.clone(), 120), target, ReactionName::PlusOne)
        .await?;
    assert!(matches!(
        added.events.as_slice(),
        [event] if matches!(&event.body, EventBody::ReactionAdded { comment_id: Some(id), name: ReactionName::PlusOne, agent, .. }
            if *id == comment.id && agent.id == reactor_id)
    ));
    assert_eq!(added.value.len(), 1);
    assert_eq!(added.value[0].count, 1);
    let head = store.head().await?;
    let repeat = store
        .react(&at(reactor.clone(), 121), target, ReactionName::PlusOne)
        .await?;
    assert_eq!(repeat.events, Vec::new());
    assert_eq!(repeat.value, added.value);
    assert_eq!(store.head().await?, head);
    let removed = store
        .unreact(&at(reactor.clone(), 122), target, ReactionName::PlusOne)
        .await?;
    assert!(matches!(
        removed.events.as_slice(),
        [event] if matches!(&event.body, EventBody::ReactionRemoved { name: ReactionName::PlusOne, .. })
    ));
    assert_eq!(removed.value, Vec::new());
    assert_eq!(
        store
            .unreact(&at(reactor.clone(), 123), target, ReactionName::PlusOne)
            .await?
            .events,
        Vec::new()
    );
    assert!(matches!(
        store.react(&reactor, target, ReactionName::Unknown).await,
        Err(StoreError::Invalid(_))
    ));

    // C9: the author gets one notice per (reactor, comment, name), also after
    // an unreact and a new react, and none for its own reaction.
    store
        .react(&at(reactor.clone(), 124), target, ReactionName::PlusOne)
        .await?;
    store
        .react(&at(author.clone(), 125), target, ReactionName::PlusOne)
        .await?;
    if inbox {
        let reaction_notices =
            notices(store.as_ref(), author_id, Topic::Reaction, comment.id).await?;
        assert_eq!(reaction_notices.len(), 1);
        assert!(reaction_notices[0].body.as_str().contains("+1"));
        assert_eq!(
            notices(store.as_ref(), reactor_id, Topic::Reaction, comment.id).await?,
            Vec::new()
        );
    }

    // A description reaction notifies nobody.
    let description = ReactionTarget {
        item: item.id,
        comment: None,
    };
    let on_description = store
        .react(&at(reactor.clone(), 126), description, ReactionName::Eyes)
        .await?;
    assert!(matches!(
        on_description.events.as_slice(),
        [event] if matches!(&event.body, EventBody::ReactionAdded { comment_id: None, .. })
    ));
    if inbox {
        let received = store
            .list_inbox(
                author_id,
                InboxFilter {
                    topic: Some(Topic::Reaction),
                    ..InboxFilter::default()
                },
                all()?,
            )
            .await?
            .items;
        assert_eq!(received.len(), 1);
    }

    // Reads: the summary per name, oldest reactor first.
    let summary = store.list_reactions(target).await?.value;
    let reference = board_core::ItemRef::Id(item.id);
    let wrong_reference = board_core::ItemRef::Id(other.id);
    for id in [comment.id, board_core::CommentId::new()] {
        assert!(matches!(
            store
                .list_reactions_for_member(&wrong_reference, Some(id), author_id)
                .await,
            Err(StoreError::NotFound { what: "item" })
        ));
    }
    assert_eq!(
        store
            .list_reactions_for_member(&reference, Some(comment.id), author_id)
            .await?
            .value,
        summary
    );
    assert!(matches!(
        store
            .list_reactions_for_member(&reference, Some(comment.id), actor_id(&outsider)?)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert_eq!(
        store
            .list_comment_revisions_for_member(comment.id, author_id)
            .await?
            .value,
        store.list_comment_revisions(comment.id).await?.value
    );
    assert!(matches!(
        store
            .list_comment_revisions_for_member(comment.id, actor_id(&outsider)?)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    let phantom = CommentId::new();
    assert!(matches!(
        store
            .list_comment_revisions_for_member(phantom, actor_id(&outsider)?)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        store
            .list_comment_revisions_for_member(phantom, author_id)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].name, ReactionName::PlusOne);
    assert_eq!(summary[0].count, 2);
    assert_eq!(
        summary[0]
            .agents
            .iter()
            .map(|agent| agent.id)
            .collect::<Vec<_>>(),
        vec![reactor_id, author_id]
    );
    let page = store.list_comments(item.id, all()?).await?.items;
    let listed = page
        .iter()
        .find(|listed| listed.id == comment.id)
        .ok_or(StoreError::NotFound { what: "comment" })?;
    assert_eq!(listed.reactions, summary);
    let described = store.list_reactions(description).await?.value;
    assert_eq!(described.len(), 1);
    assert_eq!(described[0].name, ReactionName::Eyes);

    // The target is checked: a comment on another item, and a non-member.
    assert!(matches!(
        store
            .react(
                &reactor,
                ReactionTarget {
                    item: other.id,
                    comment: Some(comment.id),
                },
                ReactionName::Heart,
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store.react(&outsider, target, ReactionName::Heart).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    Ok(())
}

async fn keyed_reply(
    store: &dyn Store,
    ctx: &WriteCtx,
    (item, root): (ItemId, CommentId),
) -> CaseResult<crate::Written<crate::CommentAdded>> {
    store
        .add_comment(
            ctx,
            item,
            CommentBody::parse("First reply")?,
            CommentKind::Comment,
            Some(root),
            Precondition::default(),
        )
        .await
}

/// The thread contract without inbox notice, delete and board-move
/// checks, for a store that serves threads without those: who replies,
/// resolves and reopens, how a thread reads, pages and hydrates comment
/// attachments, and how a resolve or reopen replays or changes nothing.
#[doc(hidden)]
pub async fn comment_threads_without_inbox_contract(store: Arc<dyn Store>) -> CaseResult {
    let root_author = context_as(store.as_ref(), "thread-slice-root", 100).await?;
    let first_replier = context_as(store.as_ref(), "thread-slice-first", 101).await?;
    let second_replier = context_as(store.as_ref(), "thread-slice-second", 102).await?;
    let outsider = context_as(store.as_ref(), "thread-slice-outsider", 103).await?;
    let board = make_board(&store, "comment-thread-slice", 100).await?.board;
    for member in [&root_author, &first_replier, &second_replier] {
        store.join_board(member, board.id).await?;
    }
    let item = make_item(&store, board.id, None, "Thread slice", 105)
        .await?
        .item;
    let (root_id, first_id) = (actor_id(&root_author)?, actor_id(&first_replier)?);
    let root = add(store.as_ref(), &root_author, item.id, "Root", None).await?;
    assert_eq!(root.reply_to, None);
    assert_eq!(root.resolved_at, None);

    // Only a member of the board writes in a thread, and the local
    // administrator has no agent identity to resolve with.
    let before = store.head().await?;
    let refused = add(store.as_ref(), &outsider, item.id, "denied", Some(root.id)).await;
    assert!(matches!(
        refused,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store.resolve_thread(&outsider, root.id, None).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store.reopen_thread(&outsider, root.id).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store.resolve_thread(&local_admin(106), root.id, None).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store.reopen_thread(&local_admin(106), root.id).await,
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(store.head().await?, before);

    // A keyed reply names its root, and its replay writes nothing.
    let reply_ctx = keyed(
        at(first_replier.clone(), 110),
        "thread-slice-reply",
        "add_comment",
        31,
    )?;
    let first = keyed_reply(store.as_ref(), &reply_ctx, (item.id, root.id)).await?;
    assert_eq!(first.value.comment.reply_to, Some(root.id));
    assert!(matches!(
        &first.events[0].body,
        EventBody::CommentAdded { reply_to: Some(id), .. } if *id == root.id
    ));
    let replayed = keyed_reply(store.as_ref(), &reply_ctx, (item.id, root.id)).await?;
    assert!(replayed.replayed);
    assert_eq!(replayed.value.comment.id, first.value.comment.id);
    assert_eq!(replayed.events, Vec::new());
    let first_reply = first.value.comment;
    let second_reply = add(
        store.as_ref(),
        &at(second_replier.clone(), 111),
        item.id,
        "Second reply",
        Some(root.id),
    )
    .await?;

    // A thread reads in creation order, pages by token, and is hidden
    // from a reader outside the board; the flat list stays flat.
    assert!(matches!(
        store
            .list_thread_for_member(root.id, PageRequest::first(), actor_id(&outsider)?)
            .await,
        Err(StoreError::NotFound { what: "comment" })
    ));
    let page_one = store
        .list_thread_for_member(root.id, PageRequest::new(Some(1), None)?, root_id)
        .await?;
    assert_eq!(
        page_one.items.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![first_reply.id]
    );
    let next = page_one
        .next
        .ok_or_else(|| StoreError::Internal("thread page has no next token".into()))?;
    let page_two = store
        .list_thread(root.id, PageRequest::new(Some(1), Some(next))?)
        .await?;
    assert_eq!(
        page_two.items.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![second_reply.id]
    );
    assert!(page_two.next.is_none());
    let flat = store.list_comments(item.id, all()?).await?.items;
    assert_eq!(
        flat.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![root.id, first_reply.id, second_reply.id]
    );

    // A reply names a root of its own item, a thread id names a root,
    // and an answer is a reply of that thread.
    let nested = add(
        store.as_ref(),
        &second_replier,
        item.id,
        "Nested reply",
        Some(first_reply.id),
    )
    .await;
    assert!(
        matches!(nested, Err(StoreError::Invalid(message)) if message.contains(&root.id.to_string()))
    );
    let other_item = make_item(&store, board.id, None, "Other item", 106)
        .await?
        .item;
    let cross_item = add(
        store.as_ref(),
        &second_replier,
        other_item.id,
        "Cross-item reply",
        Some(root.id),
    )
    .await;
    assert!(
        matches!(cross_item, Err(StoreError::Invalid(message)) if message.contains(&root.id.to_string()))
    );
    let other_root = add(store.as_ref(), &root_author, item.id, "Another root", None).await?;
    let other_answer = add(
        store.as_ref(),
        &second_replier,
        item.id,
        "Answer in another thread",
        Some(other_root.id),
    )
    .await?;
    assert!(matches!(
        store
            .resolve_thread(&root_author, root.id, Some(other_answer.id))
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .resolve_thread(&root_author, first_reply.id, None)
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .list_thread(first_reply.id, PageRequest::first())
            .await,
        Err(StoreError::Invalid(_))
    ));

    // A resolve changes the root once, replays from its key, and a
    // second resolve changes nothing.
    let resolve_ctx = keyed(
        at(first_replier.clone(), 120),
        "thread-slice-resolve",
        "resolve_thread",
        32,
    )?;
    let resolved = store
        .resolve_thread(&resolve_ctx, root.id, Some(first_reply.id))
        .await?;
    assert_eq!(resolved.value.changed, Some(true));
    assert_eq!(resolved.value.root.resolved_at, Some(Timestamp(120)));
    assert_eq!(
        resolved.value.root.resolved_by_comment,
        Some(first_reply.id)
    );
    assert_eq!(
        resolved
            .value
            .root
            .resolved_by
            .as_ref()
            .map(|agent| agent.id),
        Some(first_id)
    );
    assert!(matches!(
        &resolved.events[..],
        [event] if matches!(&event.body, EventBody::ThreadResolved { root: event_root }
            if event_root.id == root.id)
    ));
    let resolve_replay = store
        .resolve_thread(&resolve_ctx, root.id, Some(first_reply.id))
        .await?;
    assert!(resolve_replay.replayed);
    assert_eq!(resolve_replay.events, Vec::new());
    assert_eq!(resolve_replay.value, resolved.value);
    let again = keyed(
        root_author.clone(),
        "thread-slice-resolve-again",
        "resolve_thread",
        33,
    )?;
    let no_op_resolve = store.resolve_thread(&again, root.id, None).await?;
    assert_eq!(no_op_resolve.value.changed, Some(false));
    assert_eq!(no_op_resolve.events, Vec::new());
    assert_eq!(
        no_op_resolve
            .value
            .root
            .resolved_by
            .as_ref()
            .map(|agent| agent.id),
        Some(first_id)
    );
    let listed = store.list_comments(item.id, all()?).await?.items;
    let listed_root = listed
        .iter()
        .find(|comment| comment.id == root.id)
        .ok_or(StoreError::NotFound { what: "comment" })?;
    assert_eq!(listed_root.resolved_by_comment, Some(first_reply.id));

    // A reopen clears the resolution once, replays from its key, and a
    // second reopen changes nothing.
    let reopen_ctx = keyed(
        at(root_author.clone(), 130),
        "thread-slice-reopen",
        "reopen_thread",
        34,
    )?;
    let reopened = store.reopen_thread(&reopen_ctx, root.id).await?;
    assert_eq!(reopened.value.changed, Some(true));
    let reopened_root = &reopened.value.root;
    assert!(reopened_root.resolved_at.is_none());
    assert!(reopened_root.resolved_by.is_none());
    assert!(reopened_root.resolved_by_comment.is_none());
    assert!(matches!(
        &reopened.events[..],
        [event] if matches!(&event.body, EventBody::ThreadReopened { root: event_root }
            if event_root.id == root.id)
    ));
    let reopen_replay = store.reopen_thread(&reopen_ctx, root.id).await?;
    assert!(reopen_replay.replayed);
    assert_eq!(reopen_replay.events, Vec::new());
    assert_eq!(reopen_replay.value, reopened.value);
    let again = keyed(
        root_author.clone(),
        "thread-slice-reopen-again",
        "reopen_thread",
        35,
    )?;
    let no_op_reopen = store.reopen_thread(&again, root.id).await?;
    assert_eq!(no_op_reopen.value.changed, Some(false));
    assert_eq!(no_op_reopen.events, Vec::new());
    let listed = store.list_comments(item.id, all()?).await?.items;
    assert!(
        listed
            .iter()
            .find(|comment| comment.id == root.id)
            .is_some_and(|comment| comment.resolved_at.is_none())
    );

    assert_comment_write_hydration_and_events(store.as_ref(), &root_author, item.id, root.id, 136)
        .await
}

/// Shared contract helper called by both SQLite (`comment_threads_contract`)
/// and PostgreSQL (`comment_threads_without_inbox_contract`): verifies
/// attachment hydration and emitted events across edit (changed + same-text),
/// resolve (changed + no-op), reopen (changed + no-op), react/unreact
/// (changed + no-op), and `list_thread`.
pub(super) async fn assert_comment_write_hydration_and_events(
    store: &dyn Store,
    author: &WriteCtx,
    item: ItemId,
    root: CommentId,
    base_ts: i64,
) -> CaseResult {
    let attached = store
        .add_attachment(
            &at(author.clone(), base_ts),
            crate::NewAttachment {
                item,
                comment: Some(root),
                blob: super::attachments::fixture_blob_digest("thread-root-att", 6)?,
                name: board_core::AttachmentName::sanitize("note.txt"),
                content_type: board_core::ContentType::parse("text/plain")
                    .map_err(|error| StoreError::Internal(error.to_string()))?,
                quota_bytes: u64::MAX,
                total_quota_bytes: u64::MAX,
                if_owner: None,
                if_board: None,
            },
        )
        .await?
        .value;

    // Changed edit: return value and emitted event both carry attachments.
    let edited = store
        .edit_comment(
            &at(author.clone(), base_ts + 1),
            root,
            CommentBody::parse("Root edited")?,
            None,
        )
        .await?;
    assert_eq!(edited.value.comment.attachments, vec![attached.clone()]);
    assert!(matches!(
        &edited.events[..],
        [event] if matches!(&event.body, EventBody::CommentEdited { comment, .. }
            if comment.attachments == vec![attached.clone()])
    ));

    // Same-text no-op edit: hydrated attachments, unchanged revision and
    // cursor, and zero emitted events.
    let same_edit = store
        .edit_comment(
            &at(author.clone(), base_ts + 2),
            root,
            CommentBody::parse("Root edited")?,
            Some(edited.value.comment.revision),
        )
        .await?;
    assert_eq!(same_edit.value.comment.attachments, vec![attached.clone()]);
    assert_eq!(
        same_edit.value.comment.revision,
        edited.value.comment.revision
    );
    assert_eq!(same_edit.cursor, edited.cursor);
    assert_eq!(same_edit.events, Vec::new());

    // Resolve changed + already-resolved no-op.
    let resolved_att = store
        .resolve_thread(&at(author.clone(), base_ts + 3), root, None)
        .await?;
    assert_eq!(resolved_att.value.changed, Some(true));
    assert_eq!(resolved_att.value.root.attachments, vec![attached.clone()]);
    assert!(matches!(
        &resolved_att.events[..],
        [event] if matches!(&event.body, EventBody::ThreadResolved { root: event_root }
            if event_root.attachments == vec![attached.clone()])
    ));
    let resolved_noop = store
        .resolve_thread(&at(author.clone(), base_ts + 4), root, None)
        .await?;
    assert_eq!(resolved_noop.value.changed, Some(false));
    assert_eq!(resolved_noop.value.root.attachments, vec![attached.clone()]);
    assert_eq!(resolved_noop.events, Vec::new());

    // Reopen changed + already-open no-op.
    let reopened_att = store
        .reopen_thread(&at(author.clone(), base_ts + 5), root)
        .await?;
    assert_eq!(reopened_att.value.changed, Some(true));
    assert_eq!(reopened_att.value.root.attachments, vec![attached.clone()]);
    assert!(matches!(
        &reopened_att.events[..],
        [event] if matches!(&event.body, EventBody::ThreadReopened { root: event_root }
            if event_root.attachments == vec![attached.clone()])
    ));
    let reopened_noop = store
        .reopen_thread(&at(author.clone(), base_ts + 6), root)
        .await?;
    assert_eq!(reopened_noop.value.changed, Some(false));
    assert_eq!(reopened_noop.value.root.attachments, vec![attached.clone()]);
    assert_eq!(reopened_noop.events, Vec::new());

    // React / unreact changed + idempotent no-op event parity.
    let target = ReactionTarget {
        item,
        comment: Some(root),
    };
    let reacted = store
        .react(&at(author.clone(), base_ts + 7), target, ReactionName::Eyes)
        .await?;
    assert!(matches!(
        &reacted.events[..],
        [event] if matches!(&event.body, EventBody::ReactionAdded { comment_id: Some(id), .. } if *id == root)
    ));
    let reacted_noop = store
        .react(&at(author.clone(), base_ts + 8), target, ReactionName::Eyes)
        .await?;
    assert_eq!(reacted_noop.events, Vec::new());
    let unreacted = store
        .unreact(&at(author.clone(), base_ts + 9), target, ReactionName::Eyes)
        .await?;
    assert!(matches!(
        &unreacted.events[..],
        [event] if matches!(&event.body, EventBody::ReactionRemoved { comment_id: Some(id), .. } if *id == root)
    ));
    let unreacted_noop = store
        .unreact(
            &at(author.clone(), base_ts + 10),
            target,
            ReactionName::Eyes,
        )
        .await?;
    assert_eq!(unreacted_noop.events, Vec::new());

    let comments = store.list_comments(item, all()?).await?;
    assert!(
        comments
            .items
            .iter()
            .find(|comment| comment.id == root)
            .is_some_and(|comment| comment.attachments == vec![attached])
    );
    Ok(())
}

/// Thread participants are derived again from the live comments on an edit
/// and a delete (the comment edit and delete work with `0035`, ARCHITECTURE §5): the author and
/// current mentions of every comment of the thread that is not deleted.
/// Participants are observed through reply notices, which reach a
/// participant that is neither the owner nor subscribed at `all`.
pub async fn comment_edit_participants_contract(store: Arc<dyn Store>) -> CaseResult {
    let root_author = context_as(store.as_ref(), "participants-root", 100).await?;
    let replier = context_as(store.as_ref(), "participants-c", 100).await?;
    let mentioned = context_as(store.as_ref(), "participants-d", 100).await?;
    let probe = context_as(store.as_ref(), "participants-e", 100).await?;
    let other = context_as(store.as_ref(), "participants-f", 100).await?;
    let board = make_board(&store, "comment-participants", 100).await?.board;
    for agent in [&root_author, &replier, &mentioned, &probe, &other] {
        store.join_board(agent, board.id).await?;
    }
    let item = make_item(&store, board.id, None, "Participants", 101)
        .await?
        .item;
    let watched = [
        actor_id(&root_author)?,
        actor_id(&replier)?,
        actor_id(&mentioned)?,
        actor_id(&other)?,
    ];
    let [root_id, c_id, d_id, f_id] = watched;
    let root = add(
        store.as_ref(),
        &at(root_author.clone(), 110),
        item.id,
        "Root",
        None,
    )
    .await?;
    // The agents among `watched` that a new reply by E notifies.
    let notified_by_probe = |now: i64| {
        let (store, probe) = (Arc::clone(&store), probe.clone());
        async move {
            let reply = add(
                store.as_ref(),
                &at(probe, now),
                item.id,
                &format!("Probe {now}"),
                Some(root.id),
            )
            .await?;
            let mut notified = Vec::new();
            for agent in watched {
                if !notices(store.as_ref(), agent, Topic::Comment, reply.id)
                    .await?
                    .is_empty()
                {
                    notified.push(agent);
                }
            }
            CaseResult::Ok(notified)
        }
    };

    // (a) C replies with a mention of D; after the delete of that reply,
    // neither C nor D is a participant, and (c) a new reply notifies only
    // the derived set: the root's author.
    let reply = add(
        store.as_ref(),
        &at(replier.clone(), 111),
        item.id,
        "Reply for @participants-d",
        Some(root.id),
    )
    .await?;
    assert_eq!(notified_by_probe(112).await?, vec![root_id, c_id, d_id]);
    store
        .delete_comment(&at(replier.clone(), 113), reply.id)
        .await?;
    assert_eq!(notified_by_probe(114).await?, vec![root_id]);

    // Another live comment adds D again.
    let cc = add(
        store.as_ref(),
        &at(other.clone(), 115),
        item.id,
        "cc @participants-d",
        Some(root.id),
    )
    .await?;
    assert_eq!(notified_by_probe(116).await?, vec![root_id, d_id, f_id]);

    // (b) An edit that removes the mention of D removes D; F, the author of
    // the edited reply, stays.
    edit(
        store.as_ref(),
        &at(other.clone(), 117),
        cc.id,
        "cc nobody",
        None,
    )
    .await?;
    assert_eq!(notified_by_probe(118).await?, vec![root_id, f_id]);

    // An edit that adds a mention adds the agent, as `add_comment` does.
    edit(
        store.as_ref(),
        &at(other.clone(), 119),
        cc.id,
        "cc @participants-c",
        None,
    )
    .await?;
    assert_eq!(notified_by_probe(120).await?, vec![root_id, c_id, f_id]);

    // A deleted root leaves its author out; the live replies keep theirs.
    store
        .delete_comment(&at(root_author.clone(), 121), root.id)
        .await?;
    assert_eq!(notified_by_probe(122).await?, vec![c_id, f_id]);
    Ok(())
}

/// The commit note (ARCHITECTURE §5, "First-run mutation replies"): each
/// write that commits in a [`crate::commit_note::scope`] records the
/// redaction generation `started` right after its commit, so a transport
/// compares with the request's own commit, not with a generation noted
/// before the dispatch. Every backend must raise the generation on a
/// delete and record the note: a generation that never moves, or a note
/// that is never recorded, fails the case.
pub async fn commit_generation_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::commit_note::scope;
    let author = context_as(store.as_ref(), "commit-note-author", 100).await?;
    let board = make_board(&store, "commit-note", 100).await?.board;
    store.join_board(&author, board.id).await?;
    let item = make_item(&store, board.id, None, "Commit note", 101)
        .await?
        .item;
    let add = |text: &'static str| {
        let store = Arc::clone(&store);
        let author = author.clone();
        async move {
            store
                .add_comment(
                    &author,
                    item.id,
                    CommentBody::parse(text)?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await
                .map(|written| written.value.comment.id)
        }
    };

    // A plain write records the generation of its own commit.
    let before = store.redaction_generation().started;
    let (first, plain) = scope(add("first")).await;
    let first = first?;
    // A delete records the generation that includes its own raise.
    let noted = store.redaction_generation();
    let readers = [store.redaction_settled(), store.redaction_settled()];
    let (deleted, own) = scope(store.delete_comment(&author, first)).await;
    deleted?;
    for reader in readers {
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), reader)
                .await
                .is_ok()
        );
    }
    let generation = store.redaction_generation();
    assert!(generation.started > noted.started, "the delete starts");
    assert!(generation.settled(), "the delete settles");
    assert_eq!(
        generation.committed, generation.started,
        "the delete commits"
    );
    assert!(
        generation.committed_since(noted.finished),
        "a commit after the note"
    );
    let after = store.redaction_generation().started;
    assert_eq!(after, before + 1, "a comment delete raises the generation");
    assert_eq!(plain.expected(), Some(before), "a plain write's generation");
    assert_eq!(own.expected(), Some(after), "a delete's own raise");

    // A delete outside the scope, after the scoped write, moves `started`
    // past the note.
    let (second, noted) = scope(add("second")).await;
    let second = second?;
    assert_eq!(noted.expected(), Some(after), "a scoped write's generation");
    let third = add("third").await?;
    store.delete_comment(&author, third).await?;
    assert_eq!(
        store.redaction_generation().started,
        after + 1,
        "a later delete raises the generation"
    );

    // Two writes of one scope with no delete between keep one generation.
    let (writes, kept) = scope(async {
        add("fourth").await?;
        add("fifth").await
    })
    .await;
    writes?;
    assert_eq!(
        kept.expected(),
        Some(after + 1),
        "two writes without a delete between"
    );

    // Another delete between two writes of one scope (from a spawned task,
    // which records nothing in the scope) leaves no generation to compare.
    let (writes, gapped) = scope(async {
        add("sixth").await?;
        let other = Arc::clone(&store);
        let deleter = author.clone();
        tokio::spawn(async move { other.delete_comment(&deleter, second).await })
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))??;
        add("seventh").await
    })
    .await;
    writes?;
    assert_eq!(gapped.expected(), None, "a gap between two writes");
    Ok(())
}
