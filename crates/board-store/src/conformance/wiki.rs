use std::sync::Arc;

use board_core::{
    ActorRef, AgentLookup, BoardId, ConflictReason, Cursor, Fingerprint, IdempotencyKey, Timestamp,
    TokenDigest, WikiLimits, WikiPath,
};

use super::{CaseResult, context, context_as, make_board};
use crate::{EventFilter, Idempotency, Store, StoreError, WikiPageHead, WriteCtx, Written};

struct Fixture {
    board: BoardId,
    admin: WriteCtx,
    created: WikiPageHead,
}

async fn fixture(store: &Arc<dyn Store>, slug: &str, limits: WikiLimits) -> CaseResult<Fixture> {
    let board = make_board(store, slug, 1).await?.board.id;
    let admin = context(store.as_ref(), 2).await?;
    let created = store
        .create_wiki_page(
            &admin,
            board,
            WikiPath::parse("notes/Start.md")?,
            "alpha".into(),
            limits,
        )
        .await?
        .value;
    assert_eq!(created.revision, 1);
    Ok(Fixture {
        board,
        admin,
        created,
    })
}

fn keyed(mut ctx: WriteCtx, key: &str, fingerprint: u8) -> CaseResult<WriteCtx> {
    ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse(key)?,
        method: "wiki.update".into(),
        fingerprint: Fingerprint::from_bytes([fingerprint; 32]),
    });
    Ok(ctx)
}

async fn assert_state(
    store: &dyn Store,
    fixture: &Fixture,
    current: (&WikiPageHead, &str),
    prior: &[(u64, &str)],
) -> CaseResult {
    let page = store
        .read_wiki_page(
            &fixture.admin.actor,
            fixture.board,
            &fixture.created.path,
            fixture.admin.now,
        )
        .await?;
    let history = store
        .list_wiki_revisions(
            &fixture.admin.actor,
            fixture.board,
            fixture.created.id,
            fixture.admin.now,
        )
        .await?;
    assert_eq!((&page.value.head, page.value.markdown.as_str()), current);
    assert_eq!(page.cursor, history.cursor);
    let actual = history
        .value
        .iter()
        .map(|saved| (saved.revision, saved.markdown.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(actual.as_slice(), prior);
    Ok(())
}

async fn assert_edit_event(
    store: &dyn Store,
    before: Cursor,
    write: &Written<WikiPageHead>,
    board: BoardId,
    ctx: &WriteCtx,
    markdown: [&str; 2],
) -> CaseResult {
    assert!(!write.replayed);
    assert_eq!(write.events.len(), 1);
    let event = &write.events[0];
    assert_eq!(event.body.kind().as_str(), "wiki_page_updated");
    assert_eq!(event.board, Some(board));
    assert_eq!(event.actor, ctx.actor.id());
    assert!(event.item.is_none());
    assert_eq!((event.seq, event.tag), (write.cursor.seq, write.cursor.tag));
    let payload = serde_json::to_value(&event.body)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(
        payload["data"]["page_id"],
        serde_json::json!(write.value.id)
    );
    assert_eq!(
        payload["data"]["revision"],
        serde_json::json!(write.value.revision)
    );
    let encoded = payload.to_string();
    assert!(markdown.into_iter().all(|text| !encoded.contains(text)));
    assert_eq!(
        store
            .events_after(&before, &EventFilter::default(), 3)
            .await?,
        write.events
    );
    assert_eq!(store.head().await?, write.cursor);
    Ok(())
}

/// Two members edit one revision; only the winner can replay it, and only while authorized.
#[doc(hidden)]
pub async fn wiki_revision_keyed_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    let limits = WikiLimits::default();
    let fixture = fixture(&store, "wiki-replay-contract", limits).await?;
    let Fixture {
        board,
        admin,
        created,
    } = &fixture;
    let (board, page) = (*board, created.id);
    let first = context_as(store.as_ref(), "wiki-first-writer", 3).await?;
    let second = context_as(store.as_ref(), "wiki-second-writer", 3).await?;
    store.join_board(&first, board).await?;
    store.join_board(&second, board).await?;
    let first = keyed(first, "first-edit", 11)?;
    let second = keyed(second, "second-edit", 12)?;
    let before = store.head().await?;
    let (first_result, second_result) = tokio::join!(
        store.update_wiki_page(&first, board, page, 1, "first writer body".into(), limits),
        store.update_wiki_page(&second, board, page, 1, "second writer body".into(), limits),
    );
    let (winner, winning_text, committed, stale) = match (first_result, second_result) {
        (Ok(committed), stale) => (&first, "first writer body", committed, stale),
        (stale, Ok(committed)) => (&second, "second writer body", committed, stale),
        (first_failure, second_failure) => {
            return Err(StoreError::Internal(format!(
                "neither wiki writer committed: {first_failure:?}, {second_failure:?}"
            )));
        }
    };
    assert!(matches!(
        stale,
        Err(StoreError::Conflict(ConflictReason::WikiRevisionMismatch {
            current_revision: 2
        }))
    ));
    assert_eq!(committed.value.id, page);
    assert_eq!(committed.value.path, created.path);
    assert_eq!(committed.value.revision, 2);
    assert_state(
        store.as_ref(),
        &fixture,
        (&committed.value, winning_text),
        &[(1, "alpha")],
    )
    .await?;
    assert_edit_event(
        store.as_ref(),
        before,
        &committed,
        board,
        winner,
        ["alpha", winning_text],
    )
    .await?;

    let mut later = admin.clone();
    later.now = Timestamp(4);
    let latest = store
        .update_wiki_page(&later, board, page, 2, "later body".into(), limits)
        .await?;
    assert_eq!(latest.value.revision, 3);
    let head = store.head().await?;
    let mut retry = winner.clone();
    retry.now = Timestamp(5);
    let replay = store
        .update_wiki_page(&retry, board, page, 1, winning_text.into(), limits)
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value, committed.value);
    assert_eq!(replay.cursor, committed.cursor);
    assert_ne!(replay.cursor, head);

    let agent = retry.actor.id().ok_or(StoreError::Unauthorized)?;
    let identity = retry
        .idempotency
        .as_ref()
        .ok_or_else(|| StoreError::Internal("keyed fixture lost its key".into()))?;
    assert!(
        store
            .lookup_idempotency(
                agent,
                &identity.key,
                &identity.method,
                &identity.fingerprint,
                retry.now
            )
            .await?
            .is_none()
    );
    assert!(matches!(
        store
            .lookup_idempotency(
                agent,
                &identity.key,
                "create_item",
                &identity.fingerprint,
                retry.now,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));

    let mut changed = retry.clone();
    changed
        .idempotency
        .as_mut()
        .ok_or_else(|| StoreError::Internal("keyed fixture lost its key".into()))?
        .fingerprint = Fingerprint::from_bytes([13; 32]);
    assert!(matches!(
        store
            .update_wiki_page(&changed, board, page, 1, "different body".into(), limits)
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    assert_eq!(store.head().await?, head);
    assert_state(
        store.as_ref(),
        &fixture,
        (&latest.value, "later body"),
        &[(2, winning_text), (1, "alpha")],
    )
    .await?;

    let other_board = make_board(&store, "wiki-other-vault", 6).await?.board.id;
    assert!(matches!(
        store
            .read_wiki_page(&admin.actor, other_board, &created.path, admin.now)
            .await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store
            .update_wiki_page(
                admin,
                other_board,
                page,
                3,
                "cross-vault body".into(),
                limits
            )
            .await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store
            .list_wiki_revisions(&admin.actor, other_board, page, admin.now)
            .await,
        Err(StoreError::NotFound { .. })
    ));

    later.now = Timestamp(7);
    store
        .remove_member(&later, board, AgentLookup::Id(agent), false)
        .await?;
    let after_removal = store.head().await?;
    assert_eq!(
        store
            .read_wiki_page(&retry.actor, board, &created.path, retry.now)
            .await?
            .value
            .markdown,
        "later body"
    );
    assert_eq!(
        store
            .list_wiki_revisions(&retry.actor, board, page, retry.now)
            .await?
            .value
            .len(),
        2
    );
    retry.now = Timestamp(8);
    assert!(
        matches!(store.update_wiki_page(&retry, board, page, 1, winning_text.into(), limits).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied })) if denied == board)
    );
    let unkeyed = WriteCtx {
        idempotency: None,
        ..retry.clone()
    };
    assert!(
        matches!(store.update_wiki_page(&unkeyed, board, page, 1, "unkeyed edit".into(), limits).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied })) if denied == board)
    );
    assert_eq!(store.head().await?, after_removal);

    store.join_board(&unkeyed, board).await?;
    let local_admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(9),
        idempotency: None,
        surface: None,
    };
    store
        .rotate_agent_token(&local_admin, agent, TokenDigest::new([91; 32]))
        .await?;
    let after_rotation = store.head().await?;
    retry.now = Timestamp(10);
    assert!(matches!(
        store
            .update_wiki_page(&retry, board, page, 1, winning_text.into(), limits)
            .await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store
            .read_wiki_page(&retry.actor, board, &created.path, retry.now)
            .await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store
            .list_wiki_revisions(&retry.actor, board, page, retry.now)
            .await,
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(store.head().await?, after_rotation);
    Ok(())
}

/// Faults the event append of a valid keyed edit and proves the whole edit rolls back.
/// The backend fixture arms/disarms the failure and identifies its exact error.
#[doc(hidden)]
pub async fn wiki_revision_rollback_contract(
    store: Arc<dyn Store>,
    mut set_event_failure: impl FnMut(bool) -> CaseResult,
    is_event_failure: impl FnOnce(&StoreError) -> bool,
) -> CaseResult {
    let limits = WikiLimits::new(8, 1, 12, 1)?;
    let fixture = fixture(&store, "wiki-rollback-contract", limits).await?;
    let Fixture {
        board,
        admin,
        created,
    } = &fixture;
    let (board, page) = (*board, created.id);
    let second = store
        .update_wiki_page(admin, board, page, 1, "second".into(), limits)
        .await?;
    assert_eq!(second.value.revision, 2);
    let before = second.cursor;
    for oversized in ["ééééa", "12345678"] {
        assert!(
            store
                .update_wiki_page(admin, board, page, 2, oversized.into(), limits)
                .await
                .is_err()
        );
    }
    assert_eq!(store.head().await?, before);
    assert_state(
        store.as_ref(),
        &fixture,
        (&second.value, "second"),
        &[(1, "alpha")],
    )
    .await?;

    let retry = keyed(admin.clone(), "rollback-edit", 21)?;
    set_event_failure(true)?;
    let failed = store
        .update_wiki_page(&retry, board, page, 2, "third".into(), limits)
        .await;
    set_event_failure(false)?;
    assert!(
        failed.as_ref().is_err_and(is_event_failure),
        "expected the injected event append failure, got {failed:?}"
    );
    assert_eq!(store.head().await?, before);
    assert_eq!(
        store
            .events_after(&before, &EventFilter::default(), 3)
            .await?
            .len(),
        0
    );
    assert_state(
        store.as_ref(),
        &fixture,
        (&second.value, "second"),
        &[(1, "alpha")],
    )
    .await?;

    let committed = store
        .update_wiki_page(&retry, board, page, 2, "third".into(), limits)
        .await?;
    assert_eq!(committed.value.revision, 3);
    assert_eq!(committed.value.id, page);
    assert_edit_event(
        store.as_ref(),
        before,
        &committed,
        board,
        &retry,
        ["second", "third"],
    )
    .await?;
    assert_state(
        store.as_ref(),
        &fixture,
        (&committed.value, "third"),
        &[(2, "second")],
    )
    .await?;
    Ok(())
}

/// Board deletion refuses a nonempty vault without removing pages or history.
#[doc(hidden)]
pub async fn wiki_board_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    let limits = WikiLimits::default();
    let fixture = fixture(&store, "wiki-delete-guard", limits).await?;
    let Fixture {
        board,
        admin,
        created,
    } = &fixture;
    let edited = store
        .update_wiki_page(admin, *board, created.id, 1, "replacement".into(), limits)
        .await?;
    store
        .create_wiki_page(
            admin,
            *board,
            WikiPath::parse("notes/start.md")?,
            "distinct".into(),
            limits,
        )
        .await?;
    let before = store.head().await?;
    assert!(matches!(store.delete_board(admin, *board).await,
        Err(StoreError::Conflict(ConflictReason::WikiVaultNotEmpty { board: denied, pages: 2 })) if denied == *board));
    assert_eq!(store.head().await?, before);
    assert_state(
        store.as_ref(),
        &fixture,
        (&edited.value, "replacement"),
        &[(1, "alpha")],
    )
    .await?;

    let empty = make_board(&store, "wiki-delete-empty", 3).await?.board.id;
    store.delete_board(admin, empty).await?;
    assert!(matches!(
        store.get_board(empty).await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}
