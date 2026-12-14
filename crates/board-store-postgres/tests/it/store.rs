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
        heartbeat_steal_race_contract, hosted_keyed_create_retry_contract, idempotency_contract,
        label_membership_counter_races_contract, member_item_statuses_contract,
        open_child_count_races_contract, pagination_board_contract, snapshot_read_race_contract,
        stale_credential_writes_contract, unresolved_mentions_contract,
    }
}

/// Agents and JSON-built inputs for the PostgreSQL item tests.
mod fixtures {
    use std::sync::Arc;

    use board_core::{ActorRef, AgentRef, Timestamp, TokenDigest};
    use board_store::{Store, StoreError, WriteCtx};
    use serde_json::{Value, json};

    pub(super) fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, StoreError> {
        serde_json::from_value(value).map_err(|e| StoreError::Invalid(e.to_string()))
    }

    /// A registered agent's context.
    pub(super) async fn agent(
        store: &Arc<dyn Store>,
        name: &str,
        byte: u8,
    ) -> Result<WriteCtx, StoreError> {
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp::now(),
            idempotency: None,
            surface: None,
        };
        let token_digest = TokenDigest::new([byte; 32]);
        let new = input(json!({ "name": name, "kind": "agent" }))?;
        let agent = AgentRef::from(&store.register_agent(&admin, new, token_digest).await?.value);
        Ok(WriteCtx {
            actor: ActorRef::Agent {
                agent,
                token_digest,
            },
            ..admin
        })
    }
}

/// Re-spacing a column writes each card's rank and stored copies in one
/// statement and leaves the child rows of every card untouched.
mod rerank {
    use std::{error::Error, time::Instant};

    use board_core::{EventBody, ItemId};
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    /// The `xmin` of each child row of `item`: a rewrite changes them.
    pub(super) fn child_rows(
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
            let (ctx, watcher) = (agent(&store, "rerank-owner", 71).await?, agent(&store, "rerank-watcher", 72).await?);
            let board = store.create_board(&ctx, input(json!({ "slug": "rerank", "name": "rerank" }))?).await?.value.board.id;
            let lower = json!({
                "board": board, "kind": "task", "title": "lower", "creator_level": "none",
                "labels": ["kept"], "create_missing": true, "fields": { "team": "core" },
                "links": [{ "kind": "url", "target": "https://example.invalid/kept" }],
                "pull_requests": ["acme/repo#7"], "subscribers": [watcher.actor.id()],
            });
            let lower = store.create_item(&ctx, input(lower)?, None).await?.value.item.id;
            let upper = json!({ "board": board, "kind": "task", "title": "upper", "creator_level": "none" });
            store.create_item(&ctx, input(upper)?, None).await?;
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
                let written = store.create_item(&ctx, input(gap)?, None).await?;
                let rerank = |e: &&std::sync::Arc<board_core::Event>| {
                    matches!(e.body, EventBody::ColumnReranked { .. })
                };
                let reranks = written.events.iter().filter(rerank).count();
                if reranks > 0 {
                    return Ok::<_, Box<dyn Error>>((reranks, started.elapsed()));
                }
            }
            Err("the column was never spaced again".into())
        })?;
        eprintln!("column of 373 cards spaced again in {elapsed:?}");
        assert_eq!(reranks, 1);
        assert!(elapsed.as_secs() < 5, "re-spacing took {elapsed:?}");
        let after = child_rows(&mut admin, &workspace.schema, &lower.to_string())?;
        assert_eq!(after, before);
        let (id, rank, detail) = runtime.block_on(async {
            let detail = store.get_item(lower).await?.value;
            let (card, links) = (&detail.card, detail.links.len());
            assert_eq!((card.labels.len(), links, card.fields.len()), (1, 1, 1));
            let subscribers = detail.subscribers.len();
            assert_eq!((card.pull_requests.len(), subscribers), (1, 1));
            let page = store
                .get_board_view(board, board_core::ItemKind::Task, 200)
                .await?;
            let cards = &page.columns[0].items;
            let ranks: Vec<String> = cards.iter().map(|c| c.rank.to_string()).collect();
            assert!(ranks.iter().all(|rank| rank.len() <= 3), "{ranks:?}");
            let first: Vec<ItemId> = cards.iter().take(1).map(|c| c.id).collect();
            assert_eq!(first, vec![lower]);
            let stored = store.get_item(cards[1].id).await?.value.card;
            assert_eq!(stored.rank, cards[1].rank);
            // The card at index 260 is in the second re-spacing chunk.
            let query =
                input::<board_core::input::ItemQuery>(json!({ "board": board, "kind": "task" }))?;
            let page = |after| board_core::PageRequest { limit: 200, after };
            let first = store.list_items(query.clone(), page(None)).await?;
            let second = store.list_items(query, page(first.next)).await?;
            let card = second.items.get(60).ok_or("no card at index 260")?;
            let detail = store.get_item(card.id).await?.value.card.rank;
            Ok::<_, Box<dyn Error>>((card.id, card.rank.to_string(), detail.to_string()))
        })?;
        let sql = format!("SELECT rank FROM {}.items WHERE id=$1", workspace.schema);
        let raw: String = admin.query_one(&sql, &[&id.to_string()])?.get(0);
        assert!(
            rank.len() <= 3 && rank == detail && rank == raw,
            "{rank} {detail} {raw}"
        );
        Ok(())
    }
}

/// A heartbeat writes the owner's activity time in the item row, its
/// stored card and its detail, and leaves the child rows of the item alone.
mod heartbeat {
    use std::error::Error;

    use board_core::{EventBody, ItemKind, PageRequest};
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
        rerank::child_rows,
    };
    use crate::harness::TestResult;

    #[test]
    fn heartbeat_writes_only_the_activity_time() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (ctx, board, item) = runtime.block_on(async {
            let (ctx, watcher) = (
                agent(&store, "beat-owner", 91).await?,
                agent(&store, "beat-watcher", 92).await?,
            );
            let board = store
                .create_board(&ctx, input(json!({ "slug": "beat", "name": "beat" }))?)
                .await?
                .value
                .board
                .id;
            let new = json!({
                "board": board, "kind": "task", "title": "beat", "creator_level": "none",
                "owner": ctx.actor.id(), "labels": ["kept"], "create_missing": true,
                "fields": { "team": "core" }, "pull_requests": ["acme/repo#7"],
                "links": [{ "kind": "url", "target": "https://example.invalid/kept" }],
                "subscribers": [watcher.actor.id()],
            });
            let item = store.create_item(&ctx, input(new)?, None).await?.value.item;
            Ok::<_, Box<dyn Error>>((ctx, board, item))
        })?;
        let mut admin = workspace.admin()?;
        let before = child_rows(&mut admin, &workspace.schema, &item.id.to_string())?;
        assert_eq!(before.len(), 5, "{before:?}");
        let mut beat_ctx = ctx.clone();
        beat_ctx.now = board_core::Timestamp(item.owner_active_at.ok_or("activity")?.0 + 1_000);
        let beat = runtime.block_on(store.heartbeat_item(&beat_ctx, item.id))?;
        let at = beat.value.owner_active_at.ok_or("activity")?;
        assert_eq!(at, beat_ctx.now);
        assert!(
            matches!(beat.events[..], [ref e] if matches!(e.body, EventBody::OwnerActivity { at: a, .. } if a == at))
        );
        assert_eq!(
            (beat.value.version, beat.value.updated_at),
            (item.version, item.updated_at)
        );
        assert_eq!(
            child_rows(&mut admin, &workspace.schema, &item.id.to_string())?,
            before
        );
        let sql = format!(
            "SELECT owner_active_at,(card::jsonb->>'owner_active_at')::int8,\
             (data::jsonb->>'owner_active_at')::int8 FROM {}.items WHERE id=$1",
            workspace.schema
        );
        let row = admin.query_one(&sql, &[&item.id.to_string()])?;
        let stored: (Option<i64>, i64, i64) = (row.get(0), row.get(1), row.get(2));
        assert_eq!(stored, (Some(at.0), at.0, at.0));
        runtime.block_on(async {
            let detail = store.get_item(item.id).await?.value;
            assert_eq!(detail.card.owner_active_at, Some(at));
            let (card, subscribers) = (&detail.card, detail.subscribers.len());
            assert_eq!(
                (
                    card.labels.len(),
                    card.fields.len(),
                    card.pull_requests.len()
                ),
                (1, 1, 1)
            );
            assert_eq!(
                (detail.links.len(), subscribers, card.subscriber_count),
                (1, 1, 1)
            );
            let query =
                input::<board_core::input::ItemQuery>(json!({ "board": board, "kind": "task" }))?;
            let listed = store.list_items(query, PageRequest::first()).await?;
            assert_eq!(listed.items[0].owner_active_at, Some(at));
            let view = store.get_board_view(board, ItemKind::Task, 10).await?;
            let card = view
                .columns
                .iter()
                .flat_map(|c| &c.items)
                .find(|c| c.id == item.id)
                .ok_or("card")?;
            assert_eq!(card.owner_active_at, Some(at));
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(())
    }
}

/// Owned items are released in one statement: by member removal (open
/// items on that board, after the membership event) and by disabling the
/// owner (every item), in id order, with child rows untouched.
mod release {
    use std::{error::Error, time::Instant};

    use board_core::{AgentLookup, EventBody, HandOffReason, ItemId, StatusCategory};
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
        rerank::child_rows,
    };
    use crate::harness::TestResult;

    /// The items that `written` releases, in event order.
    fn released(events: &[std::sync::Arc<board_core::Event>]) -> Vec<(ItemId, HandOffReason)> {
        let item = |e: &std::sync::Arc<board_core::Event>| match &e.body {
            EventBody::ItemReleased {
                item,
                reason: Some(reason),
                ..
            } => Some((item.id, *reason)),
            _ => None,
        };
        events.iter().filter_map(item).collect()
    }

    #[test]
    fn owned_items_release_in_one_statement() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (admin, owner) = runtime.block_on(async {
            Ok::<_, Box<dyn Error>>((
                agent(&store, "release-admin", 61).await?,
                agent(&store, "release-owner", 62).await?,
            ))
        })?;
        let owner_id = owner.actor.id().ok_or("owner")?;
        let (a, b, done, kept) = runtime.block_on(async {
            let board = |slug: &str| input::<board_core::input::NewBoard>(json!({ "slug": slug, "name": slug }));
            let a = store.create_board(&admin, board("release-a")?).await?.value;
            let b = store.create_board(&admin, board("release-b")?).await?.value;
            let done = a.task_statuses.iter().find(|s| s.category == StatusCategory::Done).ok_or("done")?.id;
            let task = |board, status: Option<board_core::StatusId>| input(json!({ "board": board, "kind": "task", "title": "owned",
                "owner": owner_id, "status": status, "creator_level": "none", "labels": ["kept"], "create_missing": true }));
            let mut open = Vec::new();
            for _ in 0..3 { open.push(store.create_item(&admin, task(a.board.id, None)?, None).await?.value.item.id); }
            let finished = store.create_item(&admin, task(a.board.id, Some(done))?, None).await?.value.item.id;
            let elsewhere = store.create_item(&admin, task(b.board.id, None)?, None).await?.value.item.id;
            Ok::<_, Box<dyn Error>>((open, b.board.id, finished, elsewhere))
        })?;
        let mut db = workspace.admin()?;
        let before = child_rows(&mut db, &workspace.schema, &a[0].to_string())?;
        let removed = runtime.block_on(async {
            let lookup = AgentLookup::Id(owner_id);
            store
                .remove_member(
                    &admin,
                    store.get_item(a[0]).await?.value.card.board_id,
                    lookup,
                    true,
                )
                .await
        })?;
        assert!(matches!(
            removed.events[0].body,
            EventBody::MemberLeft { released: true, .. }
        ));
        let mut expected = a.clone();
        expected.sort_by_key(ToString::to_string);
        let reason = HandOffReason::MemberRemoved;
        assert_eq!(
            released(&removed.events[1..]),
            expected.iter().map(|id| (*id, reason)).collect::<Vec<_>>()
        );
        assert_eq!(
            child_rows(&mut db, &workspace.schema, &a[0].to_string())?,
            before
        );
        // Hundreds of owned items: one release statement and one event insert.
        let (elapsed, events) = runtime.block_on(async {
            // A done item and another board's item keep their owner after the removal.
            for id in [done, kept] { assert!(store.get_item(id).await?.value.card.owner.is_some()); }
            let mut owned = vec![kept, done];
            for index in 0..300 {
                let new = input(json!({ "board": b, "kind": "task", "title": format!("bulk {index}"), "owner": owner_id, "creator_level": "none" }))?;
                owned.push(store.create_item(&admin, new, None).await?.value.item.id);
            }
            owned.sort_by_key(ToString::to_string);
            let started = Instant::now();
            let local = board_store::WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..admin.clone() };
            let disabled = store.disable_agent(&local, owner_id).await?;
            let reason = HandOffReason::AgentDisabled;
            assert_eq!(released(&disabled.events), owned.iter().map(|id| (*id, reason)).collect::<Vec<_>>());
            for id in [kept, owned[150]] { assert_eq!(store.get_item(id).await?.value.card.owner, None); }
            assert_eq!(store.get_item(done).await?.value.card.owner, None);
            Ok::<_, Box<dyn Error>>((started.elapsed(), disabled.events.len()))
        })?;
        eprintln!("{events} events; 301 items released in {elapsed:?}");
        assert!(elapsed.as_secs() < 5, "release took {elapsed:?}");
        Ok(())
    }
}

/// Member-scoped item reads resolve and read in one snapshot; an item on a
/// board outside the reader's grants is missing.
mod scoped {
    use std::error::Error;

    use board_core::{BoardRef, ItemKey, ItemKind, ItemRef, PageRequest, StatusName, StatusRef};
    use board_store::{ItemListRefs, StoreError};
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    fn missing<T>(result: &Result<T, StoreError>) -> bool {
        matches!(result, Err(StoreError::NotFound { .. }))
    }

    #[test]
    fn member_item_reads() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (item, reader, ctx, a) = runtime.block_on(async {
            let (member, outsider) = (agent(&store, "scoped-member", 51).await?, agent(&store, "scoped-outsider", 52).await?);
            let board = store.create_board(&member, input(json!({ "slug": "scoped", "name": "scoped" }))?).await?.value.board.id;
            let new = json!({ "board": board, "kind": "task", "title": "scoped", "key": "scoped-key", "creator_level": "none" });
            let fingerprint = board_core::Fingerprint::from_bytes([5; 32]);
            let item = store.create_item(&member, input(new)?, Some(fingerprint)).await?.value.item.id;
            let by_key = ItemRef::Key(BoardRef::Id(board), ItemKey::parse("scoped-key")?);
            let backlog = StatusRef::Name(StatusName::parse("backlog")?);
            let query = input::<board_core::input::ItemQuery>(json!({ "board": board, "kind": "task" }))?;
            for (reader, member) in [(member.actor.id().ok_or("id")?, true), (outsider.actor.id().ok_or("id")?, false)] {
                let resolved = store.resolve_item_for_member(&by_key, reader).await;
                let detail = store.get_item_for_member(&by_key, reader).await;
                let prepared = store.get_item_and_statuses_for_member(&ItemRef::Id(item), [Some(&backlog), None], reader).await;
                let list = store.list_items_for_member(query.clone(), ItemListRefs { status: Some(backlog.clone()), parent: None, project: None }, PageRequest::first(), reader).await;
                let view = store.get_board_view_for_member(board, ItemKind::Task, 10, reader).await;
                let revision = store.get_description_revision_for_member(&by_key, 1, reader).await;
                if member {
                    assert_eq!((resolved?, detail?.value.card.id), (item, item));
                    let (snapshot, [status, _]) = prepared?;
                    assert_eq!((snapshot.value.card.id, status), (item, Some(snapshot.value.card.status_id)));
                    assert_eq!(list?.items.iter().map(|c| c.id).collect::<Vec<_>>(), vec![item]);
                    assert_eq!(view?.columns[0].items[0].id, item);
                    assert_eq!(revision?.value.item, item);
                } else {
                    assert!(missing(&resolved) && missing(&detail) && missing(&prepared));
                    assert!(missing(&list) && missing(&view) && missing(&revision));
                }
            }
            Ok::<_, Box<dyn Error>>((item, member.actor.id().ok_or("id")?, member, board))
        })?;
        // A failed membership read is an error, not a missing item.
        let mut admin = workspace.admin()?;
        runtime.block_on(async {
            let (s, on) = (&workspace.schema, || board_store::write_scope::Target::Board(BoardRef::Id(a)));
            let b = store.create_board(&ctx, input(json!({ "slug": "scoped-b", "name": "b" }))?).await?.value.board.id;
            let moved = store.create_item(&ctx, input(json!({ "board": b, "kind": "task", "title": "b", "creator_level": "none" }))?, None).await?.value.item.id;
            let other = agent(&store, "scoped-other", 53).await?;
            let c = store.create_board(&other, input(json!({ "slug": "scoped-c", "name": "c" }))?).await?.value.board.id;
            let secret = store.create_item(&other, input(json!({ "board": c, "kind": "task", "title": "c", "creator_level": "none" }))?, None).await?.value.item.id;
            tokio::task::block_in_place(|| admin.batch_execute(&format!("CREATE FUNCTION {s}.boom() RETURNS bool LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$; \
                ALTER TABLE {s}.board_members ENABLE ROW LEVEL SECURITY; CREATE POLICY boom ON {s}.board_members USING (board_id <> '{b}' OR {s}.boom()); \
                INSERT INTO {s}.item_key_aliases VALUES ('{a}', 'moved', '{moved}'), ('{a}', 'secret', '{secret}'); INSERT INTO {s}.item_aliases VALUES ('{a}', 999, '{moved}')")))?;
            let key = json!({ "board": a, "kind": "task", "title": "k", "key": "moved", "creator_level": "none" });
            let resolved = board_store::write_scope::run(reader, "resolve_item", on(), store.resolve_item(&ItemRef::Id(moved))).await.map(drop);
            let read = board_store::write_scope::run(reader, "get_item", on(), store.get_item(moved)).await.map(drop);
            store.set_admin_grants_only(true);
            let replayed = board_store::write_scope::run(reader, "create_item", on(), store.create_item(&ctx, input(key)?, Some(board_core::Fingerprint::from_bytes([5; 32])))).await.map(drop);
            store.set_admin_grants_only(false);
            assert!([&resolved, &read, &replayed].iter().all(|r| matches!(r, Err(StoreError::Internal(_)))), "{resolved:?} {read:?} {replayed:?}");
            // An alias on a granted board names an item on another board.
            let by_key = |key| ItemKey::parse(key).map(|key| ItemRef::Key(BoardRef::Id(a), key));
            let keyed = board_store::write_scope::run(reader, "resolve_item", on(), store.resolve_item(&by_key("moved")?)).await;
            let numbered = board_store::write_scope::run(reader, "resolve_item", on(), store.resolve_item(&ItemRef::Number(BoardRef::Id(a), 999))).await;
            let ungranted = board_store::write_scope::run(reader, "resolve_item", on(), store.resolve_item(&by_key("secret")?)).await;
            let found = matches!((&keyed, &numbered, &ungranted), (Err(StoreError::Internal(_)), Err(StoreError::Internal(_)), Err(StoreError::NotFound { what: "item" })));
            assert!(found, "{keyed:?} {numbered:?} {ungranted:?}");
            Ok::<_, Box<dyn Error>>(())
        })?;
        // A stored row that cannot be read is an internal error, not a
        // missing item.
        let sql = format!(
            "UPDATE {}.items SET data='{{' WHERE id=$1",
            workspace.schema
        );
        workspace.admin()?.execute(&sql, &[&item.to_string()])?;
        let read = runtime.block_on(store.get_item_for_member(&ItemRef::Id(item), reader));
        assert!(matches!(read, Err(StoreError::Internal(_))), "{read:?}");
        Ok(())
    }
}

/// Hosted item writes check their item targets and the items that the
/// request resolved in the write transaction; a keyed replay checks them
/// again and is refused once the grant is gone.
mod hosted {
    use std::error::Error;

    use board_core::{
        AgentLookup, BoardRef, BoardRole, ConflictReason, EventBody, Fingerprint, IdempotencyKey,
        ItemRef, StatusCategory,
        input::{ClaimItem, ItemPatch, MoveTo, Position, Precondition, ReleaseItem, SetOwner},
    };
    use board_store::{
        ForbiddenReason, Idempotency, StoreError, WriteCtx,
        write_scope::{Target, run},
    };
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    fn keyed(ctx: &WriteCtx, key: &str, method: &str, byte: u8) -> Result<WriteCtx, StoreError> {
        let key = IdempotencyKey::parse(key).map_err(|e| StoreError::Invalid(e.to_string()))?;
        let fingerprint = Fingerprint::from_bytes([byte; 32]);
        #[rustfmt::skip]
        let idempotency = Some(Idempotency { key, method: method.into(), fingerprint });
        Ok(WriteCtx {
            idempotency,
            ..ctx.clone()
        })
    }

    /// Hosted moves, claims, owner changes, releases and heartbeats: an
    /// outsider sees a missing item (at the gate and in the transaction), a
    /// member's refusals keep their reason, a keyed replay checks the grant,
    /// the admin grant and the claimed item again, and a stored row that
    /// cannot be read is an internal error.
    #[test]
    fn hosted_moves_claims_and_owners() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (board, gone, kept, editor) = runtime.block_on(async {
            let (owner, editor, outsider) = (agent(&store, "hosted-move-owner", 34).await?, agent(&store, "hosted-move-editor", 35).await?, agent(&store, "hosted-move-outsider", 36).await?);
            let (own, eid, oid) = (owner.actor.id().ok_or("id")?, editor.actor.id().ok_or("id")?, outsider.actor.id().ok_or("id")?);
            let made = store.create_board(&owner, input(json!({ "slug": "hosted-moves", "name": "moves" }))?).await?.value;
            let board = made.board.id;
            store.add_member(&owner, board, AgentLookup::Id(eid), Some(BoardRole::Member)).await?;
            let status = |category| made.task_statuses.iter().find(|s| s.category == category).map(|s| s.id).ok_or("status");
            let (queued, review) = (status(StatusCategory::Queued)?, status(StatusCategory::Review)?);
            let task = |board, title: &str, owner: Option<board_core::AgentId>| input::<board_core::input::NewItem>(json!({ "board": board, "kind": "task", "title": title, "status": queued, "owner": owner, "creator_level": "none" }));
            let item = store.create_item(&owner, task(board, "a", None)?, None).await?.value.item.id;
            let next = store.create_item(&owner, task(board, "b", None)?, None).await?.value.item.id;
            let owned = store.create_item(&owner, task(board, "c", Some(own))?, None).await?.value.item.id;
            let elsewhere = store.create_board(&outsider, input(json!({ "slug": "hosted-moves-other", "name": "other" }))?).await?.value.board.id;
            let theirs = json!({ "board": elsewhere, "kind": "task", "title": "theirs", "creator_level": "none" });
            let theirs = store.create_item(&outsider, input(theirs)?, None).await?.value.item.id;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let (none, at) = (Precondition::default(), |id| Target::Item(ItemRef::Id(id), None));
            let on = |board| Target::Board(BoardRef::Id(board));
            let to = |status| MoveTo { status, position: Position::Bottom };
            let claim = |owner| ClaimItem { owner, to_status: None, message: None, steal: false, reopen: false };
            let assign = |owner| SetOwner { owner: Some(owner), ..SetOwner::default() };
            let next_for = |owner, min: Option<&str>| input::<board_core::input::ClaimNext>(json!({ "board": board, "owner": { "Unowned": owner }, "min_priority": min }));
            // An outsider sees no item: at the gate, and in the transaction
            // when its scope names its own item or board.
            for scope in [at(item), at(theirs)] {
                let s = || scope.clone();
                let refused = [
                    run(oid, "move_item", s(), store.move_item(&outsider, item, to(review), None, none)).await.map(drop),
                    run(oid, "claim_item", s(), store.claim_item(&outsider, item, claim(oid), none)).await.map(drop),
                    run(oid, "set_owner", s(), store.set_owner(&outsider, item, assign(oid), none)).await.map(drop),
                    run(oid, "release_item", s(), store.release_item(&outsider, item, ReleaseItem::default(), none)).await.map(drop),
                    run(oid, "heartbeat_item", s(), store.heartbeat_item(&outsider, item)).await.map(drop),
                ];
                assert!(refused.iter().all(|r| matches!(r, Err(StoreError::NotFound { what: "item" }))), "{refused:?}");
            }
            for scope in [on(board), on(elsewhere)] {
                let refused = run(oid, "claim_next_task", scope, store.claim_next_task(&outsider, next_for(oid, None)?)).await;
                assert!(matches!(refused, Err(StoreError::NotFound { .. })), "{refused:?}");
            }
            // A member's refusals keep their reason: an owner outside the
            // board needs an admin to join it, and a hosted claim does not
            // enroll its owner.
            let refused = run(eid, "set_owner", at(item), store.set_owner(&editor, item, assign(oid), none)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::AdminRequired { board: b })) if b == board), "{refused:?}");
            let refused = run(eid, "claim_item", at(item), store.claim_item(&editor, item, claim(oid), none)).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::NotAMember { board: b })) if b == board), "{refused:?}");
            // A member claims, heartbeats, moves and releases.
            let ctx = keyed(&editor, "hosted-claim", "claim_item", 1)?;
            let claimed = run(eid, "claim_item", at(item), store.claim_item(&ctx, item, claim(eid), none)).await?;
            let again = run(eid, "claim_item", at(item), store.claim_item(&ctx, item, claim(eid), none)).await?;
            assert!(!claimed.replayed && again.replayed && again.value.item.version == claimed.value.item.version);
            let reused = run(eid, "claim_item", at(item), store.claim_item(&keyed(&editor, "hosted-claim", "claim_item", 2)?, item, claim(eid), none)).await;
            assert!(matches!(reused, Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))), "{reused:?}");
            let beat = run(eid, "heartbeat_item", at(item), store.heartbeat_item(&editor, item)).await?;
            assert!(matches!(beat.events[..], [ref e] if matches!(e.body, EventBody::OwnerActivity { .. })));
            let moved = run(eid, "move_item", at(item), store.move_item(&editor, item, to(review), None, none)).await?;
            assert_eq!(moved.value.item.status_id, review);
            let released = run(eid, "release_item", at(item), store.release_item(&editor, item, ReleaseItem::default(), none)).await?;
            assert_eq!(released.value.item.owner, None);
            // A keyed claim-next replays its task, or its empty result.
            let ctx = keyed(&editor, "hosted-next", "claim_next_task", 3)?;
            let first = run(eid, "claim_next_task", on(board), store.claim_next_task(&ctx, next_for(eid, None)?)).await?;
            let again = run(eid, "claim_next_task", on(board), store.claim_next_task(&ctx, next_for(eid, None)?)).await?;
            let ids = (first.value.as_ref().map(|t| t.item.id), again.value.as_ref().map(|t| t.item.id));
            assert!(again.replayed && ids == (Some(next), Some(next)), "{ids:?}");
            let empty = keyed(&editor, "hosted-empty", "claim_next_task", 4)?;
            let nothing = run(eid, "claim_next_task", on(board), store.claim_next_task(&empty, next_for(eid, Some("urgent"))?)).await?;
            assert!(nothing.value.is_none() && !nothing.replayed);
            // A member's retry replays the empty result, with an urgent task
            // on the board and no new event; a new key claims that task.
            let urgent = json!({ "board": board, "kind": "task", "title": "urgent", "status": queued, "priority": "urgent", "creator_level": "none" });
            let urgent = run(own, "create_item", on(board), store.create_item(&owner, input(urgent)?, None)).await?.value.item.id;
            let head = store.head().await?.seq;
            let replayed = run(eid, "claim_next_task", on(board), store.claim_next_task(&empty, next_for(eid, Some("urgent"))?)).await?;
            assert!(replayed.replayed && replayed.value.is_none() && replayed.events.is_empty());
            assert_eq!(store.head().await?.seq, head);
            let fresh = keyed(&editor, "hosted-urgent", "claim_next_task", 6)?;
            let claimed = run(eid, "claim_next_task", on(board), store.claim_next_task(&fresh, next_for(eid, Some("urgent"))?)).await?;
            assert_eq!(claimed.value.map(|t| t.item.id), Some(urgent));
            // Under the owner policy an admin moves another's task; the
            // keyed replay needs that admin grant again.
            let policy = input::<board_core::BoardPatch>(json!({ "move_policy": "owner" }))?;
            store.update_board(&local, board, policy).await?;
            store.set_member_role(&local, board, AgentLookup::Id(eid), BoardRole::Admin).await?;
            let ctx = keyed(&editor, "hosted-admin-move", "move_item", 5)?;
            run(eid, "move_item", at(owned), store.move_item(&ctx, owned, to(review), None, none)).await?;
            store.set_member_role(&local, board, AgentLookup::Id(eid), BoardRole::Member).await?;
            let refused = run(eid, "move_item", at(owned), store.move_item(&ctx, owned, to(review), None, none)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::AdminRequired { .. }))), "{refused:?}");
            let refused = run(eid, "move_item", at(owned), store.move_item(&editor, owned, to(queued), None, none)).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::OwnerOnly { .. }))), "{refused:?}");
            // After the grant is gone no keyed result replays.
            store.remove_member(&local, board, AgentLookup::Id(eid), false).await?;
            let claim_again = run(eid, "claim_item", at(item), store.claim_item(&keyed(&editor, "hosted-claim", "claim_item", 1)?, item, claim(eid), none)).await;
            let empty_again = run(eid, "claim_next_task", on(board), store.claim_next_task(&empty, next_for(eid, Some("urgent"))?)).await;
            assert!(matches!(claim_again, Err(StoreError::NotFound { .. })) && matches!(empty_again, Err(StoreError::NotFound { .. })), "{claim_again:?} {empty_again:?}");
            store.add_member(&local, board, AgentLookup::Id(eid), Some(BoardRole::Member)).await?;
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn std::error::Error>>((board, next, item, editor))
        })?;
        // A keyed claim-next does not replay a task that is gone, and a row
        // that cannot be read is an internal error, not a missing item.
        let mut admin = workspace.admin()?;
        let s = &workspace.schema;
        admin.execute(
            &format!("DELETE FROM {s}.items WHERE id=$1"),
            &[&gone.to_string()],
        )?;
        admin.execute(
            &format!("UPDATE {s}.items SET data='{{' WHERE id=$1"),
            &[&kept.to_string()],
        )?;
        runtime.block_on(async {
            let eid = editor.actor.id().ok_or("id")?;
            store.set_admin_grants_only(true);
            let next = input::<board_core::input::ClaimNext>(
                json!({ "board": board, "owner": { "Unowned": eid } }),
            )?;
            let ctx = keyed(&editor, "hosted-next", "claim_next_task", 3)?;
            let replay = run(
                eid,
                "claim_next_task",
                Target::Board(BoardRef::Id(board)),
                store.claim_next_task(&ctx, next),
            )
            .await;
            assert!(
                matches!(replay, Err(StoreError::NotFound { what: "item" })),
                "{replay:?}"
            );
            let (at, none) = (
                || Target::Item(ItemRef::Id(kept), None),
                Precondition::default(),
            );
            let to = MoveTo {
                status: board_core::StatusId::new(),
                position: Position::Bottom,
            };
            let claim = ClaimItem {
                owner: eid,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            };
            let broken = [
                run(
                    eid,
                    "move_item",
                    at(),
                    store.move_item(&editor, kept, to, None, none),
                )
                .await
                .map(drop),
                run(
                    eid,
                    "claim_item",
                    at(),
                    store.claim_item(&editor, kept, claim, none),
                )
                .await
                .map(drop),
                run(
                    eid,
                    "set_owner",
                    at(),
                    store.set_owner(&editor, kept, SetOwner::default(), none),
                )
                .await
                .map(drop),
                run(
                    eid,
                    "release_item",
                    at(),
                    store.release_item(&editor, kept, ReleaseItem::default(), none),
                )
                .await
                .map(drop),
                run(
                    eid,
                    "heartbeat_item",
                    at(),
                    store.heartbeat_item(&editor, kept),
                )
                .await
                .map(drop),
            ];
            store.set_admin_grants_only(false);
            assert!(
                broken
                    .iter()
                    .all(|r| matches!(r, Err(StoreError::Internal(_)))),
                "{broken:?}"
            );
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        Ok(())
    }

    #[test]
    fn hosted_item_writes_and_replay() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor) = (agent(&store, "hosted-owner", 31).await?, agent(&store, "hosted-editor", 32).await?);
            let id = editor.actor.id().ok_or("id")?;
            let board = store.create_board(&owner, input(json!({ "slug": "hosted-items", "name": "hosted" }))?).await?.value.board.id;
            store.add_member(&owner, board, AgentLookup::Id(id), Some(BoardRole::Admin)).await?;
            let project = json!({ "board": board, "kind": "project", "title": "p", "creator_level": "none" });
            let project = store.create_item(&owner, input(project)?, None).await?.value.item;
            store.set_admin_grants_only(true);
            // A create whose project the request resolved by number.
            let reference = ItemRef::Number(BoardRef::Id(board), project.number);
            let created = run(id, "create_item", Target::Board(BoardRef::Id(board)), async {
                let project = store.resolve_item(&reference).await?;
                let task = json!({ "board": board, "kind": "task", "title": "t", "project": project, "creator_level": "none" });
                store.create_item(&editor, input(task)?, None).await
            })
            .await?;
            let item = created.value.item.id;
            assert_eq!(created.value.item.project_id.map(board_core::ItemId::from), Some(project.id));
            let at = || Target::Item(ItemRef::Id(item), None);
            let none = Precondition::default();
            let patch = |title: &str| input::<ItemPatch>(json!({ "title": title, "description": title }));
            run(id, "update_item", at(), store.update_item(&editor, item, patch("one")?, none)).await?;
            run(id, "update_item", at(), store.update_item(&editor, item, patch("two")?, none)).await?;
            let purged = run(id, "purge_description_revisions", at(), store.purge_description_revisions(&editor, item)).await?;
            assert_eq!(purged.events.len(), 1);
            // A keyed write replays while the grant holds, and not after.
            let keyed = WriteCtx {
                idempotency: Some(Idempotency {
                    key: IdempotencyKey::parse("hosted-edit")?,
                    method: "update_item".into(),
                    fingerprint: Fingerprint::from_bytes([33; 32]),
                }),
                ..editor.clone()
            };
            let first = run(id, "update_item", at(), store.update_item(&keyed, item, patch("three")?, none)).await?;
            let again = run(id, "update_item", at(), store.update_item(&keyed, item, patch("three")?, none)).await?;
            assert!(!first.replayed && again.replayed);
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.remove_member(&local, board, AgentLookup::Id(id), false).await?;
            let refused = run(id, "update_item", at(), store.update_item(&keyed, item, patch("three")?, none)).await;
            assert!(matches!(refused, Err(StoreError::NotFound { .. })), "{refused:?}");
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }
}

/// Item writes race through two pools on one workspace: one precondition
/// winner, one keyed create, a hosted keyed-create retry that resolves the
/// created item by its key replays, and one winner of each claim.
mod races {
    use std::error::Error;

    use board_core::{
        BoardRef, ConflictReason, Fingerprint, IdempotencyKey, ItemKey, ItemRef,
        input::{ItemPatch, Precondition},
    };
    use board_store::{
        Idempotency, StoreError, WriteCtx,
        write_scope::{Target, run},
    };
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    #[test]
    fn item_preconditions_and_keyed_creates_across_pools() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        runtime()?.block_on(async {
            let (alice, bob) = (agent(&left, "race-left", 81).await?, agent(&right, "race-right", 82).await?);
            let alice_id = alice.actor.id().ok_or("id")?;
            let made = left.create_board(&alice, input(json!({ "slug": "pool-races", "name": "races" }))?).await?.value;
            let board = made.board.id;
            right.join_board(&bob, board).await?;
            let new = json!({ "board": board, "kind": "task", "title": "race", "owner": alice_id, "creator_level": "none" });
            let card = left.create_item(&alice, input(new)?, None).await?.value.item;
            // One edit of the current version, status and owner wins.
            let pre = Precondition { if_version: Some(card.version), if_status: Some(card.status_id), if_owner: Some(Some(alice_id)) };
            let edit = |title: &str| input::<ItemPatch>(json!({ "title": title }));
            let won = match tokio::join!(left.update_item(&alice, card.id, edit("left")?, pre), right.update_item(&bob, card.id, edit("right")?, pre)) {
                (Ok(won), Err(StoreError::Conflict(ConflictReason::VersionMismatch { current_version })))
                | (Err(StoreError::Conflict(ConflictReason::VersionMismatch { current_version })), Ok(won)) => {
                    assert_eq!(current_version, won.value.item.version);
                    won.value.item
                }
                results => return Err(format!("expected one winner: {results:?}").into()),
            };
            let other = made.task_statuses.iter().find(|s| s.id != won.status_id).ok_or("status")?.id;
            let stale = Precondition { if_status: Some(other), ..Precondition::default() };
            let refused = right.update_item(&bob, card.id, edit("stale")?, stale).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::StatusMismatch { .. }))), "{refused:?}");
            let stale = Precondition { if_owner: Some(None), ..Precondition::default() };
            let refused = right.update_item(&bob, card.id, edit("stale")?, stale).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: Some(_) }))), "{refused:?}");
            // Two keyed creates with one fingerprint make one item.
            let keyed = |key: &str| input::<board_core::input::NewItem>(json!({ "board": board, "kind": "task", "title": "keyed", "key": key, "creator_level": "none" }));
            let print = Fingerprint::from_bytes([7; 32]);
            let (one, two) = tokio::join!(left.create_item(&alice, keyed("race")?, Some(print.clone())), right.create_item(&bob, keyed("race")?, Some(print.clone())));
            let (one, two) = (one?.value, two?.value);
            assert!(one.created != two.created && one.item.id == two.item.id);
            // A hosted retry whose key resolves the item that its first try created.
            left.set_admin_grants_only(true);
            let ctx = WriteCtx { idempotency: Some(Idempotency { key: IdempotencyKey::parse("hosted-create")?, method: "create_item".into(), fingerprint: print.clone() }), ..alice.clone() };
            let target = || Target::Board(BoardRef::Id(board));
            let first = run(alice_id, "create_item", target(), left.create_item(&ctx, keyed("hosted")?, Some(print.clone()))).await?;
            let retry = run(alice_id, "create_item", target(), async {
                let reference = ItemRef::Key(BoardRef::Id(board), ItemKey::parse("hosted")?);
                assert_eq!(left.resolve_item(&reference).await?, first.value.item.id);
                left.create_item(&ctx, keyed("hosted")?, Some(print.clone())).await
            })
            .await?;
            assert!(retry.replayed && retry.value.item.id == first.value.item.id);
            left.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// One winner when two pools claim one task, three claim-next calls
    /// share two tasks, and concurrent writes check `if_version`, `if_status`
    /// and `if_owner`.
    #[test]
    fn item_claims_and_preconditions_across_pools() -> TestResult {
        use board_core::{
            ItemId, StatusCategory, StatusId,
            input::{ClaimItem, MoveTo, Position, ReleaseItem, SetOwner},
        };
        /// One `Ok` and one conflict, in either order.
        fn one_wins<T: std::fmt::Debug>(
            results: (Result<T, StoreError>, Result<T, StoreError>),
        ) -> Result<(T, ConflictReason), String> {
            match results {
                (Ok(won), Err(StoreError::Conflict(lost)))
                | (Err(StoreError::Conflict(lost)), Ok(won)) => Ok((won, lost)),
                results => Err(format!("expected one winner and one conflict: {results:?}")),
            }
        }
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        runtime()?.block_on(async {
            let (alice, bob) = (agent(&left, "claim-left", 83).await?, agent(&right, "claim-right", 84).await?);
            let ids = (alice.actor.id().ok_or("id")?, bob.actor.id().ok_or("id")?);
            let made = left.create_board(&alice, input(json!({ "slug": "pool-claims", "name": "claims" }))?).await?.value;
            let board = made.board.id;
            right.join_board(&bob, board).await?;
            let status = |category| made.task_statuses.iter().find(|s| s.category == category).map(|s| s.id).ok_or("status");
            let (queued, review) = (status(StatusCategory::Queued)?, status(StatusCategory::Review)?);
            let none = Precondition::default();
            let task = async |store: &std::sync::Arc<dyn board_store::Store>, ctx: &WriteCtx, status: StatusId| {
                let new = json!({ "board": board, "kind": "task", "title": "race", "status": status, "creator_level": "none" });
                Ok::<ItemId, Box<dyn Error>>(store.create_item(ctx, input(new)?, None).await?.value.item.id)
            };

            // One claim of one task wins; the loser names the winner.
            let item = task(&left, &alice, queued).await?;
            let claim = |owner| ClaimItem { owner, to_status: None, message: None, steal: false, reopen: false };
            let (won, lost) = one_wins(tokio::join!(
                left.claim_item(&alice, item, claim(ids.0), none),
                right.claim_item(&bob, item, claim(ids.1), none),
            ))?;
            let winner = won.value.item.owner.as_ref().ok_or("owner")?.id;
            assert!(matches!(lost, ConflictReason::AlreadyOwned { ref owner } if owner.id == winner), "{lost:?}");
            assert_eq!(won.value.item.version, 2);

            // Three claim-next calls for two open tasks: each task once.
            let mut expected = vec![task(&left, &alice, queued).await?, task(&right, &bob, queued).await?];
            let next = |owner| input::<board_core::input::ClaimNext>(json!({ "board": board, "owner": { "Unowned": owner } }));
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
            ))?;
            assert!(matches!(lost, ConflictReason::VersionMismatch { current_version } if current_version == won.value.item.version), "{lost:?}");

            // `if_status`: one move out of the current column wins.
            let current = left.get_item(second).await?.value.card.status_id;
            let pre = Precondition { if_status: Some(current), ..none };
            let to = |status| MoveTo { status, position: Position::Bottom };
            let (won, lost) = one_wins(tokio::join!(
                left.move_item(&alice, second, to(review), None, pre),
                right.move_item(&bob, second, to(queued), None, pre),
            ))?;
            assert!(matches!(lost, ConflictReason::StatusMismatch { current_status } if current_status == won.value.item.status_id), "{lost:?}");

            // `if_owner`: the owner's release runs with a steal that expects the
            // same owner; the loser sees the owner that the winner left.
            let (owner, thief, thief_id) = if winner == ids.0 { (&alice, &bob, ids.1) } else { (&bob, &alice, ids.0) };
            let pre = Precondition { if_owner: Some(Some(winner)), ..none };
            let steal = SetOwner { owner: Some(thief_id), steal: true, ..SetOwner::default() };
            let (release, take) = if winner == ids.0 { (&left, &right) } else { (&right, &left) };
            let results = tokio::join!(
                release.release_item(owner, item, ReleaseItem::default(), pre),
                take.set_owner(thief, item, steal, pre),
            );
            let after = left.get_item(item).await?.value.card.owner.map(|o| o.id);
            match results {
                (Ok(_), Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: None }))) => assert_eq!(after, None),
                (Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: Some(o) })), Ok(_)) => {
                    assert!(o.id == thief_id && after == Some(thief_id));
                }
                results => return Err(format!("expected one owner change: {results:?}").into()),
            }
            Ok::<_, Box<dyn Error>>(())
        })
    }
}

/// Parent checks read the whole ancestry in one query: a deep chain, a
/// cycle, another board's parent and a missing parent.
mod parents {
    use std::error::Error;

    use board_core::input::{ItemPatch, Precondition};
    use board_store::StoreError;
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    #[test]
    fn ancestry_checks() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let ctx = agent(&store, "parents", 41).await?;
            let board = |slug: &str| input::<board_core::input::NewBoard>(json!({ "slug": slug, "name": slug }));
            let (a, b) = (store.create_board(&ctx, board("parents-a")?).await?.value.board.id, store.create_board(&ctx, board("parents-b")?).await?.value.board.id);
            let task = |board, parent: Option<board_core::TaskId>| input(json!({ "board": board, "kind": "task", "title": "t", "parent": parent, "creator_level": "none" }));
            let task_id = |id: board_core::ItemId| match id { board_core::ItemId::Task(id) => Ok(id), board_core::ItemId::Project(_) => Err("task") };
            let root = task_id(store.create_item(&ctx, task(a, None)?, None).await?.value.item.id)?;
            let mut leaf = root;
            for _ in 0..200 {
                leaf = task_id(store.create_item(&ctx, task(a, Some(leaf))?, None).await?.value.item.id)?;
            }
            let none = Precondition::default();
            let cycle = store.update_item(&ctx, root.into(), input::<ItemPatch>(json!({ "parent": leaf }))?, none).await;
            assert!(matches!(&cycle, Err(StoreError::Invalid(text)) if text == "parent cycle"), "{cycle:?}");
            let across = store.create_item(&ctx, task(b, Some(leaf))?, None).await.map(drop);
            assert!(matches!(&across, Err(StoreError::Invalid(text)) if text == "parent belongs to another board"), "{across:?}");
            let missing = store.create_item(&ctx, task(a, Some(board_core::TaskId::new()))?, None).await.map(drop);
            assert!(matches!(missing, Err(StoreError::NotFound { what: "parent item" })), "{missing:?}");
            Ok::<_, Box<dyn Error>>(())
        })
    }
}
