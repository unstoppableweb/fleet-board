//! Runs the `PgStore` cases (`board_store_postgres::store_tests`) on
//! disposable workspaces from this binary's fixture.

use std::error::Error;

use board_store_postgres::{
    migrate,
    store_tests::{self as cases, Fixture},
};
use postgres::NoTls;

use crate::{fixture::Workspace, harness::TestResult};

/// A migrated workspace with the store's grants.
fn fixture() -> Result<Fixture, Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    workspace.grant_store_access()?;
    Ok(Fixture {
        schema: workspace.schema.clone(),
        runtime: workspace.runtime_config(),
        migrator: workspace.migrator_config(),
        admin: workspace.admin_config(),
        guard: Box::new(workspace),
    })
}

macro_rules! cases {
    ($($case:ident),* $(,)?) => {$(
        #[test]
        fn $case() -> TestResult {
            cases::$case(&fixture)
        }
    )*};
}

cases! {
    board_status_contract, estimate_scale_contract, list_boards_member_filter_contract,
    hosted_event_scan_continuation_contract, concurrent_event_order_contract, idempotent_board_replay_contract,
    slug_conflicts_digests_and_statuses,
    workspaces_are_isolated, two_writers_keep_one_event_order,
    lost_sessions_reconnect_and_revalidate, budgeted_event_reads_stop_at_the_budget,
    member_event_filter_fails_closed,
    driver_debug_logs_hold_no_bind_values, sessions_refuse_parameter_logging,
    hosted_board_scope_contract, token_rotation_contract, sole_admin_departure_contract,
    server_logs_hold_no_sentinels, stalled_reconnect_frees_the_poll,
    rows_and_workspace_are_checked_in_each_transaction, writes_retry_serialization_failures,
    sessions_close_after_the_store, host_lists_follow_the_driver_rules,
    queued_delegate_write_checks_expiry, queued_demotion_checks_backup_admin_expiry, queued_removal_keeps_expired_sole_admin, queued_add_and_registration_check_expiry, refused_writes_release_the_write_lock, failed_writer_checks_close_the_session,
    hosted_results_refuse_plain_readers,
    agents_contract, shared_board_members_contract, write_time_expiry_contract, member_board_reads_contract, released_alias_keyed_retry_contract, board_roles_last_admin_contract,
    board_watch_membership_cleanup_contract, label_catalog_contract, board_alias_release_contract, settings_patch_contract, membership_and_watches_across_pools,
}

/// The backend-neutral item cases on a fresh workspace each.
mod items {
    use std::{error::Error, future::Future, sync::Arc};

    use board_store::{Store, StoreError, conformance};
    use board_store_postgres::{conformance_store, migrate};
    use postgres::NoTls;

    use crate::{fixture::Workspace, harness::TestResult};

    /// A migrated workspace with the store's grants; drop it after its stores.
    pub(super) fn workspace() -> Result<Workspace, Box<dyn Error>> {
        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        Ok(workspace)
    }

    pub(super) fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    }

    fn case<T, Fut: Future<Output = Result<T, StoreError>>>(
        run: impl FnOnce(Arc<dyn Store>) -> Fut,
    ) -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(run(store))?;
        Ok(())
    }

    macro_rules! contracts {
        ($($case:ident),* $(,)?) => {$(
            #[test]
            fn $case() -> TestResult {
                case(conformance::$case)
            }
        )*};
    }

    // The cases that these item methods carry end to end. The others need
    // methods that this backend does not have yet.
    contracts! {
        board_move_policy_contract, claim_next_concurrency_contract, claim_next_filters_contract,
        default_categories_contract, due_write_contract, estimate_write_contract,
        expired_item_owner_release_contract, heartbeat_idempotency_contract,
        hosted_keyed_create_retry_contract, heartbeat_steal_race_contract, idempotency_contract,
        label_membership_counter_races_contract, open_child_count_races_contract,
        pagination_board_contract, snapshot_read_race_contract, stale_credential_writes_contract,
        unresolved_mentions_contract,
    }
}

/// Claims and preconditions race through two independent pools on one
/// workspace: the workspace write lock lets exactly one writer win.
mod races {
    use std::{error::Error, sync::Arc};

    use board_core::{
        ActorRef, AgentRef, ConflictReason, ItemId, StatusCategory, StatusId, Timestamp,
        TokenDigest,
        input::{ClaimItem, ItemPatch, MoveTo, Position, Precondition, ReleaseItem, SetOwner},
    };
    use board_store::{Store, StoreError, WriteCtx};
    use board_store_postgres::conformance_store;
    use serde_json::{Value, json};

    use super::items::{runtime, workspace};
    use crate::harness::TestResult;

    type Shared = Arc<dyn Store>;

    fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, StoreError> {
        serde_json::from_value(value).map_err(|e| StoreError::Invalid(e.to_string()))
    }

    async fn agent(store: &Shared, name: &str, byte: u8) -> Result<WriteCtx, StoreError> {
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp::now(),
            idempotency: None,
            surface: None,
        };
        let token_digest = TokenDigest::new([byte; 32]);
        let new = input(json!({ "name": name, "kind": "agent" }))?;
        let agent = store.register_agent(&admin, new, token_digest).await?.value;
        let agent = AgentRef::from(&agent);
        let actor = ActorRef::Agent {
            agent,
            token_digest,
        };
        Ok(WriteCtx { actor, ..admin })
    }

    async fn task(
        store: &Shared,
        ctx: &WriteCtx,
        status: StatusId,
        board: &Value,
    ) -> Result<ItemId, StoreError> {
        let new = json!({ "board": board, "kind": "task", "title": "race", "status": status, "creator_level": "none" });
        Ok(store
            .create_item(ctx, input(new)?, None)
            .await?
            .value
            .item
            .id)
    }

    /// One `Ok` and one conflict, in either order.
    fn one_wins<T: std::fmt::Debug>(
        results: (Result<T, StoreError>, Result<T, StoreError>),
    ) -> (T, ConflictReason) {
        match results {
            (Ok(won), Err(StoreError::Conflict(lost)))
            | (Err(StoreError::Conflict(lost)), Ok(won)) => (won, lost),
            results => panic!("expected one winner and one conflict: {results:?}"),
        }
    }

    #[test]
    fn item_claims_and_preconditions_across_pools() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        runtime()?.block_on(async {
            let (alice, bob) = (agent(&left, "race-left", 81).await?, agent(&right, "race-right", 82).await?);
            let ids = (alice.actor.id().ok_or("id")?, bob.actor.id().ok_or("id")?);
            let made = left.create_board(&alice, input(json!({ "slug": "pool-races", "name": "pool races" }))?).await?.value;
            let board = json!(made.board.id);
            right.join_board(&bob, made.board.id).await?;
            let status = |category| made.task_statuses.iter().find(|s| s.category == category).map(|s| s.id).ok_or("status");
            let (queued, review) = (status(StatusCategory::Queued)?, status(StatusCategory::Review)?);
            let none = Precondition::default();

            // One claim of one task wins; the loser names the winner.
            let item = task(&left, &alice, queued, &board).await?;
            let claim = |owner| ClaimItem { owner, to_status: None, message: None, steal: false, reopen: false };
            let (won, lost) = one_wins(tokio::join!(
                left.claim_item(&alice, item, claim(ids.0), none),
                right.claim_item(&bob, item, claim(ids.1), none),
            ));
            let winner = won.value.item.owner.as_ref().ok_or("owner")?.id;
            assert!(matches!(lost, ConflictReason::AlreadyOwned { owner } if owner.id == winner));
            assert_eq!(won.value.item.version, 2);

            // Three claim-next calls for two open tasks: each task once.
            let mut expected = vec![task(&left, &alice, queued, &board).await?, task(&right, &bob, queued, &board).await?];
            let next = |owner| input(json!({ "board": board, "owner": { "Unowned": owner } }));
            let (one, two, three) = tokio::join!(
                left.claim_next_task(&alice, next(ids.0)?),
                right.claim_next_task(&bob, next(ids.1)?),
                left.claim_next_task(&alice, next(ids.0)?),
            );
            let mut claimed: Vec<ItemId> = [one?, two?, three?].into_iter().filter_map(|w| w.value.map(|t| t.item.id)).collect();
            claimed.sort();
            expected.sort();
            assert_eq!(claimed, expected);
            let (first, second) = (expected[0], expected[1]);

            // `if_version`: one edit of the current version wins.
            let version = left.get_item(first).await?.value.card.version;
            let pre = Precondition { if_version: Some(version), ..none };
            let edit = |title: &str| input::<ItemPatch>(json!({ "title": title }));
            let (won, lost) = one_wins(tokio::join!(
                left.update_item(&alice, first, edit("left")?, pre),
                right.update_item(&bob, first, edit("right")?, pre),
            ));
            assert!(matches!(lost, ConflictReason::VersionMismatch { current_version } if current_version == won.value.item.version));

            // `if_status`: one move out of the current column wins.
            let current = left.get_item(second).await?.value.card.status_id;
            let pre = Precondition { if_status: Some(current), ..none };
            let to = |status| MoveTo { status, position: Position::Bottom };
            let (won, lost) = one_wins(tokio::join!(
                left.move_item(&alice, second, to(review), None, pre),
                right.move_item(&bob, second, to(queued), None, pre),
            ));
            assert!(matches!(lost, ConflictReason::StatusMismatch { current_status } if current_status == won.value.item.status_id));

            // `if_owner`: the owner's release races a steal that expects the
            // same owner; the loser sees the owner that the winner left.
            let (owner, thief, thief_id) = if winner == ids.0 { (&alice, &bob, ids.1) } else { (&bob, &alice, ids.0) };
            let pre = Precondition { if_owner: Some(Some(winner)), ..none };
            let steal = SetOwner { owner: Some(thief_id), steal: true, ..SetOwner::default() };
            let results = tokio::join!(
                left.release_item(owner, item, ReleaseItem::default(), pre),
                right.set_owner(thief, item, steal, pre),
            );
            let after = left.get_item(item).await?.value.card.owner.map(|o| o.id);
            match results {
                (Ok(_), Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: None }))) => assert_eq!(after, None),
                (Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: Some(o) })), Ok(_)) => {
                    assert!(o.id == thief_id && after == Some(thief_id));
                }
                results => panic!("expected one owner change: {results:?}"),
            }
            Ok::<_, Box<dyn Error>>(())
        })
    }
}

/// Re-spacing a column writes each card's rank and stored copies in one
/// statement and leaves the child rows of every card untouched.
mod rerank {
    use std::{error::Error, time::Instant};

    use board_core::{ActorRef, AgentRef, EventBody, ItemId, Timestamp, TokenDigest};
    use board_store::WriteCtx;
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::items::{runtime, workspace};
    use crate::harness::TestResult;

    /// The `xmin` of each child row of `item`: a rewrite changes them.
    fn child_rows(
        client: &mut postgres::Client,
        schema: &str,
        item: &str,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let sql = format!(
            "SELECT 'label:'||xmin::text FROM {schema}.item_labels WHERE item_id=$1 UNION ALL \
             SELECT 'link:'||xmin::text FROM {schema}.item_links WHERE item_id=$1 UNION ALL \
             SELECT 'field:'||xmin::text FROM {schema}.item_fields WHERE item=$1 UNION ALL \
             SELECT 'pr:'||xmin::text FROM {schema}.item_pull_requests WHERE item=$1 UNION ALL \
             SELECT 'sub:'||xmin::text FROM {schema}.item_subscribers WHERE item=$1 ORDER BY 1"
        );
        let rows = client.query(&sql, &[&item])?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    #[test]
    fn column_respacing_keeps_child_rows() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (ctx, board, lower) = runtime.block_on(async {
            let admin = WriteCtx { actor: ActorRef::LocalAdmin, now: Timestamp::now(), idempotency: None, surface: None };
            let digest = TokenDigest::new([71; 32]);
            let agent = store.register_agent(&admin, serde_json::from_value(json!({ "name": "rerank-owner", "kind": "agent" }))?, digest).await?.value;
            let watcher = store.register_agent(&admin, serde_json::from_value(json!({ "name": "rerank-watcher", "kind": "agent" }))?, TokenDigest::new([72; 32])).await?.value;
            let ctx = WriteCtx { actor: ActorRef::Agent { agent: AgentRef::from(&agent), token_digest: digest }, ..admin };
            let board = store.create_board(&ctx, serde_json::from_value(json!({ "slug": "rerank", "name": "rerank" }))?).await?.value.board.id;
            let lower = json!({
                "board": board, "kind": "task", "title": "lower", "creator_level": "none",
                "labels": ["kept"], "create_missing": true, "fields": { "team": "core" },
                "links": [{ "kind": "url", "target": "https://example.invalid/kept" }],
                "pull_requests": ["acme/repo#7"], "subscribers": [watcher.id],
            });
            let lower = store.create_item(&ctx, serde_json::from_value(lower)?, None).await?.value.item.id;
            let upper = json!({ "board": board, "kind": "task", "title": "upper", "creator_level": "none" });
            store.create_item(&ctx, serde_json::from_value(upper)?, None).await?;
            Ok::<_, Box<dyn Error>>((ctx, board, lower))
        })?;
        let mut admin = workspace.admin()?;
        let before = child_rows(&mut admin, &workspace.schema, &lower.to_string())?;
        assert_eq!(before.len(), 5, "{before:?}");
        // Each card after `lower` takes a longer rank, until the column is
        // spaced again.
        let (reranks, elapsed) = runtime.block_on(async {
            for index in 0..400 {
                let gap = json!({ "board": board, "kind": "task", "title": format!("gap {index}"),
                    "creator_level": "none", "position": { "after": lower } });
                let started = Instant::now();
                let written = store
                    .create_item(&ctx, serde_json::from_value(gap)?, None)
                    .await?;
                let reranks = written
                    .events
                    .iter()
                    .filter(|e| matches!(e.body, EventBody::ColumnReranked { .. }))
                    .count();
                if reranks > 0 {
                    return Ok::<_, Box<dyn Error>>((reranks, started.elapsed()));
                }
            }
            Err("the column was never spaced again".into())
        })?;
        eprintln!("column of 373 cards spaced again in {elapsed:?}");
        assert_eq!(reranks, 1);
        assert!(elapsed.as_secs() < 5, "re-spacing took {elapsed:?}");
        assert_eq!(
            child_rows(&mut admin, &workspace.schema, &lower.to_string())?,
            before
        );
        runtime.block_on(async {
            let detail = store.get_item(lower).await?.value;
            assert_eq!(
                (
                    detail.card.labels.len(),
                    detail.links.len(),
                    detail.card.fields.len()
                ),
                (1, 1, 1)
            );
            assert_eq!(
                (detail.card.pull_requests.len(), detail.subscribers.len()),
                (1, 1)
            );
            let page = store
                .get_board_view(board, board_core::ItemKind::Task, 200)
                .await?;
            let ranks: Vec<String> = page.columns[0]
                .items
                .iter()
                .map(|c| c.rank.to_string())
                .collect();
            assert!(ranks.iter().all(|rank| rank.len() <= 3), "{ranks:?}");
            let first: Vec<ItemId> = page.columns[0].items.iter().take(1).map(|c| c.id).collect();
            assert_eq!(first, vec![lower]);
            let stored = store
                .get_item(page.columns[0].items[1].id)
                .await?
                .value
                .card;
            assert_eq!(stored.rank, page.columns[0].items[1].rank);
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(())
    }
}
