use std::sync::Arc;

use board_core::{
    ActorRef, AgentKind, AgentLookup, AgentName, AgentRef, BoardId, BoardRole, ConflictReason,
    Cursor, Fingerprint, IdempotencyKey, NewAgent, PageRequest, Timestamp, TokenDigest, WikiLimits,
    WikiPath, id::WikiPageId,
};

use super::{CaseResult, context, context_as, make_board};
use crate::{
    EventFilter, ForbiddenReason, Idempotency, Store, StoreError, WikiPageHead, WriteCtx, Written,
};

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

fn keyed(mut ctx: WriteCtx, method: &str, key: &str, fingerprint: u8) -> CaseResult<WriteCtx> {
    ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse(key)?,
        method: method.into(),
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

/// Two appenders start at one revision. Only one suffix fits and commits.
#[doc(hidden)]
pub async fn wiki_append_contract(store: Arc<dyn Store>) -> CaseResult {
    let limits = WikiLimits::new(7, 1, 100, 10)?;
    let fixture = fixture(&store, "wiki-append-contract", limits).await?;
    let board = fixture.board;
    let page = fixture.created.id;
    let first = context_as(store.as_ref(), "wiki-first-appender", 3).await?;
    let second = context_as(store.as_ref(), "wiki-second-appender", 3).await?;
    store.join_board(&first, board).await?;
    store.join_board(&second, board).await?;
    let before = store.head().await?;
    let (first_result, second_result) = tokio::join!(
        store.append_wiki_page(&first, board, page, 1, "é".into(), limits),
        store.append_wiki_page(&second, board, page, 1, "ø".into(), limits),
    );
    let (winner, winning_text, write, stale) = match (first_result, second_result) {
        (Ok(write), stale) => (&first, "alphaé", write, stale),
        (stale, Ok(write)) => (&second, "alphaø", write, stale),
        _ => return Err(StoreError::Internal("neither wiki append succeeded".into())),
    };
    assert!(matches!(
        stale,
        Err(StoreError::Conflict(ConflictReason::WikiRevisionMismatch {
            current_revision: 2
        }))
    ));
    assert_edit_event(
        store.as_ref(),
        before,
        &write,
        board,
        winner,
        ["alpha", winning_text],
    )
    .await?;
    let over_limit = store
        .append_wiki_page(winner, board, page, 2, "!".into(), limits)
        .await;
    assert!(matches!(over_limit, Err(StoreError::Invalid(_))));
    assert_eq!(store.head().await?, write.cursor);
    assert_state(
        store.as_ref(),
        &fixture,
        (&write.value, winning_text),
        &[(1, "alpha")],
    )
    .await?;

    let limits = WikiLimits::default();
    let path = WikiPath::parse("append-text-guard.md")?;
    let initial = store
        .create_wiki_page(winner, board, path.clone(), "bat_".into(), limits)
        .await?;
    let suffix = "aaaqeayeaudaocajbifqydiob4ibceqtcqkrmfyydenbwha5dypq";
    assert!(!board_core::holds_token(suffix));
    assert!(board_core::holds_token(&format!("bat_{suffix}")));
    let refused = store
        .append_wiki_page(winner, board, initial.value.id, 1, suffix.into(), limits)
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::TokenInText {
            field: "wiki.markdown"
        })
    ));
    assert_eq!(store.head().await?, initial.cursor);
    let current = store
        .read_wiki_page(&winner.actor, board, &path, winner.now)
        .await?;
    assert_eq!(current.value.head.revision, 1);
    assert_eq!(current.value.markdown, "bat_");
    Ok(())
}

/// Two members edit one revision; only the winner can replay it, and only while authorized.
#[doc(hidden)]
pub async fn wiki_revision_keyed_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};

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
    let first = keyed(first, "wiki.update", "first-edit", 11)?;
    let second = keyed(second, "wiki.update", "second-edit", 12)?;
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
    let last = store
        .create_wiki_page(
            admin,
            board,
            WikiPath::parse("z.md")?,
            "beta".into(),
            limits,
        )
        .await?
        .value;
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
    let first = store
        .list_wiki_pages(
            &retry.actor,
            board,
            PageRequest::new(Some(1), None)?,
            retry.now,
        )
        .await?;
    assert_eq!(first.items, [latest.value]);
    assert_eq!(first.cursor, after_removal);
    assert!(first.next.is_some());
    let next = PageRequest::new(Some(1), first.next)?;
    let last_page = store
        .list_wiki_pages(&retry.actor, board, next.clone(), retry.now)
        .await?;
    assert_eq!(last_page.items, [last]);
    assert!(last_page.next.is_none());
    assert!(matches!(
        store
            .list_wiki_pages(&retry.actor, other_board, next, retry.now)
            .await,
        Err(StoreError::Invalid(_))
    ));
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

    store.join_board(&unkeyed, other_board).await?;
    let before_cross_vault = store.head().await?;
    assert!(
        matches!(
            store
                .update_wiki_page(&retry, other_board, page, 1, winning_text.into(), limits)
                .await,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        ),
        "a key from a board where the caller lost write access must not replay through another board"
    );
    assert_eq!(store.head().await?, before_cross_vault);

    store.join_board(&unkeyed, board).await?;
    let before_changed_args = store.head().await?;
    for (target, expected, markdown) in [
        (WikiPageId::new(), 1, winning_text),
        (page, 3, winning_text),
        (page, 1, "different body"),
    ] {
        assert!(matches!(
            store
                .update_wiki_page(&retry, board, target, expected, markdown.into(), limits)
                .await,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        ));
    }
    assert_eq!(store.head().await?, before_changed_args);

    let create = keyed(unkeyed, "wiki.create", "keyed-create", 14)?;
    let path = WikiPath::parse("another.md")?;
    let first_create = store
        .create_wiki_page(&create, board, path.clone(), "new".into(), limits)
        .await?;
    let create_replay = store
        .create_wiki_page(&create, board, path.clone(), "new".into(), limits)
        .await?;
    assert!(create_replay.replayed);
    assert_eq!(create_replay.value, first_create.value);
    assert_eq!(create_replay.cursor, first_create.cursor);
    for (vault, target, markdown) in [
        (other_board, path.clone(), "new"),
        (board, WikiPath::parse("changed.md")?, "new"),
        (board, path, "changed"),
    ] {
        assert!(matches!(
            store
                .create_wiki_page(&create, vault, target, markdown.into(), limits)
                .await,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        ));
    }
    assert!(matches!(
        store
            .update_wiki_page(&create, board, page, 3, "new".into(), limits)
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.head().await?, first_create.cursor);

    let scope = || Target::Board(board_core::BoardRef::Id(board));
    let create = keyed(create, "wiki.create", "hosted-create", 15)?;
    let path = WikiPath::parse("hosted.md")?;
    let outsider = context_as(store.as_ref(), "wiki-hosted-outsider", 8).await?;
    store.set_admin_grants_only(true);
    let head = run(agent, "wiki.create", scope(), async {
        let create = || store.create_wiki_page(&create, board, path.clone(), "new".into(), limits);
        let first = create().await?;
        assert!(create().await?.replayed);
        Ok::<_, StoreError>(first.value)
    })
    .await?;
    let update = keyed(create, "wiki.update", "hosted-update", 16)?;
    run(agent, "wiki.update", scope(), async {
        let edit =
            |body: &str| store.update_wiki_page(&update, board, head.id, 1, body.into(), limits);
        assert_eq!(edit("after").await?.value.revision, 2);
        assert!(edit("after").await?.replayed);
        assert!(matches!(
            edit("changed").await,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        ));
        Ok::<_, StoreError>(())
    })
    .await?;
    let outsider_id = outsider.actor.id().ok_or(StoreError::Unauthorized)?;
    let before_refusals = store.head().await?;
    for target in [board, BoardId::new()] {
        let scope = || Target::Board(board_core::BoardRef::Id(target));
        let create = run(
            outsider_id,
            "wiki.create",
            scope(),
            store.create_wiki_page(&outsider, target, path.clone(), "new".into(), limits),
        )
        .await;
        let update = run(
            outsider_id,
            "wiki.update",
            scope(),
            store.update_wiki_page(&outsider, target, head.id, 1, "new".into(), limits),
        )
        .await;
        let append = run(
            outsider_id,
            "wiki.append",
            scope(),
            store.append_wiki_page(&outsider, target, head.id, 1, "new".into(), limits),
        )
        .await;
        for (method, result) in [("create", create), ("update", update), ("append", append)] {
            assert!(
                matches!(result, Err(StoreError::NotFound { what: "board" })),
                "{method}: {result:?}"
            );
        }
    }
    assert_eq!(store.head().await?, before_refusals);
    assert!(matches!(
        store
            .read_wiki_page(&outsider.actor, board, &path, outsider.now)
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert!(matches!(
        store
            .list_wiki_pages(&outsider.actor, board, PageRequest::first(), outsider.now)
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert!(matches!(
        store
            .list_wiki_revisions(&outsider.actor, board, head.id, outsider.now)
            .await,
        Err(StoreError::NotFound { what: "board" })
    ));
    store.set_admin_grants_only(false);

    // Duplicate exact path returns Conflict(NameTaken); case-distinct path succeeds.
    let dup = WriteCtx {
        idempotency: None,
        now: Timestamp(8),
        ..update.clone()
    };
    assert!(matches!(
        store
            .create_wiki_page(&dup, board, path.clone(), "dup".into(), limits)
            .await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    let upper_path = WikiPath::parse("Hosted.md")?;
    let upper = store
        .create_wiki_page(&dup, board, upper_path.clone(), "case".into(), limits)
        .await?
        .value;
    assert_eq!(upper.path, upper_path);

    let local_admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(9),
        idempotency: None,
        surface: None,
        client_session: None,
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
    assert!(matches!(
        store
            .list_wiki_pages(&retry.actor, board, PageRequest::first(), retry.now)
            .await,
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(store.head().await?, after_rotation);
    Ok(())
}

async fn expiring_context(
    store: &dyn Store,
    name: &str,
    now: Timestamp,
) -> CaseResult<(WriteCtx, Timestamp)> {
    let digest = TokenDigest::new([92; 32]);
    let editor = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse(name)?,
                parent: None,
                ttl_secs: Some(60),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            digest,
        )
        .await?
        .value;
    let expires = editor
        .expires_at
        .ok_or_else(|| StoreError::Internal("wiki test agent has no expiry".into()))?;
    let ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&editor),
            token_digest: digest,
        },
        now,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    Ok((ctx, expires))
}

/// Requests stamped before expiry must fail if the transaction starts at expiry.
#[doc(hidden)]
pub async fn wiki_revision_expiry_contract(
    store: Arc<dyn Store>,
    mut set_transaction_time: impl FnMut(Timestamp),
) -> CaseResult {
    let request_time = Timestamp(5);
    set_transaction_time(request_time);
    let limits = WikiLimits::default();
    let fixture = fixture(&store, "wiki-expiry-contract", limits).await?;
    let Fixture { board, created, .. } = &fixture;
    let (board, page) = (*board, created.id);
    let (fresh, expires) =
        expiring_context(store.as_ref(), "wiki-expiring-writer", request_time).await?;
    store.join_board(&fresh, board).await?;
    let retry = keyed(fresh.clone(), "wiki.update", "expiry-edit", 22)?;
    let committed = store
        .update_wiki_page(&retry, board, page, 1, "second".into(), limits)
        .await?;
    let replay = store
        .update_wiki_page(&retry, board, page, 1, "second".into(), limits)
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.cursor, committed.cursor);
    assert_eq!(
        store
            .read_wiki_page(&fresh.actor, board, &created.path, request_time)
            .await?
            .value
            .markdown,
        "second"
    );
    assert_eq!(
        store
            .list_wiki_revisions(&fresh.actor, board, page, request_time)
            .await?
            .value
            .len(),
        1
    );

    set_transaction_time(expires);
    let read = store
        .read_wiki_page(&fresh.actor, board, &created.path, request_time)
        .await;
    let history = store
        .list_wiki_revisions(&fresh.actor, board, page, request_time)
        .await;
    let replay = store
        .update_wiki_page(&retry, board, page, 1, "second".into(), limits)
        .await;
    let edit = store
        .update_wiki_page(&fresh, board, page, 2, "third".into(), limits)
        .await;
    let refused = [
        ("read", matches!(read, Err(StoreError::Unauthorized))),
        ("history", matches!(history, Err(StoreError::Unauthorized))),
        ("replay", matches!(replay, Err(StoreError::Unauthorized))),
        ("fresh edit", matches!(edit, Err(StoreError::Unauthorized))),
    ];
    assert!(
        refused.iter().all(|(_, denied)| *denied),
        "expiry refusals: {refused:?}"
    );
    assert_eq!(store.head().await?, committed.cursor);
    assert_state(
        store.as_ref(),
        &fixture,
        (&committed.value, "second"),
        &[(1, "alpha")],
    )
    .await?;
    Ok(())
}

/// Only a board admin with a current credential can receive the vault page count.
#[doc(hidden)]
pub async fn wiki_board_delete_expiry_contract(
    store: Arc<dyn Store>,
    mut set_transaction_time: impl FnMut(Timestamp),
) -> CaseResult {
    let request_time = Timestamp(5);
    set_transaction_time(request_time);
    let fixture = fixture(&store, "wiki-delete-expiry", WikiLimits::default()).await?;
    let board = fixture.board;
    let (expiring, expires) =
        expiring_context(store.as_ref(), "wiki-expiring-admin", request_time).await?;
    store.join_board(&expiring, board).await?;
    assert!(matches!(
        store.delete_board(&expiring, board).await,
        Err(StoreError::Forbidden(ForbiddenReason::AdminRequired { board: denied })) if denied == board
    ));
    let agent = expiring.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .add_member(
            &fixture.admin,
            board,
            AgentLookup::Id(agent),
            Some(BoardRole::Admin),
        )
        .await?;
    let before = store.head().await?;
    let with_key = keyed(expiring.clone(), "delete_board", "wiki-expiry-delete", 23)?;
    for ctx in [&expiring, &with_key] {
        assert!(matches!(
            store.delete_board(ctx, board).await,
            Err(StoreError::Conflict(ConflictReason::WikiVaultNotEmpty { board: denied, pages: 1 })) if denied == board
        ));
    }

    set_transaction_time(expires);
    let refused = [
        matches!(
            store.delete_board(&expiring, board).await,
            Err(StoreError::Unauthorized)
        ),
        matches!(
            store.delete_board(&with_key, board).await,
            Err(StoreError::Unauthorized)
        ),
    ];
    assert_eq!(
        refused,
        [true, true],
        "expiry refusals for unkeyed and keyed delete"
    );
    assert_eq!(store.head().await?, before);
    assert_state(store.as_ref(), &fixture, (&fixture.created, "alpha"), &[]).await?;
    Ok(())
}

/// Checks each byte cap independently and checks that refusal preserves state.
#[doc(hidden)]
pub async fn wiki_revision_byte_limits_contract(store: Arc<dyn Store>) -> CaseResult {
    let page_limits = WikiLimits::new(8, 1, 24, 1)?;
    let vault_limits = WikiLimits::new(8, 1, 12, 1)?;
    let fixture = fixture(&store, "wiki-byte-limits", page_limits).await?;
    let Fixture {
        board,
        admin,
        created,
    } = &fixture;
    let second = store
        .update_wiki_page(admin, *board, created.id, 1, "second".into(), page_limits)
        .await?;
    for (limits, markdown, reason) in [
        (page_limits, "ééééa", "wiki page exceeds 8 Markdown bytes"),
        (
            vault_limits,
            "1234567",
            "wiki vault exceeds 12 Markdown bytes",
        ),
    ] {
        assert!(
            matches!(
                store.update_wiki_page(admin, *board, created.id, 2, markdown.into(), limits).await,
                Err(StoreError::Invalid(message)) if message == reason
            ),
            "expected {reason}"
        );
        assert_eq!(store.head().await?, second.cursor);
        assert_state(
            store.as_ref(),
            &fixture,
            (&second.value, "second"),
            &[(1, "alpha")],
        )
        .await?;
    }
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
    let retry = keyed(admin.clone(), "wiki.update", "rollback-edit", 21)?;
    set_event_failure(true)?;
    let failed = store
        .update_wiki_page(&retry, board, page, 2, "third!".into(), limits)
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
        .update_wiki_page(&retry, board, page, 2, "third!".into(), limits)
        .await?;
    assert_eq!(committed.value.revision, 3);
    assert_eq!(committed.value.id, page);
    assert_edit_event(
        store.as_ref(),
        before,
        &committed,
        board,
        &retry,
        ["second", "third!"],
    )
    .await?;
    assert_state(
        store.as_ref(),
        &fixture,
        (&committed.value, "third!"),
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
