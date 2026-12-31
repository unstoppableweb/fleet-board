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
    wiki_append_contract, wiki_revision_keyed_replay_contract, wiki_revision_byte_limits_contract,
    wiki_revision_expiry_contract, wiki_revision_rollback_contract, wiki_board_delete_expiry_contract,
    hosted_event_scan_continuation_contract, concurrent_event_order_contract, idempotent_board_replay_contract,
    slug_conflicts_digests_and_statuses,
    hosted_refusal_returns_membership_query_error,
    workspaces_are_isolated, two_writers_keep_one_event_order,
    writer_recovers_after_plan_invalidation_and_reconnect,
    lost_sessions_reconnect_and_revalidate, budgeted_event_reads_stop_at_the_budget,
    first_read_waits_for_the_workspace_lock,
    recovery_readers_share_the_barrier_result, recovery_reuses_readers_after_rollback,
    commit_deadline_requests_replay, commit_reply_deadline_keeps_one_write,
    recovery_reads_events_after_commit, recovery_reads_no_events_after_rollback,
    commit_cancel_reports_unknown_outcome, fatal_commit_conflict_has_no_retry_hint, localized_fatal_commit_conflict_has_no_retry_hint,
    recovery_publishes_only_durable_rows, recovery_snapshot_follows_the_workspace_lock,
    member_event_filter_fails_closed,
    driver_debug_logs_hold_no_bind_values, sessions_refuse_parameter_logging,
    hosted_board_scope_contract, event_scope_index_contract, hosted_inbox_board_filter_contract,
    hosted_inbox_scope_contract, rolled_back_board_deletion_preserves_grants_and_private_cursors,
    send_message_refuses_expired_recipient_atomically,
    token_rotation_contract, sole_admin_departure_contract,
    server_logs_hold_no_sentinels, stalled_reconnect_frees_the_poll,
    rows_and_workspace_are_checked_in_each_transaction,
    writer_fence_refuses_a_mismatched_schema_version,
    lock_ordering_between_writer_and_migrator,
    writes_retry_serialization_failures,
    write_round_trips_do_not_depend_on_recipient_count,
    sessions_close_after_the_store, close_waits_for_dropped_reads, close_gives_up_on_a_stalled_read,
    close_gives_up_on_a_stalled_writer, a_fence_stops_queued_writes_and_a_plain_close_drains,
    a_fence_covers_telemetry_and_a_close_in_progress, fenced_write_on_full_channel,
    reconnect_failure_during_loss_returns_fenced,
    lock_loss_at_commit_trips_fence_and_rolls_back,
    lock_check_error_trips_fence_and_refuses_next_write,
    lock_check_requires_the_backend_start,
    lock_check_ignores_a_lock_in_another_database,
    fence_trip_after_lock_check_sends_no_commit,
    close_ends_after_a_panicking_reconnect, host_lists_follow_the_driver_rules,
    queued_delegate_write_checks_expiry, queued_demotion_checks_backup_admin_expiry, queued_removal_keeps_expired_sole_admin, queued_add_and_registration_check_expiry, refused_writes_release_the_write_lock, failed_writer_checks_close_the_session,
    hosted_results_refuse_plain_readers, hosted_scans_resume_past_hidden_events,
    expiry_marker_rollback_publishes_nothing,
    hosted_scan_issues_one_token,
    agents_contract, shared_board_members_contract, write_time_expiry_contract, member_board_reads_contract, released_alias_keyed_retry_contract, board_roles_last_admin_contract,
    board_watch_membership_cleanup_contract, label_catalog_contract, board_alias_release_contract, settings_patch_contract, membership_and_watches_across_pools,
}

/// The backend-neutral item cases on a fresh workspace each.
mod items {
    use std::{error::Error, future::Future, sync::Arc};

    use board_store::{Store, StoreError, conformance};
    use board_store_postgres::{PgStore, migrate};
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
        let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?
            .with_conformance_page_budget();
        let store = Arc::new(store);
        let runtime = runtime()?;
        runtime.block_on(run(store.clone()))?;
        // Closing needs the only handle: the case holds none after it ends.
        let store = Arc::try_unwrap(store).map_err(|_| "the case kept a store handle")?;
        runtime.block_on(store.close())?;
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
        board_delete_favorites_contract, board_order_contract, board_move_policy_contract, claim_next_concurrency_contract, claim_next_filters_contract,
        default_categories_contract, due_write_contract, estimate_write_contract,
        expired_item_owner_release_contract, favorites_contract, heartbeat_idempotency_contract,
        heartbeat_steal_race_contract, hosted_existing_key_replay_contract,
        hosted_keyed_create_retry_contract, hosted_retained_owner_claim_contract,
        hosted_retry_of_local_write_contract, idempotency_contract,
        label_membership_counter_races_contract, member_item_statuses_contract,
        open_child_count_races_contract, pagination_board_contract, snapshot_read_race_contract,
        stale_credential_writes_contract, unresolved_mentions_contract, viewer_role_contract,
        // Comments, subscribers, history, activity and mentions.
        activity_filters_refused_for_members, activity_hosted_grant_first_contract,
        activity_paging_filters_and_scope_contract,
        bounds_contract, client_session_contract,
        done_claim_reopen_contract,
        history_keyed_replay_race_contract, identity_attribution_contract,
        if_owner_handoff_race_contract, item_history_since_cursor_contract,
        move_rerank_old_rank_contract, newest_first_contract,
        optional_history_fields_compatibility_contract, owner_and_subscriber_history_contract,
        owner_transitions_and_release_contract, precondition_and_retry_races_contract,
        set_owner_to_self_race_contract, write_surface_contract,
        // Waits, relations, duplicates and cross-board moves.
        due_move_board_contract, duplicate_permission_and_races_contract,
        estimate_move_board_contract, move_board_duplicate_cards_contract,
        move_board_hosted_enrollment_contract, move_board_member_limit_contract, move_board_permissions_contract,
        move_board_status_associations_contract, multi_wait_contract,
        multi_wait_concurrency_contract, multi_wait_duplicate_contract,
        related_items_contract, wait_identity_contract,
        wait_lookup_ignores_custom_field_contract, wait_reactivate_concurrency_contract,
        wait_reactivate_duplicate_active_contract, wait_reactivate_stored_text_contract,
        waiting_on_search_contract,
        // Dependencies and claim-next order.
        claim_next_dependencies_contract, claim_next_ordering_contract, dependencies_contract,
        dependency_cycle_race_contract, cross_board_dependency_recount_contract,
        member_history_dependency_counts_contract,
        hosted_dependent_capacity_contract, duplicate_repoint_large_closure_contract,
        cross_board_dependency_contract, dependency_counter_maintenance_contract,
        duplicate_dependency_repoint_contract, duplicate_replacement_and_deletion_contract,
        owner_activity_queries_contract, owner_activity_refresh_contract, owner_preconditions_contract,
        disable_agent_releases_owned_items_contract,
        // Resolve refs, title search and filter catalog.
        resolve_items_contract, title_search_contract,
        filter_catalog_contract,
        // Label deletes and status changes and deletes with items.
        duplicate_status_role_contract, item_change_values_contract, labels_contract,
        status_category_completion_contract, status_delete_rank_contract,
        // Direct inbox: send, list, read, mark, hook, ack, pagination,
        // idempotency replay, settings patch and retention pruning.
        inbox_direct_contract,
        inbox_retention_horizon_contract,
        send_message_expired_recipient_contract,
        inbox_keyed_replay_and_settings_patch_contract,
        delivery_hook_contract,
        delivery_hook_ack_race_contract,
        // Push delivery: outbox, channels, probes, health and repoint.
        delivery_batch_cap_contract,
        delivery_degrade_escalation_contract,
        delivery_escalate_to_validation_contract,
        delivery_exclusion_contract,
        delivery_exclusion_lift_contract,
    delivery_lanes_always_immediate_contract,
    delivery_lanes_contract,
    delivery_lanes_failure_contract,
    delivery_lanes_order_contract,
    delivery_lanes_quiet_contract,
    delivery_lanes_race_contract,
    mentions_notice_routing_and_hourly_cap_contract,
        delivery_last_delivery_contract,
        delivery_last_error_contract,
        delivery_lease_reclaim_notice_contract,
        delivery_lease_renewal_contract,
        delivery_one_pass_reclaims_two_expired_batches,
        delivery_outbox_contract,
        delivery_probe_claim_race_contract,
        delivery_probe_schedule_contract,
        delivery_quiet_window_contract,
        delivery_reclaim_disable_contract,
        delivery_recovery_drain_contract,
        delivery_recovery_rearm_contract,
        delivery_repoint_contract,
        delivery_urgency_contract,
        delivery_wait_accounting_contract,
        hosted_delivery_scope_contract, hosted_delivery_watch_contract,
        hosted_notice_scope_contract, hosted_duplicate_summary_contract,
        hosted_delivery_notice_text_contract, wait_delivery_source_deletion_contract,
        hosted_new_comment_notice_grant_contract,
        hosted_delivery_retry_scope_contract,
        hosted_wait_delivery_retry_contract,
        attachment_usage_contract, attachment_quota_contract, delete_blob_erasure_contract,
        hosted_keyed_board_delete_replay_contract, hosted_delete_replay_after_parent_delete_contract,
        hosted_keyed_item_delete_replay_contract,
        attachment_comment_limit_contract, attachment_crud_contract,
        attachment_idempotency_contract, attachment_if_board_contract, attachment_key_contract,
        attachment_owner_activity_contract, attachment_permissions_contract,
        attachment_storage_full_contract, attachment_total_usage_contract,
        idempotency_method_contract, move_board_dependencies_and_quota_contract,
        inbox_board_access_local_contract, comment_threads_contract,
        mentions_side_effects_and_current_search_contract,
        inbox_overflow_contract, inbox_notifications_contract, inbox_races_contract,
        wait_reactivate_contract, wait_target_expired_contract,
        wait_target_expired_stored_text_contract, wait_target_expired_concurrency_contract,
        wait_target_expired_delivery_contract,
        structured_wait_answer_race_contract, dependency_notifications_contract,
        duplicate_mark_and_reopen_contract, move_board_people_notifications_contract,
        board_watch_levels_and_membership_contract, board_watch_deduplication_contract,
        admin_on_behalf_of_event_and_self_notice_contract, board_watch_create_race_contract,
        board_watch_expiry_boundary_contract,
        creator_subscription_contract, mentions_caps_changes_and_mentioners_contract,
        mentions_concurrent_subscriber_limit_contract,
        mentions_pair_rate_limit_and_replay_contract,
        mentions_rate_limited_comment_fallback_contract, mentions_resolution_bounds_contract,
        // Comment threads, edits, revisions and reactions; full delete contract.
        comment_delete_contract, wait_answered_comment_delete_contract,
        comment_edit_contract, comment_edit_participants_contract,
        commit_generation_contract, comment_reactions_contract, comment_thread_races_contract,
        wiki_board_delete_contract, board_aliases_contract, board_roles_admin_operations_contract,
        membership_ownership_contract,
        item_key_precondition_contract, idempotency_lookup_contract, comments_counters_contract,
        projects_messages_instructions_contract, atomic_key_replay_contract,
        item_patch_and_timestamps_contract, open_child_count_contract,
        move_board_races_contract, move_board_identity_aliases_history_contract,
        project_activity_history_contract, description_revisions_contract, pull_request_search_contract,
        item_delete_redaction_contract, board_delete_redaction_contract,
        item_delete_quote_contract, item_delete_quote_subject_contract,
        item_delete_former_canonical_contract, item_delete_purged_summary_contract,
        query_items_paging_race_contract,
        query_items_filter_contract, query_items_order_contract,
        query_items_small_set_contract,
        query_items_scope_snapshot_contract, stats_contract, stats_member_scoping_contract,
        unified_column_contract, query_groups_contract, facet_counts_contract,
        grouped_paging_change_contract, grouped_scope_snapshot_contract,
        milestone_catalog_contract, run_milestone_set_contract,
        milestone_exit_and_redaction_contract,
    }

    #[test]
    fn milestone_assignment_and_delete_contract() -> TestResult {
        case(|store| {
            Box::pin(conformance::milestone_assignment_and_delete_contract_for(
                store,
                Some(board_core::StatusCategory::Active),
                "board",
            ))
        })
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
            client_session: None,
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

mod child_rows {
    use board_core::{SubscriptionLevel, input::Precondition};
    use board_store_postgres::store_tests::capturing_store;
    use serde_json::{Value, json};

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    enum Edit {
        AssignWatcher,
        RaiseLevel,
        Patch(Value),
    }

    fn edits(table: &str, query: &str, steps: [Edit; 3], expected: [&str; 2]) -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let runtime = runtime()?;
        let ctx = runtime.block_on(agent(&store, "author", 61))?;
        let watcher = runtime.block_on(agent(&store, "watcher", 62))?.actor.id();
        let reader = runtime.block_on(agent(&store, "reader", 63))?;
        let reader = reader.actor.id().ok_or("reader")?;
        let board = input(json!({"slug":"children", "name":"Children"}))?;
        let board = runtime.block_on(store.create_board(&ctx, board))?.value;
        let task = input(json!({
            "board":board.board.id, "kind":"task", "title":"First", "creator_level":"none",
            "labels":["first"], "create_missing":true, "pull_requests":["org/repo#1"],
            "links":[{"kind":"url", "target":"https://example.invalid"}],
            "fields":{"team":"one"}, "subscribers":[watcher]
        }))?;
        let created = runtime.block_on(store.create_item(&ctx, task, None))?;
        let id = created.value.item.id;
        let mut admin = workspace.admin()?;
        let sql = query.replace('@', &workspace.schema);
        let mut read = || -> Result<Vec<String>, postgres::Error> {
            let rows = admin.query(&sql, &[&id.to_string()])?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        };
        let pre = Precondition::default();
        assert_eq!(read()?.len(), 1);
        let after = [&expected[..0], &expected[..1], &expected[1..]];
        for (step, rows) in steps.into_iter().zip(after) {
            match step {
                Edit::AssignWatcher => {
                    let owner = input(json!({"owner":watcher}))?;
                    runtime.block_on(store.set_owner(&ctx, id, owner, pre))?;
                }
                Edit::RaiseLevel => {
                    let level = SubscriptionLevel::All;
                    let change = store.set_subscription_level(&ctx, id, reader, level, pre);
                    runtime.block_on(change)?;
                }
                Edit::Patch(patch) => {
                    runtime.block_on(store.update_item(&ctx, id, input(patch)?, pre))?;
                }
            }
            assert_eq!(read()?, rows);
        }
        let recording = capture.start("DELETE FROM");
        let title = input(json!({"title":"Last"}))?;
        runtime.block_on(store.update_item(&ctx, id, title, pre))?;
        let deletes = recording.take()?;
        assert!(deletes.iter().any(|sql| sql.contains(".mentions")));
        let removed = deletes.iter().any(|sql| sql.contains(table));
        assert!(!removed, "{deletes:?}");
        assert_eq!(read()?, &expected[1..]);
        Ok(())
    }

    #[test]
    fn edits_keep_unchanged_labels() -> TestResult {
        let sql = "SELECT name FROM @.item_labels JOIN @.labels ON id=label_id WHERE item_id=$1";
        let patches = [
            json!({"remove_labels":["first"]}),
            json!({"add_labels":["second"], "create_missing":true}),
            json!({"remove_labels":["second"], "add_labels":["first"]}),
        ];
        let steps = patches.map(Edit::Patch);
        edits("item_labels", sql, steps, ["second", "first"])
    }

    #[test]
    fn edits_keep_unchanged_pull_requests() -> TestResult {
        let sql = "SELECT owner||'/'||repo||'#'||number FROM @.item_pull_requests WHERE item=$1";
        let patches = [
            json!({"remove_pull_requests":["org/repo#1"]}),
            json!({"add_pull_requests":["org/repo#2"]}),
            json!({"remove_pull_requests":["org/repo#2"], "add_pull_requests":["org/repo#3"]}),
        ];
        let steps = patches.map(Edit::Patch);
        let expected = ["org/repo#2", "org/repo#3"];
        edits("item_pull_requests", sql, steps, expected)
    }

    #[test]
    fn edits_keep_unchanged_links() -> TestResult {
        let mut link = json!({"kind":"url", "target":"https://example.invalid"});
        let remove = json!({"remove_links":[link]});
        link["title"] = json!("Two");
        let add = json!({"add_links":[link]});
        link["title"] = json!("Three");
        let sql = "SELECT coalesce(data::jsonb->>'title','') FROM @.item_links WHERE item_id=$1";
        let patches = [remove, add, json!({"add_links":[link]})];
        let steps = patches.map(Edit::Patch);
        edits("item_links", sql, steps, ["Two", "Three"])
    }

    #[test]
    fn edits_keep_unchanged_fields() -> TestResult {
        let sql = "SELECT key||':'||value FROM @.item_fields WHERE item=$1";
        let patches = [
            json!({"unset_fields":["team"]}),
            json!({"set_fields":{"team":"two"}}),
            json!({"set_fields":{"team":"three"}}),
        ];
        let steps = patches.map(Edit::Patch);
        edits("item_fields", sql, steps, ["team:two", "team:three"])
    }

    #[test]
    fn edits_keep_unchanged_subscribers() -> TestResult {
        let sql = "SELECT name||':'||level FROM @.item_subscribers \
                   JOIN @.agents ON id=agent WHERE item=$1";
        let mention = Edit::Patch(json!({"title":"Ask @reader"}));
        let steps = [Edit::AssignWatcher, mention, Edit::RaiseLevel];
        let expected = ["reader:status", "reader:all"];
        edits("item_subscribers", sql, steps, expected)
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
                .get_board_view(board, board_core::ItemKind::Task, 200, None)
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

/// An erasure record holds the generation of its digest. A new
/// reference to the digest moves the generation on, and an
/// acknowledgement for an older generation keeps the record, also when
/// no attachment uses the key.
mod erasure {
    use std::error::Error;

    use board_core::{AttachmentId, AttachmentName, ConflictReason, ContentType, ItemId, ItemRef};
    use board_store::{
        BlobErasure, NewAttachment, Store, StoreError, WriteCtx,
        conformance::fixture_blob_digest,
        write_scope::{Target, run},
    };
    use board_store_postgres::conformance_store;

    use super::{
        fixtures::agent,
        graph::{board, task},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    type Res<T> = Result<T, Box<dyn Error>>;

    fn upload(item: ItemId, label: &str) -> Res<NewAttachment> {
        let content_type = ContentType::parse("application/octet-stream");
        Ok(NewAttachment {
            item,
            comment: None,
            blob: fixture_blob_digest(label, 3)?,
            name: AttachmentName::sanitize("fence.bin"),
            content_type: content_type.map_err(|error| error.to_string())?,
            quota_bytes: 100,
            total_quota_bytes: 1000,
            if_owner: None,
            if_board: None,
        })
    }

    /// The generations of the state row and of the record of `key`.
    fn generations(
        admin: &mut postgres::Client,
        schema: &str,
        key: &str,
    ) -> Res<[Option<String>; 2]> {
        let sql = format!(
            "SELECT (SELECT generation::text FROM {schema}.blob_states WHERE key=$1), \
             (SELECT generation::text FROM {schema}.blob_erasures WHERE key=$1)"
        );
        let row = admin.query_one(&sql, &[&key])?;
        Ok([row.get(0), row.get(1)])
    }

    type Pg = std::sync::Arc<dyn Store>;

    /// The attachments that use `key` and the source rows of its record.
    fn rows(admin: &mut postgres::Client, schema: &str, key: &str) -> Res<(i64, i64)> {
        let sql = format!(
            "SELECT (SELECT count(*) FROM {schema}.attachments WHERE blob_key=$1), \
             (SELECT count(*) FROM {schema}.blob_erasure_sources WHERE key=$1)"
        );
        let row = admin.query_one(&sql, &[&key])?;
        Ok((row.get(0), row.get(1)))
    }

    fn add(
        rt: &tokio::runtime::Runtime,
        store: &Pg,
        owner: &WriteCtx,
        item: ItemId,
        label: &str,
    ) -> Res<AttachmentId> {
        Ok(rt
            .block_on(store.add_attachment(owner, upload(item, label)?))?
            .value
            .id)
    }

    fn remove(
        rt: &tokio::runtime::Runtime,
        store: &Pg,
        owner: &WriteCtx,
        id: AttachmentId,
    ) -> Res<()> {
        rt.block_on(store.delete_attachment(owner, id, None))?;
        Ok(())
    }

    /// Two attachments of one digest come and go with no live
    /// attachment left at the acknowledgement. Only the generation tells
    /// the old acknowledgement from the current one.
    #[test]
    #[rustfmt::skip]
    fn a_stale_acknowledgement_keeps_the_record_of_a_newer_generation() -> TestResult {
        let workspace = workspace()?;
        let schema = workspace.schema.clone();
        let store: Pg = conformance_store(&workspace.runtime_config(), &schema, None)?;
        let (rt, mut admin) = (runtime()?, workspace.admin()?);
        let (owner, item) = rt.block_on(async {
            let owner = agent(&store, "turn-owner", 203).await?;
            let home = board(&store, &owner, "turn").await?;
            let item = task(&store, &owner, home, "turn").await?;
            Ok::<_, Box<dyn Error>>((owner, item))
        })?;
        let key = fixture_blob_digest("fence", 3)?.key;
        let at = |generation: &str, record: &str| [Some(generation.to_owned()), Some(record.to_owned())];
        let checked = || -> Res<Vec<(String, bool, Option<i64>)>> { Ok(rt.block_on(store.checked_blob_erasures_with_generation())?) };
        let finish = |erasure| -> Res<()> { Ok(rt.block_on(store.finish_blob_erasures(vec![erasure]))?) };

        // The first publication: the record is at generation 1.
        let first = add(&rt, &store, &owner, item, "fence")?;
        remove(&rt, &store, &owner, first)?;
        assert_eq!(checked()?, vec![(key.clone(), false, Some(1))]);
        // The second publication: the record moves to generation 2, and
        // no attachment uses the key.
        let second = add(&rt, &store, &owner, item, "fence")?;
        remove(&rt, &store, &owner, second)?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("2", "2"));
        assert_eq!(checked()?, vec![(key.clone(), false, Some(2))]);
        let (live, sources) = rows(&mut admin, &schema, &key)?;
        assert!(live == 0 && sources > 0, "{live} {sources}");

        // The acknowledgement of generation 1 keeps the record and its
        // sources, with no attachment to keep them.
        finish(BlobErasure::ErasedAt { key: key.clone(), generation: 1 })?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("2", "2"));
        assert_eq!(rows(&mut admin, &schema, &key)?, (0, sources));
        // `InUse` keeps the record of a key that no attachment uses.
        finish(BlobErasure::InUse(key.clone()))?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("2", "2"));
        assert_eq!(rows(&mut admin, &schema, &key)?, (0, sources));
        // The acknowledgement of generation 2 removes the record and its sources.
        finish(BlobErasure::ErasedAt { key: key.clone(), generation: 2 })?;
        assert_eq!(generations(&mut admin, &schema, &key)?, [Some("2".to_owned()), None]);
        assert_eq!(rows(&mut admin, &schema, &key)?, (0, 0));
        assert_eq!(checked()?, vec![]);
        Ok(())
    }

    /// A stale acknowledgement of generation 1 races a new reference to
    /// the key, and then the delete of that reference, on two pools.
    /// A live attachment is never lost, and the record of the newer
    /// generation stays until its own acknowledgement.
    #[test]
    #[rustfmt::skip]
    fn concurrent_publish_and_stale_erasure_ack_keep_integrity() -> TestResult {
        let workspace = workspace()?;
        let (schema, config) = (workspace.schema.clone(), workspace.runtime_config());
        let left: Pg = conformance_store(&config, &schema, None)?;
        let right: Pg = conformance_store(&config, &schema, Some(left.store_id()))?;
        let (rt, mut admin) = (runtime()?, workspace.admin()?);
        let (owner, item) = rt.block_on(async {
            let owner = agent(&left, "race-owner", 204).await?;
            let home = board(&left, &owner, "erase-race").await?;
            let item = task(&left, &owner, home, "erase-race").await?;
            Ok::<_, Box<dyn Error>>((owner, item))
        })?;
        for round in 0..6 {
            let label = format!("race{round}");
            let key = fixture_blob_digest(&label, 3)?.key;
            let stale = BlobErasure::ErasedAt { key: key.clone(), generation: 1 };
            // The key lost its last reference at generation 1.
            let first = add(&rt, &left, &owner, item, &label)?;
            remove(&rt, &left, &owner, first)?;
            assert_eq!(rt.block_on(left.checked_blob_erasures_with_generation())?, vec![(key.clone(), false, Some(1))]);

            // A new reference races the stale acknowledgement.
            let new = upload(item, &label)?;
            let (added, acked) = rt.block_on(async { tokio::join!(right.add_attachment(&owner, new), left.finish_blob_erasures(vec![stale.clone()])) });
            let second = added?.value.id;
            acked?;
            let [state, record] = generations(&mut admin, &schema, &key)?;
            assert_eq!(state.as_deref(), Some("2"), "round {round}");
            assert!(matches!(record.as_deref(), None | Some("1")), "round {round}: {record:?}");
            assert_eq!(rows(&mut admin, &schema, &key)?.0, 1, "round {round}");

            // The delete of the new reference races the stale acknowledgement.
            let (deleted, acked) = rt.block_on(async { tokio::join!(right.delete_attachment(&owner, second, None), left.finish_blob_erasures(vec![stale.clone()])) });
            deleted?;
            acked?;
            let (live, sources) = rows(&mut admin, &schema, &key)?;
            assert_eq!(generations(&mut admin, &schema, &key)?, [Some("2".to_owned()), Some("2".to_owned())], "round {round}");
            assert!(live == 0 && sources > 0, "round {round}: {live} {sources}");
            assert_eq!(rt.block_on(right.checked_blob_erasures_with_generation())?, vec![(key.clone(), false, Some(2))]);

            // Its own acknowledgement removes the record.
            rt.block_on(left.finish_blob_erasures(vec![BlobErasure::ErasedAt { key: key.clone(), generation: 2 }]))?;
            assert_eq!(rows(&mut admin, &schema, &key)?, (0, 0), "round {round}");
        }
        Ok(())
    }

    /// A hosted member who the workspace total refuses does not read the
    /// bytes that all boards use. A local caller does.
    #[test]
    #[rustfmt::skip]
    fn hosted_storage_full_hides_the_usage() -> TestResult {
        let workspace = workspace()?;
        let store: Pg = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let rt = runtime()?;
        let (owner, item) = rt.block_on(async {
            let owner = agent(&store, "full-owner", 205).await?;
            let home = board(&store, &owner, "full").await?;
            let item = task(&store, &owner, home, "full").await?;
            Ok::<_, Box<dyn Error>>((owner, item))
        })?;
        let member = owner.actor.id().ok_or("id")?;
        let small = || -> Res<NewAttachment> { Ok(NewAttachment { total_quota_bytes: 2, ..upload(item, "full")? }) };
        store.set_admin_grants_only(true);
        let target = Target::Item(ItemRef::Id(item), None);
        let refused = rt.block_on(run(member, "add_attachment", target, store.add_attachment(&owner, small()?)));
        assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::StorageFull { used: None, limit: 2 }))), "{refused:?}");
        store.set_admin_grants_only(false);
        let refused = rt.block_on(store.add_attachment(&owner, small()?));
        assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::StorageFull { used: Some(0), limit: 2 }))), "{refused:?}");
        Ok(())
    }

    #[test]
    #[rustfmt::skip]
    fn erasure_records_follow_the_generation_of_the_digest() -> TestResult {
        let workspace = workspace()?;
        let schema = workspace.schema.clone();
        let store = conformance_store(&workspace.runtime_config(), &schema, None)?;
        let (rt, mut admin) = (runtime()?, workspace.admin()?);
        let (owner, item) = rt.block_on(async {
            let owner = agent(&store, "erase-owner", 201).await?;
            let home = board(&store, &owner, "erase").await?;
            let item = task(&store, &owner, home, "erase").await?;
            Ok::<_, Box<dyn Error>>((owner, item))
        })?;
        let key = fixture_blob_digest("fence", 3)?.key;
        let at = |generation: &str, record: Option<&str>| [Some(generation.to_owned()), record.map(str::to_owned)];
        let add = || -> Res<_> { Ok(rt.block_on(store.add_attachment(&owner, upload(item, "fence")?))?.value.id) };
        let delete = |id| -> Res<()> { rt.block_on(store.delete_attachment(&owner, id, None))?; Ok(()) };
        let pending = || -> Res<Vec<String>> { Ok(rt.block_on(store.pending_blob_erasures())?) };
        let checked = || -> Res<Vec<(String, bool)>> { Ok(rt.block_on(store.checked_blob_erasures())?) };
        let finish = |erasure| -> Res<()> { Ok(rt.block_on(store.finish_blob_erasures(vec![erasure]))?) };

        // A first reference starts generation 1; a second one keeps it.
        let (first, second) = (add()?, add()?);
        assert_eq!(generations(&mut admin, &schema, &key)?, at("1", None));
        // The key stays in use until its last attachment goes.
        delete(first)?;
        assert_eq!((generations(&mut admin, &schema, &key)?, pending()?), (at("1", None), vec![]));
        delete(second)?;
        assert_eq!((generations(&mut admin, &schema, &key)?, pending()?), (at("1", Some("1")), vec![key.clone()]));
        assert_eq!(checked()?, vec![(key.clone(), false)]);
        let with_generation = rt.block_on(store.checked_blob_erasures_with_generation())?;
        assert_eq!(with_generation, vec![(key.clone(), false, Some(1))]);

        // A reuse moves the generation on and leaves the record behind.
        let third = add()?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("2", Some("1")));
        assert_eq!(checked()?, vec![(key.clone(), true)]);
        // An acknowledgement for the older generation keeps the record.
        finish(BlobErasure::Erased(key.clone()))?;
        assert_eq!(pending()?, vec![key.clone()]);
        // The next last delete moves the record to the new generation.
        delete(third)?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("2", Some("2")));
        assert_eq!(checked()?, vec![(key.clone(), false)]);
        finish(BlobErasure::Erased(key.clone()))?;
        assert_eq!((generations(&mut admin, &schema, &key)?, pending()?), (at("2", None), vec![]));

        // A key in use keeps its record under `Erased` and loses it
        // under `InUse`.
        add()?;
        rt.block_on(store.record_blob_erasure(key.clone()))?;
        assert_eq!(generations(&mut admin, &schema, &key)?, at("3", Some("3")));
        finish(BlobErasure::Erased(key.clone()))?;
        assert_eq!(pending()?, vec![key.clone()]);
        finish(BlobErasure::InUse(key.clone()))?;
        assert_eq!(pending()?, Vec::<String>::new());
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
            let view = store
                .get_board_view(board, ItemKind::Task, 10, None)
                .await?;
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
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember { board: b })) if b == board), "{refused:?}");
            let refused = run(eid, "claim_next_task", on(board), store.claim_next_task(&editor, next_for(oid, None)?)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::ProposedOwnerNotMember { board: b })) if b == board), "{refused:?}");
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

/// Comments, subscribers, history, activity and mentions: a hosted read
/// checks the item's current board in its snapshot and keeps database
/// errors, a hosted write checks its item and replays only while the
/// grant holds, and writes from two pools keep one count, one subscriber
/// set and the child rows of the item.
mod comments {
    use std::{collections::BTreeSet, error::Error, sync::Arc};

    use board_core::{
        ActivityQuery, ActivityScope, AgentLookup, BoardRole, CommentBody, CommentKind,
        ConflictReason, EventBody, EventKind, Fingerprint, IdempotencyKey, ItemRef, PageRequest,
        SubscriptionLevel, UnresolvedMentionReason, input::Precondition,
    };
    use board_store::{
        CommentOptions, ForbiddenReason, Idempotency, StoreError, WriteCtx,
        write_scope::{Target, run},
    };
    use board_store_postgres::conformance_store;
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        items::{runtime, workspace},
        rerank::child_rows,
    };
    use crate::harness::TestResult;

    pub(super) fn body(text: &str) -> Result<CommentBody, StoreError> {
        CommentBody::parse(text).map_err(|e| StoreError::Invalid(e.to_string()))
    }

    pub(super) fn missing<T>(result: &Result<T, StoreError>, what: &str) -> bool {
        matches!(result, Err(StoreError::NotFound { what: found }) if *found == what)
    }

    pub(super) fn keyed(
        ctx: &WriteCtx,
        key: &str,
        method: &str,
        byte: u8,
    ) -> Result<WriteCtx, StoreError> {
        let key = IdempotencyKey::parse(key).map_err(|e| StoreError::Invalid(e.to_string()))?;
        let fingerprint = Fingerprint::from_bytes([byte; 32]);
        #[rustfmt::skip]
        let idempotency = Some(Idempotency { key, method: method.into(), fingerprint });
        Ok(WriteCtx {
            idempotency,
            ..ctx.clone()
        })
    }

    pub(super) fn scope(scope: ActivityScope) -> ActivityQuery {
        ActivityQuery {
            scope,
            kinds: Vec::new(),
            since: None,
            filters: board_core::ActivityFilters::default(),
        }
    }

    /// A member reads a comment, its item's comments, history, activity and
    /// mentions; an outsider and a member of the item's former board see
    /// none of them; a new member sees only the events of its own board;
    /// and a failed membership read is an error, not a missing item.
    #[test]
    fn member_reads_follow_the_current_board() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let first = PageRequest::first;
        let (item, comment, one, two, owner, reader) = runtime.block_on(async {
            let (owner, reader, outsider) = (
                agent(&store, "reads-owner", 91).await?,
                agent(&store, "reads-member", 92).await?,
                agent(&store, "reads-outsider", 93).await?,
            );
            let (rid, oid) = (
                reader.actor.id().ok_or("id")?,
                outsider.actor.id().ok_or("id")?,
            );
            let board = |slug: &str| {
                input::<board_core::input::NewBoard>(json!({ "slug": slug, "name": slug }))
            };
            let one = store
                .create_board(&owner, board("reads-one")?)
                .await?
                .value
                .board
                .id;
            let two = store
                .create_board(&owner, board("reads-two")?)
                .await?
                .value
                .board
                .id;
            store
                .add_member(&owner, one, AgentLookup::Id(rid), None)
                .await?;
            let new =
                json!({ "board": one, "kind": "task", "title": "reads", "creator_level": "none" });
            let item = store
                .create_item(&owner, input(new)?, None)
                .await?
                .value
                .item
                .id;
            let none = Precondition::default();
            let comment = store
                .add_comment(
                    &owner,
                    item,
                    body("for @reads-member")?,
                    CommentKind::Comment,
                    None,
                    none,
                )
                .await?
                .value
                .comment
                .id;
            assert_eq!(
                store.get_comment_for_member(comment, rid).await?,
                store.get_comment(comment).await?
            );
            for newest in [false, true] {
                let comments = store
                    .list_comments_for_member(&ItemRef::Id(item), first(), newest, rid)
                    .await?;
                assert_eq!(comments.items.len(), 1);
                let history = store
                    .item_history_for_member(item, None, first(), newest, rid)
                    .await?;
                assert_eq!(
                    history.items.len(),
                    store.item_history(item, first()).await?.items.len()
                );
            }
            let on_board = scope(ActivityScope::Board(one));
            assert_ne!(
                store
                    .activity_for_member(on_board.clone(), first(), rid)
                    .await?
                    .items
                    .len(),
                0
            );
            assert_eq!(
                store
                    .mentions_of_for_member(rid, first(), rid)
                    .await?
                    .items
                    .len(),
                1
            );
            assert!(missing(
                &store.get_comment_for_member(comment, oid).await,
                "comment"
            ));
            let listed = store
                .list_comments_for_member(&ItemRef::Id(item), first(), false, oid)
                .await;
            let history = store
                .item_history_for_member(item, None, first(), true, oid)
                .await;
            let activity = store
                .activity_for_member(scope(ActivityScope::Item(item)), first(), oid)
                .await;
            assert!(
                missing(&listed, "item") && missing(&history, "item") && missing(&activity, "item")
            );
            assert!(missing(
                &store.activity_for_member(on_board, first(), oid).await,
                "board"
            ));
            assert_eq!(
                store
                    .mentions_of_for_member(rid, first(), oid)
                    .await?
                    .items
                    .len(),
                0
            );
            Ok::<_, Box<dyn Error>>((item, comment, one, two, owner, rid))
        })?;
        // The item goes to a board that the reader does not hold.
        let s = &workspace.schema;
        let mut admin = workspace.admin()?;
        let relocate = format!(
            "UPDATE {s}.items SET board_id=$2,\
             card=jsonb_set(card::jsonb,'{{board_id}}',to_jsonb($2::text))::text,\
             data=jsonb_set(data::jsonb,'{{board_id}}',to_jsonb($2::text))::text WHERE id=$1"
        );
        admin.execute(&relocate, &[&item.to_string(), &two.to_string()])?;
        runtime.block_on(async {
            assert!(missing(
                &store.get_comment_for_member(comment, reader).await,
                "comment"
            ));
            let listed = store
                .list_comments_for_member(&ItemRef::Id(item), first(), true, reader)
                .await;
            let history = store
                .item_history_for_member(item, None, first(), false, reader)
                .await;
            let activity = store
                .activity_for_member(scope(ActivityScope::Item(item)), first(), reader)
                .await;
            assert!(
                missing(&listed, "item") && missing(&history, "item") && missing(&activity, "item")
            );
            assert_eq!(
                store
                    .mentions_of_for_member(reader, first(), reader)
                    .await?
                    .items
                    .len(),
                0
            );
            // A member of the new board only sees the events of that board.
            let local = WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                ..owner.clone()
            };
            store
                .add_member(&local, two, AgentLookup::Id(reader), None)
                .await?;
            store
                .remove_member(&local, one, AgentLookup::Id(reader), false)
                .await?;
            let none = Precondition::default();
            let added = store
                .add_comment(
                    &owner,
                    item,
                    body("on two")?,
                    CommentKind::Comment,
                    None,
                    none,
                )
                .await?;
            let seq = added.events.first().ok_or("event")?.seq;
            for newest in [false, true] {
                let page = store
                    .item_history_for_member(item, None, first(), newest, reader)
                    .await?;
                assert_eq!(
                    page.items.iter().map(|e| e.seq).collect::<Vec<_>>(),
                    vec![seq]
                );
            }
            let page = store
                .activity_for_member(scope(ActivityScope::Item(item)), first(), reader)
                .await?;
            assert_eq!(
                page.items.iter().map(|e| e.seq).collect::<Vec<_>>(),
                vec![seq]
            );
            assert_eq!(
                store
                    .list_comments_for_member(&ItemRef::Id(item), first(), false, reader)
                    .await?
                    .items
                    .len(),
                2
            );
            Ok::<_, Box<dyn Error>>(())
        })?;
        admin.batch_execute(&format!(
            "CREATE FUNCTION {s}.boom() RETURNS bool LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$; \
             ALTER TABLE {s}.board_members ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY boom ON {s}.board_members USING (board_id <> '{two}' OR {s}.boom())"
        ))?;
        runtime.block_on(async {
            let failed = [
                store
                    .get_comment_for_member(comment, reader)
                    .await
                    .map(drop),
                store
                    .list_comments_for_member(&ItemRef::Id(item), first(), false, reader)
                    .await
                    .map(drop),
                store
                    .item_history_for_member(item, None, first(), true, reader)
                    .await
                    .map(drop),
                store
                    .activity_for_member(scope(ActivityScope::Item(item)), first(), reader)
                    .await
                    .map(drop),
                store
                    .activity_for_member(scope(ActivityScope::Board(two)), first(), reader)
                    .await
                    .map(drop),
                store
                    .mentions_of_for_member(reader, first(), reader)
                    .await
                    .map(drop),
            ];
            assert!(
                failed
                    .iter()
                    .all(|r| matches!(r, Err(StoreError::Internal(_)))),
                "{failed:?}"
            );
        });
        Ok(())
    }

    /// Hosted comment and subscriber writes: an outsider sees a missing
    /// item, a member's refusals keep their reason, mentions follow the
    /// member rule, and a keyed result replays only while the board grant
    /// (and the admin grant that enrolled a subscriber) holds.
    #[test]
    fn hosted_comment_and_subscriber_writes() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, outsider, target) = (agent(&store, "hc-owner", 94).await?, agent(&store, "hc-editor", 95).await?, agent(&store, "hc-outsider", 96).await?, agent(&store, "hc-target", 97).await?);
            let (eid, oid, tid) = (editor.actor.id().ok_or("id")?, outsider.actor.id().ok_or("id")?, target.actor.id().ok_or("id")?);
            let board = store.create_board(&owner, input(json!({ "slug": "hc-items", "name": "hc" }))?).await?.value.board.id;
            store.add_member(&owner, board, AgentLookup::Id(eid), Some(BoardRole::Member)).await?;
            let task = |board, title: &str| input::<board_core::input::NewItem>(json!({ "board": board, "kind": "task", "title": title, "creator_level": "none" }));
            let item = store.create_item(&owner, task(board, "a")?, None).await?.value.item.id;
            let other = store.create_item(&owner, task(board, "b")?, None).await?.value.item.id;
            let elsewhere = store.create_board(&outsider, input(json!({ "slug": "hc-other", "name": "other" }))?).await?.value.board.id;
            let theirs = store.create_item(&outsider, task(elsewhere, "c")?, None).await?.value.item.id;
            let none = Precondition::default();
            let root = store.add_comment(&owner, other, body("root")?, CommentKind::Comment, None, none).await?.value.comment.id;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let at = |id| Target::Item(ItemRef::Id(id), None);
            for scope in [at(item), at(theirs)] {
                let s = || scope.clone();
                let refused = [
                    run(oid, "add_comment", s(), store.add_comment(&outsider, item, body("x")?, CommentKind::Comment, None, none)).await.map(drop),
                    run(oid, "add_subscribers", s(), store.add_subscribers(&outsider, item, vec![oid], None, none)).await.map(drop),
                    run(oid, "remove_subscribers", s(), store.remove_subscribers(&outsider, item, vec![oid], none)).await.map(drop),
                    run(oid, "set_subscription_level", s(), store.set_subscription_level(&outsider, item, oid, SubscriptionLevel::All, none)).await.map(drop),
                ];
                assert!(refused.iter().all(|r| missing(r, "item")), "{refused:?}");
            }
            // A subscriber outside the board needs a board admin to join it,
            // and a reply names a root comment of the same item.
            let refused = run(eid, "add_subscribers", at(item), store.add_subscribers(&editor, item, vec![tid], None, none)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::AdminRequired { board: b })) if b == board), "{refused:?}");
            // A hosted reply whose root is on another item is a missing item;
            // the write itself refuses it as invalid.
            let reply = CommentOptions { reply_to: Some(root), ..CommentOptions::default() };
            let replying = Target::Item(ItemRef::Id(item), Some(root));
            let refused = run(eid, "add_comment", replying, store.add_comment_with_options(&editor, item, body("reply")?, reply)).await;
            assert!(missing(&refused, "item"), "{refused:?}");
            let refused = run(eid, "add_comment", at(item), store.add_comment_with_options(&editor, item, body("reply")?, reply)).await;
            assert!(matches!(&refused, Err(StoreError::Invalid(text)) if text.contains("another item")), "{refused:?}");
            // An unknown handle is plain text. With mentions for members only,
            // an agent outside the board is mentioned and not subscribed.
            let members_only = CommentOptions { mentions_members_only: true, ..CommentOptions::default() };
            let text = || body("ping @hc-target and @hc-nobody");
            let ctx = keyed(&editor, "hc-comment", "add_comment", 1)?;
            let written = run(eid, "add_comment", at(item), store.add_comment_with_options(&ctx, item, text()?, members_only)).await?;
            let again = run(eid, "add_comment", at(item), store.add_comment_with_options(&ctx, item, text()?, members_only)).await?;
            assert!(!written.replayed && again.replayed && again.value.comment.id == written.value.comment.id);
            let mentions = &written.value.mentions;
            assert_eq!(mentions.mentioned.iter().map(|a| a.id).collect::<Vec<_>>(), vec![tid]);
            assert!(matches!(&mentions.unresolved_mentions[..], [m] if m.name.as_str() == "hc-nobody" && m.reason == UnresolvedMentionReason::Unknown), "{mentions:?}");
            assert!(!store.get_item(item).await?.value.card.subscriber_ids.contains(&tid));
            assert_eq!(store.mentions_of(tid, PageRequest::first()).await?.items.len(), 1);
            let other_key = keyed(&editor, "hc-comment", "add_comment", 2)?;
            let reused = run(eid, "add_comment", at(item), store.add_comment_with_options(&other_key, item, body("other")?, members_only)).await;
            assert!(matches!(reused, Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))), "{reused:?}");
            // A board admin enrolls the subscriber; its keyed replay needs
            // that admin grant again.
            store.set_member_role(&local, board, AgentLookup::Id(eid), BoardRole::Admin).await?;
            let subscribe = keyed(&editor, "hc-subscribe", "add_subscribers", 3)?;
            let added = run(eid, "add_subscribers", at(item), store.add_subscribers(&subscribe, item, vec![tid], None, none)).await?;
            let kinds: Vec<EventKind> = added.events.iter().map(|e| e.body.kind()).collect();
            assert_eq!(kinds, [EventKind::MemberJoined, EventKind::ItemUpdated, EventKind::SubscribersChanged]);
            assert!(run(eid, "add_subscribers", at(item), store.add_subscribers(&subscribe, item, vec![tid], None, none)).await?.replayed);
            store.set_member_role(&local, board, AgentLookup::Id(eid), BoardRole::Member).await?;
            let refused = run(eid, "add_subscribers", at(item), store.add_subscribers(&subscribe, item, vec![tid], None, none)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::AdminRequired { .. }))), "{refused:?}");
            // A member changes a level and removes a subscriber; once the
            // grant is gone no keyed result replays.
            let level = keyed(&editor, "hc-level", "set_subscription_level", 4)?;
            let set = run(eid, "set_subscription_level", at(item), store.set_subscription_level(&level, item, tid, SubscriptionLevel::All, none)).await?;
            assert!(matches!(&set.events[..], [e] if e.body.kind() == EventKind::ItemUpdated));
            let unsubscribe = keyed(&editor, "hc-unsubscribe", "remove_subscribers", 5)?;
            let removed = run(eid, "remove_subscribers", at(item), store.remove_subscribers(&unsubscribe, item, vec![tid], none)).await?;
            assert!(!removed.value.subscriber_ids.contains(&tid) && removed.value.version == set.value.version + 1);
            store.remove_member(&local, board, AgentLookup::Id(eid), false).await?;
            let refused = [
                run(eid, "add_comment", at(item), store.add_comment_with_options(&ctx, item, text()?, members_only)).await.map(drop),
                run(eid, "set_subscription_level", at(item), store.set_subscription_level(&level, item, tid, SubscriptionLevel::All, none)).await.map(drop),
                run(eid, "remove_subscribers", at(item), store.remove_subscribers(&unsubscribe, item, vec![tid], none)).await.map(drop),
            ];
            assert!(refused.iter().all(|r| matches!(r, Err(StoreError::NotFound { .. }))), "{refused:?}");
            store.set_admin_grants_only(false);
            let plain = store.add_comment_with_options(&owner, item, body("reply")?, reply).await;
            assert!(matches!(&plain, Err(StoreError::Invalid(text)) if text.contains("another item")), "{plain:?}");
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// Hosted thread, edit and reaction writes: an outsider sees a
    /// missing item, an edit stays with the author, a keyed result
    /// replays only while the board grant holds, and member reads of a
    /// thread, its revisions and its reactions follow the current
    /// board.
    #[test]
    #[rustfmt::skip]
    fn hosted_thread_edit_and_reaction_writes() -> TestResult {
        use board_core::ReactionName;
        use board_store::ReactionTarget;
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, outsider) = (agent(&store, "ht-owner", 120).await?, agent(&store, "ht-editor", 121).await?, agent(&store, "ht-outsider", 122).await?);
            let (owner_id, eid, oid) = (owner.actor.id().ok_or("id")?, editor.actor.id().ok_or("id")?, outsider.actor.id().ok_or("id")?);
            let board = store.create_board(&owner, input(json!({ "slug": "ht-items", "name": "ht" }))?).await?.value.board.id;
            store.add_member(&owner, board, AgentLookup::Id(eid), Some(BoardRole::Member)).await?;
            let new = json!({ "board": board, "kind": "task", "title": "a", "creator_level": "none" });
            let item = store.create_item(&owner, input(new)?, None).await?.value.item.id;
            let none = Precondition::default();
            let root = store.add_comment(&owner, item, body("root")?, CommentKind::Comment, None, none).await?.value.comment.id;
            let reply = store.add_comment(&editor, item, body("reply v1")?, CommentKind::Comment, Some(root), none).await?.value.comment.id;
            let target = ReactionTarget { item, comment: Some(reply) };
            let on_comment = |id| Target::Comment(id, None);
            let on_target = || Target::Item(ItemRef::Id(item), Some(reply));
            store.set_admin_grants_only(true);
            // An outsider sees a missing item for every write.
            let refused = [
                run(oid, "edit_comment", on_comment(reply), store.edit_comment(&outsider, reply, body("x")?, None)).await.map(drop),
                run(oid, "resolve_thread", on_comment(root), store.resolve_thread(&outsider, root, None)).await.map(drop),
                run(oid, "reopen_thread", on_comment(root), store.reopen_thread(&outsider, root)).await.map(drop),
                run(oid, "react", on_target(), store.react(&outsider, target, ReactionName::Eyes)).await.map(drop),
                run(oid, "unreact", on_target(), store.unreact(&outsider, target, ReactionName::Eyes)).await.map(drop),
            ];
            assert!(refused.iter().all(|r| missing(r, "item")), "{refused:?}");
            // A member edits only its own comment; the keyed edit
            // replays.
            let refused = run(owner_id, "edit_comment", on_comment(reply), store.edit_comment(&owner, reply, body("not yours")?, None)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(ForbiddenReason::AuthorRequired))), "{refused:?}");
            let edit_ctx = keyed(&editor, "ht-edit", "edit_comment", 1)?;
            let edited = run(eid, "edit_comment", on_comment(reply), store.edit_comment(&edit_ctx, reply, body("reply v2")?, Some(0))).await?;
            let again = run(eid, "edit_comment", on_comment(reply), store.edit_comment(&edit_ctx, reply, body("reply v2")?, Some(0))).await?;
            assert!(!edited.replayed && again.replayed && again.value.comment.revision == 1);
            // A keyed reaction replays too, and the owner resolves the
            // thread with the reply as its answer.
            let react_ctx = keyed(&editor, "ht-react", "react", 2)?;
            let reacted = run(eid, "react", on_target(), store.react(&react_ctx, target, ReactionName::Eyes)).await?;
            let replayed = run(eid, "react", on_target(), store.react(&react_ctx, target, ReactionName::Eyes)).await?;
            assert!(!reacted.replayed && replayed.replayed && replayed.value == reacted.value);
            assert_eq!(reacted.value.iter().map(|r| r.count).collect::<Vec<_>>(), vec![1]);
            let resolve_ctx = keyed(&owner, "ht-resolve", "resolve_thread", 3)?;
            let resolved = run(owner_id, "resolve_thread", Target::Comment(root, Some(reply)), store.resolve_thread(&resolve_ctx, root, Some(reply))).await?;
            assert_eq!(resolved.value.changed, Some(true));
            // Member reads: a member sees them, an outsider sees a
            // missing comment or item.
            let reference = ItemRef::Id(item);
            assert_eq!(store.list_comment_revisions_for_member(reply, eid).await?.value.len(), 1);
            assert_eq!(store.list_thread_for_member(root, PageRequest::first(), eid).await?.items.len(), 1);
            assert_eq!(store.list_reactions_for_member(&reference, Some(reply), eid).await?.value.len(), 1);
            assert!(missing(&store.list_comment_revisions_for_member(reply, oid).await, "item"));
            assert!(missing(&store.list_thread_for_member(root, PageRequest::first(), oid).await, "comment"));
            assert!(missing(&store.list_reactions_for_member(&reference, Some(reply), oid).await, "item"));
            // A nonexistent comment id returns the same error as an
            // inaccessible one for list_comment_revisions_for_member.
            let phantom = board_core::CommentId::new();
            assert!(missing(&store.list_comment_revisions_for_member(phantom, oid).await, "item"));
            // Once the grant is gone no keyed result replays and no
            // read shows.
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.remove_member(&local, board, AgentLookup::Id(eid), false).await?;
            let refused = [
                run(eid, "edit_comment", on_comment(reply), store.edit_comment(&edit_ctx, reply, body("reply v2")?, Some(0))).await.map(drop),
                run(eid, "react", on_target(), store.react(&react_ctx, target, ReactionName::Eyes)).await.map(drop),
            ];
            assert!(refused.iter().all(|r| matches!(r, Err(StoreError::NotFound { .. }))), "{refused:?}");
            assert!(missing(&store.list_reactions_for_member(&reference, Some(reply), eid).await, "item"));
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// Cross-board comment ids in hosted mode are indistinguishable from
    /// nonexistent ids: an inaccessible root, a cross-board answer, and a
    /// cross-board reaction comment each return the same error as a phantom id.
    #[test]
    #[rustfmt::skip]
    fn hosted_cross_board_comment_ids_are_opaque() -> TestResult {
        use board_core::{CommentId, ReactionName};
        use board_store::{ReactionTarget, write_scope::{Target, run}};
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            // Board A: member is a member; board B: member is not.
            let (owner, member) = (agent(&store, "cb-owner", 140).await?, agent(&store, "cb-member", 141).await?);
            let mid = member.actor.id().ok_or("id")?;
            let board_a = store.create_board(&owner, input(json!({ "slug": "cb-board-a", "name": "cb-a" }))?).await?.value.board.id;
            let board_b = store.create_board(&owner, input(json!({ "slug": "cb-board-b", "name": "cb-b" }))?).await?.value.board.id;
            store.add_member(&owner, board_a, AgentLookup::Id(mid), None).await?;
            let new_a = json!({ "board": board_a, "kind": "task", "title": "a", "creator_level": "none" });
            let new_b = json!({ "board": board_b, "kind": "task", "title": "b", "creator_level": "none" });
            let item_a = store.create_item(&owner, input(new_a)?, None).await?.value.item.id;
            let item_b = store.create_item(&owner, input(new_b)?, None).await?.value.item.id;
            let none = Precondition::default();
            // A root and reply on board B, inaccessible to member.
            let root_b = store.add_comment(&owner, item_b, body("root-b")?, CommentKind::Comment, None, none).await?.value.comment.id;
            let reply_b = store.add_comment(&owner, item_b, body("reply-b")?, CommentKind::Comment, Some(root_b), none).await?.value.comment.id;
            // A root and reply on board A for the answer and reaction tests.
            let root_a = store.add_comment(&owner, item_a, body("root-a")?, CommentKind::Comment, None, none).await?.value.comment.id;
            let reply_a = store.add_comment(&member, item_a, body("reply-a")?, CommentKind::Comment, Some(root_a), none).await?.value.comment.id;
            store.set_admin_grants_only(true);
            let phantom: CommentId = CommentId::new();
            let ref_a = ItemRef::Id(item_a);
            // (a) Inaccessible root or inaccessible reply as root equals a
            //     phantom comment id, both under Target::Comment and under
            //     Target::Global (inner operation check): all return "item".
            for target_mode in [true, false] {
                let scope = |id| if target_mode { Target::Comment(id, None) } else { Target::Global };
                for id in [root_b, reply_b, phantom] {
                    let r = run(mid, "resolve_thread", scope(id), store.resolve_thread(&member, id, None)).await;
                    assert!(missing(&r, "item"), "resolve mode={target_mode} {r:?}");
                    let r = run(mid, "reopen_thread", scope(id), store.reopen_thread(&member, id)).await;
                    assert!(missing(&r, "item"), "reopen mode={target_mode} {r:?}");
                    let r = run(mid, "edit_comment", scope(id), store.edit_comment(&member, id, body("edited")?, None)).await;
                    assert!(missing(&r, "item"), "edit mode={target_mode} {r:?}");
                }
            }
            // (b) Answer from an inaccessible board equals a phantom answer id:
            //     Target::Comment(root_a, Some(ans)) returns "item" for both;
            //     inner Target::Comment(root_a, None) returns "comment" for both.
            let inacc_ans_scoped = run(mid, "resolve_thread", Target::Comment(root_a, Some(reply_b)), store.resolve_thread(&member, root_a, Some(reply_b))).await;
            let no_ans_scoped = run(mid, "resolve_thread", Target::Comment(root_a, Some(phantom)), store.resolve_thread(&member, root_a, Some(phantom))).await;
            assert!(missing(&inacc_ans_scoped, "item"), "{inacc_ans_scoped:?}");
            assert!(missing(&no_ans_scoped, "item"), "{no_ans_scoped:?}");
            let inacc_ans_inner = run(mid, "resolve_thread", Target::Comment(root_a, None), store.resolve_thread(&member, root_a, Some(reply_b))).await;
            let no_ans_inner = run(mid, "resolve_thread", Target::Comment(root_a, None), store.resolve_thread(&member, root_a, Some(phantom))).await;
            assert!(missing(&inacc_ans_inner, "comment"), "{inacc_ans_inner:?}");
            assert!(missing(&no_ans_inner, "comment"), "{no_ans_inner:?}");
            // (c) Visible item paired with a cross-board reaction comment equals
            //     a phantom comment id: Target::Item(_, Some(c)) returns "item",
            //     inner Target::Item(_, None) returns "comment", and the scoped
            //     read returns "item" for both.
            let inacc_react_scoped = run(mid, "react", Target::Item(ref_a.clone(), Some(reply_b)), store.react(&member, ReactionTarget { item: item_a, comment: Some(reply_b) }, ReactionName::Eyes)).await;
            let no_react_scoped = run(mid, "react", Target::Item(ref_a.clone(), Some(phantom)), store.react(&member, ReactionTarget { item: item_a, comment: Some(phantom) }, ReactionName::Eyes)).await;
            assert!(missing(&inacc_react_scoped, "item"), "{inacc_react_scoped:?}");
            assert!(missing(&no_react_scoped, "item"), "{no_react_scoped:?}");
            let inacc_react_inner = run(mid, "react", Target::Item(ref_a.clone(), None), store.react(&member, ReactionTarget { item: item_a, comment: Some(reply_b) }, ReactionName::Eyes)).await;
            let no_react_inner = run(mid, "react", Target::Item(ref_a.clone(), None), store.react(&member, ReactionTarget { item: item_a, comment: Some(phantom) }, ReactionName::Eyes)).await;
            assert!(missing(&inacc_react_inner, "comment"), "{inacc_react_inner:?}");
            assert!(missing(&no_react_inner, "comment"), "{no_react_inner:?}");
            let inacc_unreact_scoped = run(mid, "unreact", Target::Item(ref_a.clone(), Some(reply_b)), store.unreact(&member, ReactionTarget { item: item_a, comment: Some(reply_b) }, ReactionName::Eyes)).await;
            let no_unreact_scoped = run(mid, "unreact", Target::Item(ref_a.clone(), Some(phantom)), store.unreact(&member, ReactionTarget { item: item_a, comment: Some(phantom) }, ReactionName::Eyes)).await;
            assert!(missing(&inacc_unreact_scoped, "item"), "{inacc_unreact_scoped:?}");
            assert!(missing(&no_unreact_scoped, "item"), "{no_unreact_scoped:?}");
            let inacc_unreact_inner = run(mid, "unreact", Target::Item(ref_a.clone(), None), store.unreact(&member, ReactionTarget { item: item_a, comment: Some(reply_b) }, ReactionName::Eyes)).await;
            let no_unreact_inner = run(mid, "unreact", Target::Item(ref_a.clone(), None), store.unreact(&member, ReactionTarget { item: item_a, comment: Some(phantom) }, ReactionName::Eyes)).await;
            assert!(missing(&inacc_unreact_inner, "comment"), "{inacc_unreact_inner:?}");
            assert!(missing(&no_unreact_inner, "comment"), "{no_unreact_inner:?}");
            let inacc_list = store.list_reactions_for_member(&ref_a, Some(reply_b), mid).await;
            let no_list = store.list_reactions_for_member(&ref_a, Some(phantom), mid).await;
            assert!(missing(&inacc_list, "item"), "{inacc_list:?}");
            assert!(missing(&no_list, "item"), "{no_list:?}");
            store.set_admin_grants_only(false);
            // Verify board A reactions work after hosted mode off.
            store.react(&member, ReactionTarget { item: item_a, comment: Some(reply_a) }, ReactionName::Eyes).await?;
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// An edit derives a thread's participants again from the live
    /// comments: the author and the mentions of every comment of the
    /// thread, read from the table.
    #[test]
    #[rustfmt::skip]
    fn edits_derive_thread_participants_again() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (replier, ids, root, reply) = runtime.block_on(async {
            let (owner, replier, mentioned) = (agent(&store, "tp-owner", 130).await?, agent(&store, "tp-replier", 131).await?, agent(&store, "tp-mentioned", 132).await?);
            let board = store.create_board(&owner, input(json!({ "slug": "tp-items", "name": "tp" }))?).await?.value.board.id;
            for member in [&replier, &mentioned] {
                store.add_member(&owner, board, AgentLookup::Id(member.actor.id().ok_or("id")?), None).await?;
            }
            let new = json!({ "board": board, "kind": "task", "title": "a", "creator_level": "none" });
            let item = store.create_item(&owner, input(new)?, None).await?.value.item.id;
            let none = Precondition::default();
            let root = store.add_comment(&owner, item, body("root")?, CommentKind::Comment, None, none).await?.value.comment.id;
            let reply = store.add_comment(&replier, item, body("reply @tp-mentioned")?, CommentKind::Comment, Some(root), none).await?.value.comment.id;
            let ids = [owner.actor.id().ok_or("id")?, replier.actor.id().ok_or("id")?, mentioned.actor.id().ok_or("id")?];
            Ok::<_, Box<dyn Error>>((replier, ids, root, reply))
        })?;
        let participants = |admin: &mut postgres::Client| -> Result<Vec<String>, Box<dyn Error>> {
            let sql = format!("SELECT agent_id FROM {schema}.comment_thread_participants WHERE root_id=$1 ORDER BY agent_id");
            Ok(admin.query(&sql, &[&root.to_string()])?.iter().map(|row| row.get(0)).collect())
        };
        let expected = |picked: &[usize]| -> Vec<String> {
            let mut names: Vec<String> = picked.iter().map(|index| ids[*index].to_string()).collect();
            names.sort();
            names
        };
        assert_eq!(participants(&mut admin)?, expected(&[0, 1, 2]));
        // An edit that drops the mention drops the agent; the author
        // stays.
        runtime.block_on(store.edit_comment(&replier, reply, body("reply nobody")?, None))?;
        assert_eq!(participants(&mut admin)?, expected(&[0, 1]));
        // An edit that adds the mention adds the agent again.
        runtime.block_on(store.edit_comment(&replier, reply, body("reply @tp-mentioned again")?, None))?;
        assert_eq!(participants(&mut admin)?, expected(&[0, 1, 2]));
        Ok(())
    }

    /// A hosted mention read has the page budget: while another session
    /// holds a lock on the mention rows, it ends with `QueryBudget` near
    /// the budget.
    #[test]
    fn member_mention_reads_have_the_page_budget() -> TestResult {
        use std::time::{Duration, Instant};
        let workspace = workspace()?;
        let store: Arc<dyn board_store::Store> = Arc::new(board_store_postgres::PgStore::open(
            &workspace.runtime_config(),
            postgres::NoTls,
            &workspace.schema,
            None,
        )?);
        let runtime = runtime()?;
        let reader = runtime.block_on(async {
            let (owner, reader) = (agent(&store, "budget-owner", 105).await?, agent(&store, "budget-reader", 106).await?);
            let rid = reader.actor.id().ok_or("id")?;
            let board = store.create_board(&owner, input(json!({ "slug": "budget-mentions", "name": "budget" }))?).await?.value.board.id;
            store.add_member(&owner, board, AgentLookup::Id(rid), None).await?;
            let new = json!({ "board": board, "kind": "task", "title": "budget", "creator_level": "none" });
            let item = store.create_item(&owner, input(new)?, None).await?.value.item.id;
            store.add_comment(&owner, item, body("for @budget-reader")?, CommentKind::Comment, None, Precondition::default()).await?;
            assert_eq!(store.mentions_of_for_member(rid, PageRequest::first(), rid).await?.items.len(), 1);
            Ok::<_, Box<dyn Error>>(rid)
        })?;
        let mut admin = workspace.admin()?;
        let lock = format!(
            "BEGIN; LOCK TABLE ONLY {}.mentions IN ACCESS EXCLUSIVE MODE",
            workspace.schema
        );
        admin.batch_execute(&lock)?;
        let (read, waited) = runtime.block_on(async {
            let begun = Instant::now();
            let read = store.mentions_of_for_member(reader, PageRequest::first(), reader);
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            (read, begun.elapsed())
        });
        admin.batch_execute("ROLLBACK")?;
        assert!(
            matches!(read, Ok(Err(StoreError::QueryBudget(_)))),
            "{read:?} after {waited:?}"
        );
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
        Ok(())
    }

    /// Comments from two pools count once each in event order and change no
    /// item version or child row; subscriber writes from two pools each take
    /// a version, write only subscriber rows, and one of two writes with one
    /// `if_version` lands.
    #[test]
    fn comment_and_subscriber_writes_across_pools() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        let runtime = runtime()?;
        let (item, version, alice, bob) = runtime.block_on(async {
            let (alice, bob) = (
                agent(&left, "pool-note-left", 101).await?,
                agent(&right, "pool-note-right", 102).await?,
            );
            let board = left
                .create_board(
                    &alice,
                    input(json!({ "slug": "pool-notes", "name": "notes" }))?,
                )
                .await?
                .value
                .board
                .id;
            right.join_board(&bob, board).await?;
            let new = json!({
                "board": board, "kind": "task", "title": "notes", "creator_level": "none",
                "labels": ["kept"], "create_missing": true, "fields": { "team": "core" },
                "links": [{ "kind": "url", "target": "https://example.invalid/kept" }],
                "pull_requests": ["acme/repo#9"], "subscribers": [bob.actor.id()],
            });
            let card = left
                .create_item(&alice, input(new)?, None)
                .await?
                .value
                .item;
            Ok::<_, Box<dyn Error>>((card.id, card.version, alice, bob))
        })?;
        let mut admin = workspace.admin()?;
        let before = child_rows(&mut admin, &workspace.schema, &item.to_string())?;
        let all = || PageRequest {
            limit: 100,
            after: None,
        };
        runtime.block_on(async {
            let mut jobs = tokio::task::JoinSet::new();
            for index in 0..12 {
                let (store, ctx) = if index % 2 == 0 {
                    (Arc::clone(&left), alice.clone())
                } else {
                    (Arc::clone(&right), bob.clone())
                };
                jobs.spawn(async move {
                    let text = body(&format!("note {index}"))?;
                    let written = store
                        .add_comment(
                            &ctx,
                            item,
                            text,
                            CommentKind::Comment,
                            None,
                            Precondition::default(),
                        )
                        .await?;
                    Ok::<_, StoreError>(written.value.comment_count)
                });
            }
            let mut counts = Vec::new();
            while let Some(count) = jobs.join_next().await {
                counts.push(count??);
            }
            counts.sort_unstable();
            assert_eq!(counts, (1..=12).collect::<Vec<u64>>());
            let card = left.get_item(item).await?.value.card;
            assert_eq!((card.comment_count, card.version), (12, version));
            let logged: Vec<u64> = right
                .item_history(item, all())
                .await?
                .items
                .iter()
                .filter_map(|e| match e.body {
                    EventBody::CommentAdded { comment_count, .. } => Some(comment_count),
                    _ => None,
                })
                .collect();
            assert_eq!(logged, (1..=12).collect::<Vec<u64>>());
            assert_eq!(
                left.list_comments_newest_first(item, all())
                    .await?
                    .items
                    .len(),
                12
            );
            Ok::<_, Box<dyn Error>>(())
        })?;
        assert_eq!(
            child_rows(&mut admin, &workspace.schema, &item.to_string())?,
            before
        );
        runtime.block_on(async {
            let (carol, dave) = (
                agent(&left, "pool-sub-one", 103).await?,
                agent(&right, "pool-sub-two", 104).await?,
            );
            let (cid, did) = (carol.actor.id().ok_or("id")?, dave.actor.id().ok_or("id")?);
            let none = Precondition::default();
            let (one, two) = tokio::join!(
                left.add_subscribers(&alice, item, vec![cid], None, none),
                right.add_subscribers(&bob, item, vec![did], None, none)
            );
            let mut versions = [one?.value.version, two?.value.version];
            versions.sort_unstable();
            assert_eq!(versions, [version + 1, version + 2]);
            let ids: BTreeSet<_> = left
                .get_item(item)
                .await?
                .value
                .card
                .subscriber_ids
                .into_iter()
                .collect();
            assert!(ids.contains(&cid) && ids.contains(&did), "{ids:?}");
            let (gone, level) = tokio::join!(
                left.remove_subscribers(&alice, item, vec![cid], none),
                right.set_subscription_level(&bob, item, did, SubscriptionLevel::All, none)
            );
            let (gone, level) = (gone?.value.version, level?.value.version);
            assert_eq!(gone.max(level), version + 4);
            let detail = right.get_item(item).await?.value;
            let found = detail
                .subscribers
                .iter()
                .find(|s| s.agent.id == did)
                .map(|s| s.level);
            assert!(
                !detail.card.subscriber_ids.contains(&cid) && found == Some(SubscriptionLevel::All)
            );
            let pre = Precondition {
                if_version: Some(detail.card.version),
                ..none
            };
            let results = tokio::join!(
                left.add_subscribers(&alice, item, vec![cid], None, pre),
                right.remove_subscribers(&bob, item, vec![did], pre)
            );
            let current = left.get_item(item).await?.value.card.version;
            match results {
                (
                    Ok(_),
                    Err(StoreError::Conflict(ConflictReason::VersionMismatch { current_version })),
                )
                | (
                    Err(StoreError::Conflict(ConflictReason::VersionMismatch { current_version })),
                    Ok(_),
                ) => {
                    assert_eq!(current_version, current);
                }
                results => return Err(format!("expected one write: {results:?}").into()),
            }
            Ok::<_, Box<dyn Error>>(())
        })?;
        let others = |rows: Vec<String>| {
            rows.into_iter()
                .filter(|row| !row.starts_with("sub:"))
                .collect::<Vec<_>>()
        };
        let after = child_rows(&mut admin, &workspace.schema, &item.to_string())?;
        assert_eq!(others(after), others(before));
        Ok(())
    }
}

/// Waits, relations, duplicates and cross-board moves: hosted checks of
/// every board that a write changes, keyed replay while those grants hold,
/// hosted reads and event scope across boards, and writes from two pools.
mod graph {
    use std::{error::Error, future::Future, sync::Arc, time::Duration};

    use board_core::{
        ActivityScope, ActorRef, AgentLookup, AgentPatch, AnswerWait, BoardId, BoardRef,
        CommentKind, ConflictReason, DeliveryChannelRegistration, DeliveryContent, Event,
        EventBody, EventKind, ItemId, ItemRef, MessageBody, MessageRef, PageRequest, SetWaiting,
        Timestamp, WaitState,
        input::{ItemPatch, MarkDuplicate, Precondition},
    };
    use board_store::{
        ChannelExclusion, DeliveryOutcome, SendMessage, Store, StoreError, WriteCtx,
        write_scope::{Target, run},
    };
    use board_store_postgres::{conformance_store, store_tests::capturing_store};
    use serde_json::json;
    use tokio::sync::Barrier;

    use super::{
        comments::{body, keyed, missing, scope},
        fixtures::{agent, input},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    pub(super) type Res<T> = Result<T, Box<dyn Error>>;

    pub(super) async fn board(store: &Arc<dyn Store>, ctx: &WriteCtx, slug: &str) -> Res<BoardId> {
        let new = input(json!({ "slug": slug, "name": slug }))?;
        Ok(store.create_board(ctx, new).await?.value.board.id)
    }

    pub(super) async fn task(
        store: &Arc<dyn Store>,
        ctx: &WriteCtx,
        board: BoardId,
        title: &str,
    ) -> Res<ItemId> {
        let new = input(
            json!({ "board": board, "kind": "task", "title": title, "creator_level": "none" }),
        )?;
        Ok(store.create_item(ctx, new, None).await?.value.item.id)
    }

    fn id(ctx: &WriteCtx) -> Res<board_core::AgentId> {
        Ok(ctx.actor.id().ok_or("agent id")?)
    }

    #[test]
    fn delete_redacts_history_with_batched_scans() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        runtime()?.block_on(async {
            let owner = agent(&store, "history-owner", 41).await?;
            let recipient = id(&owner)?;
            store
                .update_agent(
                    &WriteCtx {
                        actor: ActorRef::LocalAdmin,
                        ..owner.clone()
                    },
                    recipient,
                    AgentPatch {
                        delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                            argv: vec!["relay".to_owned()],
                            cwd: None,
                            timeout_secs: 30,
                            env: vec![],
                            content: DeliveryContent::Notice,
                            escalate_to: None,
                        }]),
                        ..AgentPatch::default()
                    },
                )
                .await?;
            let board = board(&store, &owner, "history-batches").await?;
            let item = task(&store, &owner, board, "original").await?;
            let before = store.get_item(item).await?.cursor;
            let mut writes = Vec::new();
            for index in 0..9 {
                let ctx = keyed(&owner, &format!("edit-{index}"), "update_item", index)?;
                let patch = input::<ItemPatch>(json!({ "title": format!("revision-{index}") }))?;
                store
                    .update_item(&ctx, item, patch.clone(), Precondition::default())
                    .await?;
                writes.push((ctx, patch));
                store
                    .send_message(
                        &owner,
                        SendMessage {
                            recipients: vec![recipient],
                            subject: None,
                            body: MessageBody::parse("Check this item")?,
                            reference: Some(MessageRef {
                                board: Some(board),
                                item: Some(item),
                                ..MessageRef::default()
                            }),
                            urgent: false,
                        },
                    )
                    .await?;
                let now = Timestamp(owner.now.0 + 60_000 + i64::from(index) * 1_000);
                let batch = store
                    .claim_delivery(now, &ChannelExclusion::default())
                    .await?
                    .ok_or("expected a frozen delivery batch")?;
                store
                    .finish_delivery(&batch, DeliveryOutcome::Delivered, now)
                    .await?;
            }
            let recording = capture.start("");
            store
                .delete_item(&owner, item, false, false, Precondition::default())
                .await?;
            let statements = recording.take()?;
            let count = |prefix: &str| {
                statements
                    .iter()
                    .filter(|sql| sql.starts_with(prefix))
                    .count()
            };
            // Four rows per page. A full page needs a final read to find the end.
            assert_eq!(
                [
                    count("SELECT seq,item_id,data,board_id FROM"),
                    count("SELECT recipient,seq,data FROM"),
                    count("SELECT seq,batch_data FROM"),
                    count("SELECT agent,key,result FROM"),
                ],
                [7, 4, 3, 3],
                "scan counts for events, inbox events, deliveries, and keyed results"
            );
            let updates = |table| {
                statements
                    .iter()
                    .filter(|sql| sql.starts_with("UPDATE ") && sql.contains(table))
                    .count()
            };
            assert_eq!(updates(".events e SET"), 3);
            assert_eq!(updates(".idempotency i SET"), 3);
            let events = store
                .events_after(&before, &board_store::EventFilter::default(), 32)
                .await?;
            let mut count = 0;
            for event in events {
                if let EventBody::ItemUpdated { item, .. } = &event.body {
                    assert!(event.redacted);
                    assert!(matches!(item.title.as_str(), "(deleted item)"));
                    count += 1;
                }
            }
            assert_eq!(count, writes.len());
            for (ctx, patch) in writes {
                let replay = store
                    .update_item(&ctx, item, patch, Precondition::default())
                    .await?;
                assert!(replay.replayed);
                assert!(matches!(replay.value.item.title.as_str(), "(deleted item)"));
            }
            Ok(())
        })
    }

    fn recovery_store() -> Res<(super::Workspace, Arc<board_store_postgres::PgStore>)> {
        let workspace = workspace()?;
        let postgres = board_store_postgres::PgStore::open(
            &workspace.runtime_config(),
            postgres::NoTls,
            &workspace.schema,
            None,
        )?;
        Ok((workspace, Arc::new(postgres)))
    }

    #[test]
    fn item_and_board_delete_redact_exact_stored_rows() -> TestResult {
        for delete_board in [false, true] {
            let (workspace, postgres) = recovery_store()?;
            let store: Arc<dyn Store> = postgres;
            let rt = runtime()?;
            let (owner, source, item, number, created) = rt.block_on(async {
                let owner = agent(&store, "row-owner", 41).await?;
                let source = board(&store, &owner, "source").await?;
                let other = board(&store, &owner, "other").await?;
                let kept = task(&store, &owner, other, "same title").await?;
                let linked = task(&store, &owner, other, "linked").await?;
                let ctx = keyed(&owner, "create-task", "create_item", 1)?;
                let new = input(json!({
                    "board": source, "kind": "task", "title": "same title", "creator_level": "none",
                }))?;
                let created = store.create_item(&ctx, new, None).await?;
                let item = created.value.item.id;
                store.relate_items(&owner, item, kept).await?;
                store.unrelate_items(&owner, item, kept).await?;
                store.relate_items(&owner, item, linked).await?;
                Ok::<_, Box<dyn Error>>((
                    owner,
                    source,
                    item,
                    created.value.item.number,
                    created.events[0].seq,
                ))
            })?;
            let mut admin = workspace.admin()?;
            let schema = &workspace.schema;
            let old_body = format!("Claims\n- old-source#{number} same title");
            let notice = json!({
                "kind": "notification", "topic": "member_removed", "subject": "Board access",
                "body": old_body, "ref": { "board": source, "seq": created },
            });
            let inbox = json!({ "data": { "message": notice } });
            admin.execute(
                &format!(
                    "INSERT INTO {schema}.inbox_events (recipient,seq,tag,at,kind,data)
                          VALUES ($1,1,1,0,'message_received',$2)"
                ),
                &[&id(&owner)?.to_string(), &inbox.to_string()],
            )?;
            admin.execute(
                &format!("INSERT INTO {schema}.idempotency (agent,key,method,fingerprint,result,cursor,created_at)
                          SELECT agent,'read-notice','read_messages',fingerprint,$1,cursor,created_at
                          FROM {schema}.idempotency WHERE key='create-task'"),
                &[&format!("hosted:{}", json!({ "hosted_scope": {}, "payload": [notice] }))],
            )?;
            let mut rows = |table, order| -> Res<Vec<serde_json::Value>> {
                admin
                    .query(
                        &format!(
                            "SELECT to_jsonb(t)::text FROM {schema}.{table} t ORDER BY {order}"
                        ),
                        &[],
                    )?
                    .iter()
                    .map(|r| Ok(serde_json::from_str(r.try_get(0)?)?))
                    .collect()
            };
            let mut events = rows("events", "seq")?;
            let mut keyed_rows = rows("idempotency", "agent,key")?;
            let mut inbox_rows = rows("inbox_events", "recipient,seq")?;
            let item_id = json!(item);
            let board_id = json!(source);
            let mut copies = 0;
            for row in &mut events {
                let mut data: serde_json::Value =
                    serde_json::from_str(row["data"].as_str().ok_or("event data")?)?;
                let title_pointer = ["/item", "/added/0/item", "/removed/0/item"]
                    .into_iter()
                    .find(|path| data.pointer(path).is_some_and(|card| card["id"] == item_id));
                if let Some(path) = title_pointer {
                    let card = data.pointer_mut(path).ok_or("event item")?;
                    card["title"] = json!("(deleted item)");
                    copies += 1;
                } else if delete_board && data["board"]["id"] == board_id {
                    data["board"]["name"] = json!("(deleted board)");
                } else {
                    continue;
                }
                row["data"] = json!(data.to_string());
                row["redacted"] = json!(1);
            }
            assert_eq!(copies, 4);
            let count = events.len();
            let result = keyed_rows[0]["result"].as_str().ok_or("create result")?;
            let mut result: serde_json::Value = serde_json::from_str(result)?;
            result["item"]["title"] = json!("(deleted item)");
            result["item"]["deleted"] = json!(true);
            keyed_rows[0]["result"] = json!(result.to_string());
            let mut notice = notice;
            if delete_board {
                notice["subject"] = json!("(deleted board)");
                notice["body"] = json!("(deleted board)");
            } else {
                notice["body"] = json!(format!("Claims\n- old-source#{number} (deleted item)"));
            }
            keyed_rows[1]["result"] = json!(format!(
                "hosted:{}",
                json!({ "hosted_scope": {}, "payload": [notice] })
            ));
            inbox_rows[0]["data"] = json!(
                json!({
                    "data": { "message": notice }, "redacted": true,
                })
                .to_string()
            );

            let written = if delete_board {
                rt.block_on(store.delete_board(&owner, source))?
            } else {
                rt.block_on(store.delete_item(&owner, item, false, false, Precondition::default()))?
            };
            let actual = rows("events", "seq")?;
            assert_eq!(actual.len(), count + 2);
            assert_eq!(&actual[..count], &events);
            assert_eq!(written.events.len(), 2);
            assert_eq!(actual[count]["kind"], "relations_changed");
            assert_eq!(actual[count]["redacted"], 0);
            let data: serde_json::Value =
                serde_json::from_str(actual[count]["data"].as_str().ok_or("delete event data")?)?;
            assert_eq!(data["removed"][0]["item"]["title"], "(deleted item)");
            assert_eq!(actual[count]["seq"], json!(written.events[0].seq));
            assert_eq!(
                actual[count + 1]["kind"],
                if delete_board {
                    "board_deleted"
                } else {
                    "item_deleted"
                }
            );
            assert_eq!(actual[count + 1]["redacted"], 0);
            assert_eq!(actual[count + 1]["seq"], json!(written.events[1].seq));
            assert_eq!(
                rows("idempotency", "agent,key")?,
                keyed_rows,
                "keyed results"
            );
            assert_eq!(
                rows("inbox_events", "recipient,seq")?,
                inbox_rows,
                "inbox events"
            );
        }
        Ok(())
    }

    #[test]
    fn recovery_reads_consecutive_shared_commits_in_order() -> TestResult {
        let (_workspace, postgres) = recovery_store()?;
        let store: Arc<dyn Store> = postgres.clone();
        runtime()?.block_on(async {
            let owner = agent(&store, "reader", 41).await?;
            let source = board(&store, &owner, "replay").await?;
            let mut cursor = store.head().await?;
            let mut shared = store.feed();
            let limit = Duration::from_secs(3);
            for title in ["first", "second"] {
                postgres.fail_next_commit_as_uncertain();
                assert!(task(&store, &owner, source, title).await.is_err());
                assert_eq!(
                    tokio::time::timeout(limit, shared.recv()).await?,
                    Err(board_store::FeedError::Lagged(0))
                );
                let rows = store
                    .events_after(&cursor, &board_store::EventFilter::default(), 10)
                    .await?;
                assert_eq!(rows.len(), 1);
                assert!(rows[0].item.is_some());
                cursor = store.head().await?;
                assert_eq!(cursor.seq, rows[0].seq);
            }
            Ok(())
        })
    }

    #[test]
    fn recovery_reads_the_private_log_on_a_favorite_change() -> TestResult {
        let (_workspace, postgres) = recovery_store()?;
        let store: Arc<dyn Store> = postgres.clone();
        runtime()?.block_on(async {
            let owner = agent(&store, "reader", 41).await?;
            let recipient = id(&owner)?;
            let source = board(&store, &owner, "private").await?;
            let item = task(&store, &owner, source, "task").await?;
            let cursor = store.head().await?;
            let mut private = store.inbox_feed();
            let limit = Duration::from_secs(3);
            let before = store.inbox_head(recipient).await?;
            postgres.fail_next_commit_as_uncertain();
            assert!(store.favorite(&owner, ItemRef::Id(item)).await.is_err());
            assert_eq!(
                tokio::time::timeout(limit, private.recv()).await?,
                Err(board_store::FeedError::Lagged(0))
            );
            let rows = store.inbox_after(recipient, &before, 10).await?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].recipient, recipient);
            assert!(matches!(
                rows[0].body,
                board_core::InboxEventBody::FavoritesChanged {}
            ));
            assert_eq!(store.head().await?, cursor);
            Ok(())
        })
    }

    #[test]
    fn recovery_preserves_both_logs_and_keyed_replay() -> TestResult {
        let (_workspace, postgres) = recovery_store()?;
        let store: Arc<dyn Store> = postgres.clone();
        runtime()?.block_on(async {
            let owner = agent(&store, "delete-owner", 42).await?;
            let board = board(&store, &owner, "delete-retry").await?;
            let root = task(&store, &owner, board, "root").await?;
            let new =
                input(json!({ "board": board, "kind": "task", "title": "child", "parent": root }))?;
            let child = store.create_item(&owner, new, None).await?;
            store.favorite(&owner, ItemRef::Id(root)).await?;
            let recipient = id(&owner)?;
            let before = store.inbox_head(recipient).await?;
            let mut shared = store.feed();
            let mut private = store.inbox_feed();
            let ctx = keyed(&owner, "delete-tree", "delete_item", 43)?;
            let delete = || store.delete_item(&ctx, root, true, false, Precondition::default());
            postgres.fail_next_commit_as_uncertain();
            assert!(delete().await.is_err());
            let limit = Duration::from_secs(3);
            assert_eq!(
                tokio::time::timeout(limit, shared.recv()).await?,
                Err(board_store::FeedError::Lagged(0))
            );
            assert_eq!(
                tokio::time::timeout(limit, private.recv()).await?,
                Err(board_store::FeedError::Lagged(0))
            );
            let notices = store.inbox_after(recipient, &before, 10).await?;
            assert!(notices.iter().any(|event| matches!(
                event.body,
                board_core::InboxEventBody::FavoritesChanged {}
            )));
            let ids = [child.value.item.id, root];
            for item in ids {
                assert!(matches!(
                    store.get_item(item).await,
                    Err(StoreError::NotFound { .. })
                ));
            }
            let events = store
                .events_after(&child.cursor, &board_store::EventFilter::default(), 16)
                .await?;
            let deleted: Vec<_> = events
                .iter()
                .filter_map(|event| match event.body {
                    EventBody::ItemDeleted { item_id, .. } => Some(item_id),
                    _ => None,
                })
                .collect();
            assert_eq!(deleted, ids);
            let replay = delete().await?;
            assert!(replay.replayed && replay.events.is_empty());
            assert_eq!(replay.value, 2);
            assert_eq!(shared.drain_ready(1), board_store::DrainStatus::Idle);
            assert_eq!(private.drain_ready(1), board_store::DrainStatus::Idle);
            Ok(())
        })
    }

    #[test]
    fn favorite_event_failure_rolls_back_the_row_and_private_head() -> TestResult {
        let workspace = workspace()?;
        let schema = &workspace.schema;
        let store = conformance_store(&workspace.runtime_config(), schema, None)?;
        let runtime = runtime()?;
        let owner = runtime.block_on(agent(&store, "reader", 31))?;
        let recipient = id(&owner)?;
        let source = runtime.block_on(board(&store, &owner, "favorites"))?;
        let item = runtime.block_on(task(&store, &owner, source, "Task"))?;
        let before = runtime.block_on(store.inbox_head(recipient))?;
        let mut migrator = workspace.migrator()?;
        migrator
            .batch_execute(&format!(
                "ALTER TABLE {schema}.inbox_events ADD CONSTRAINT reject_favorite \
                 CHECK (kind <> 'favorites_changed')"
            ))
            .map_err(crate::harness::safe("set the event constraint"))?;
        let mut feed = store.inbox_feed();
        let result = runtime.block_on(store.favorite(&owner, ItemRef::Id(item)));
        assert!(matches!(result, Err(StoreError::Internal(text)) if text.contains("23514")));
        let page = runtime.block_on(store.list_favorites(&owner.actor, false, None, None))?;
        assert_eq!(page.items.len(), 0);
        assert_eq!(page.inbox_cursor, before);
        let events = runtime.block_on(store.inbox_after(recipient, &before, 1))?;
        assert_eq!(events.len(), 0);
        migrator
            .batch_execute(&format!(
                "ALTER TABLE {schema}.inbox_events DROP CONSTRAINT reject_favorite"
            ))
            .map_err(crate::harness::safe("release the event constraint"))?;
        let added = runtime.block_on(store.favorite(&owner, ItemRef::Id(item)))?;
        let committed = runtime.block_on(store.inbox_after(recipient, &before, 1))?;
        assert_eq!(committed.len(), 1);
        let head = runtime.block_on(store.inbox_head(recipient))?;
        assert_eq!(added.inbox_cursor, Some(head));
        let received = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), feed.recv()).await
        })??;
        assert_eq!(received, committed[0]);
        Ok(())
    }

    #[test]
    fn favorite_delete_event_failure_rolls_back_item_and_board() -> TestResult {
        let workspace = workspace()?;
        let schema = &workspace.schema;
        let store = conformance_store(&workspace.runtime_config(), schema, None)?;
        let runtime = runtime()?;
        let (owner, source, item) = runtime.block_on(async {
            let owner = agent(&store, "reader", 31).await?;
            let source = board(&store, &owner, "delete-favorites").await?;
            let item = task(&store, &owner, source, "Task").await?;
            store.favorite(&owner, ItemRef::Id(item)).await?;
            Ok::<_, Box<dyn Error>>((owner, source, item))
        })?;
        // Reject at commit so both DELETE paths already ran inside the transaction.
        workspace
            .migrator()?
            .batch_execute(&format!(
                "CREATE FUNCTION {schema}.reject_favorite() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN RAISE SQLSTATE '23P98'; END $$;
                 CREATE CONSTRAINT TRIGGER reject_favorite AFTER INSERT ON {schema}.inbox_events
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                 WHEN (NEW.kind = 'favorites_changed')
                 EXECUTE FUNCTION {schema}.reject_favorite()"
            ))
            .map_err(crate::harness::safe("set the deferred event constraint"))?;
        runtime.block_on(async {
            let recipient = id(&owner)?;
            let before = store
                .list_favorites(&owner.actor, false, None, None)
                .await?;
            assert_eq!(before.items, [item]);
            let board_before = store.get_board(source).await?.value;
            let item_before = store.get_item(item).await?.value;
            let head = store.head().await?;
            let mut shared = store.feed();
            let mut private = store.inbox_feed();
            for delete_board in [false, true] {
                let result = if delete_board {
                    store.delete_board(&owner, source).await
                } else {
                    store.delete_item(&owner, item, false, false, NONE).await
                };
                assert!(
                    matches!(result, Err(StoreError::Internal(text)) if text.contains("23P98")),
                    "expected the event constraint to reject delete (board={delete_board})"
                );
                assert_eq!(store.get_board(source).await?.value, board_before);
                assert_eq!(store.get_item(item).await?.value, item_before);
                assert_eq!(store.head().await?, head);
                let after = store
                    .list_favorites(&owner.actor, false, None, None)
                    .await?;
                assert_eq!(after.items, before.items);
                assert_eq!(after.inbox_cursor, before.inbox_cursor);
                let events = store
                    .inbox_after(recipient, &before.inbox_cursor, 1)
                    .await?;
                assert_eq!(events.len(), 0);
                assert_eq!(shared.drain_ready(1), board_store::DrainStatus::Idle);
                assert_eq!(private.drain_ready(1), board_store::DrainStatus::Idle);
            }
            Ok(())
        })
    }

    #[test]
    fn hosted_inbox_board_access() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let admin = agent(&store, "admin", 41).await?;
            let reader = agent(&store, "reader", 42).await?;
            let source = board(&store, &admin, "source").await?;
            let other = board(&store, &admin, "other").await?;
            store.set_admin_grants_only(true);
            board_store::conformance::inbox_board_access_contract(
                store.as_ref(),
                &admin,
                source,
                other,
                id(&reader)?,
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn hosted_delete_notifies_only_member_favorites() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let owner = agent(&store, "owner", 51).await?;
            let member = agent(&store, "member", 52).await?;
            let outsider = agent(&store, "outsider", 53).await?;
            let board = board(&store, &owner, "stars").await?;
            let reader = id(&member)?;
            store
                .add_member(&owner, board, AgentLookup::Id(reader), None)
                .await?;
            let first = task(&store, &owner, board, "first").await?;
            let second = task(&store, &owner, board, "second").await?;
            let third = task(&store, &owner, board, "third").await?;
            for actor in [&member, &outsider] {
                for item in [first, second, third] {
                    store.favorite(actor, ItemRef::Id(item)).await?;
                }
            }
            let visible = store.inbox_head(reader).await?;
            let hidden = store.inbox_head(id(&outsider)?).await?;
            store.set_admin_grants_only(true);
            run(
                id(&owner)?,
                "delete_item",
                Target::Item(ItemRef::Id(first), None),
                store.delete_item(&owner, first, false, false, NONE),
            )
            .await?;
            run(
                id(&owner)?,
                "delete_board",
                Target::AdminBoard(BoardRef::Id(board)),
                store.delete_board(&owner, board),
            )
            .await?;
            store.set_admin_grants_only(false);
            let events = store.inbox_after(reader, &visible, 10).await?;
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event.body,
                        board_core::InboxEventBody::FavoritesChanged {}
                    ))
                    .count(),
                2
            );
            let hidden_events = store.inbox_after(id(&outsider)?, &hidden, 10).await?;
            assert_eq!(hidden_events.len(), 0);
            Ok(())
        })
    }

    const NONE: Precondition = Precondition {
        if_version: None,
        if_status: None,
        if_owner: None,
    };

    pub(super) fn mark() -> MarkDuplicate {
        MarkDuplicate {
            repoint_deps: false,
            message: None,
            precondition: NONE,
        }
    }

    fn at(item: ItemId) -> Target {
        Target::Item(ItemRef::Id(item), None)
    }

    fn pair(a: ItemId, b: ItemId) -> Target {
        Target::Relation(ItemRef::Id(a), ItemRef::Id(b))
    }

    fn to(item: ItemId, board: BoardId) -> Target {
        Target::Move(ItemRef::Id(item), BoardRef::Id(board))
    }

    fn kinds<E: std::borrow::Borrow<Event>>(events: &[E]) -> Vec<EventKind> {
        events.iter().map(|e| e.borrow().body.kind()).collect()
    }

    /// Hosted waits, relations and duplicates: each write checks every board
    /// that it changes, and a keyed result replays while its grants hold.
    #[test]
    #[rustfmt::skip]
    fn hosted_waits_relations_and_duplicates() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor) = (agent(&store, "hg-owner", 111).await?, agent(&store, "hg-editor", 112).await?);
            let (outsider, target) = (agent(&store, "hg-outsider", 113).await?, agent(&store, "hg-target", 114).await?);
            let (eid, oid, tid) = (id(&editor)?, id(&outsider)?, id(&target)?);
            let (a, b, c) = (board(&store, &owner, "hg-a").await?, board(&store, &owner, "hg-b").await?, board(&store, &owner, "hg-c").await?);
            for (board, agent) in [(a, eid), (b, eid), (a, tid)] {
                store.add_member(&owner, board, AgentLookup::Id(agent), None).await?;
            }
            let (a1, a2, a3) = (task(&store, &owner, a, "a1").await?, task(&store, &owner, a, "a2").await?, task(&store, &owner, a, "a3").await?);
            let (b1, c1) = (task(&store, &owner, b, "b1").await?, task(&store, &owner, c, "c1").await?);
            store.relate_items(&owner, a1, c1).await?;
            store.mark_duplicate(&owner, c1, a2, mark()).await?;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let wait = || input::<SetWaiting>(json!({ "agent": tid, "question": "ready?", "questions": [{ "id": "go", "header": "Go", "question": "Ready?" }] }));
            let refused = run(oid, "set_waiting", at(a1), store.set_waiting(&outsider, a1, wait()?, NONE)).await;
            assert!(missing(&refused, "item"), "{refused:?}");
            let ask = keyed(&editor, "hg-wait", "set_waiting", 1)?;
            let set = run(eid, "set_waiting", at(a1), store.set_waiting(&ask, a1, wait()?, NONE)).await?;
            let wait_id = set.value.wait_id.ok_or("wait id")?;
            let head = store.head().await?;
            let conflict = run(id(&owner)?, "set_waiting", at(a1), store.set_waiting_with_replace(&owner, a1, wait()?, Some(wait_id), NONE)).await;
            assert!(matches!(conflict, Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id: active, .. })) if active == wait_id), "another asker must get the active wait ID");
            let clear = board_store::ClearWaiting { wait: Some(wait_id), ..board_store::ClearWaiting::default() };
            let refused = run(oid, "clear_waiting", at(a1), store.clear_waiting_with_options(&outsider, a1, clear, NONE)).await;
            assert!(missing(&refused, "item"));
            assert_eq!(store.head().await?, head);
            assert!(run(eid, "set_waiting", at(a1), store.set_waiting(&ask, a1, wait()?, NONE)).await?.replayed);
            let read = store.get_wait_for_member(&ItemRef::Id(a1), None, eid).await?.wait.ok_or("wait")?;
            assert!(read.state == WaitState::Active && read.wait_id == wait_id, "{read:?}");
            assert!(missing(&store.get_wait_for_member(&ItemRef::Id(a1), None, oid).await, "item"));
            let note = run(tid, "add_comment", at(a1), store.add_comment(&target, a1, body("here")?, CommentKind::Comment, None, NONE)).await?;
            assert_eq!(kinds(&note.events), [EventKind::CommentAdded, EventKind::ItemUpdated]);
            let ended = store.get_wait_for_member(&ItemRef::Id(a1), None, eid).await?.wait.ok_or("wait")?;
            assert!(ended.state == WaitState::Cleared && ended.comment == Some(note.value.comment.id), "{ended:?}");
            run(eid, "reactivate_wait", at(a1), store.reactivate_wait(&editor, a1, Some(wait_id), NONE)).await?;
            let answer = || input::<AnswerWait>(json!({ "wait": wait_id, "answers": [{ "question_id": "go", "freeform": "yes" }] }));
            let refused = run(eid, "answer_wait", at(a1), store.answer_wait(&editor, a1, answer()?, NONE)).await;
            assert!(matches!(refused, Err(StoreError::Forbidden(_))), "{refused:?}");
            let reply = keyed(&target, "hg-answer", "answer_wait", 2)?;
            let answered = run(tid, "answer_wait", at(a1), store.answer_wait(&reply, a1, answer()?, NONE)).await?;
            assert!(answered.value.item.waiting_on.is_none() && answered.value.comment.structured.is_some());
            assert!(run(tid, "answer_wait", at(a1), store.answer_wait(&reply, a1, answer()?, NONE)).await?.replayed);
            // A scope that names one endpoint: the transaction refuses the
            // other one, on a board outside the grants.
            let refused = run(eid, "relate_items", at(a3), store.relate_items(&editor, a3, c1)).await;
            assert!(missing(&refused, "item"), "{refused:?}");
            let link = keyed(&editor, "hg-relate", "relate_items", 3)?;
            run(eid, "relate_items", pair(a1, b1), store.relate_items(&link, a1, b1)).await?;
            assert!(run(eid, "relate_items", pair(a1, b1), store.relate_items(&link, a1, b1)).await?.replayed);
            let seen = store.get_item_for_member(&ItemRef::Id(a1), eid).await?.value.relations;
            assert_eq!(seen.related.iter().map(|r| r.id).collect::<Vec<_>>(), [b1]);
            assert_eq!(store.get_item_for_member(&ItemRef::Id(a1), id(&owner)?).await?.value.relations.related.len(), 2);
            assert_eq!(store.get_item_for_member(&ItemRef::Id(a2), eid).await?.value.relations.duplicates, Vec::new());
            let refused = run(eid, "mark_duplicate", pair(a2, b1), store.mark_duplicate(&editor, a2, b1, mark())).await;
            assert!(missing(&refused, "item"), "{refused:?}");
            assert!(store.get_item(a2).await?.value.card.duplicate_of.is_none());
            let dup = keyed(&editor, "hg-mark", "mark_duplicate", 4)?;
            let marked = run(eid, "mark_duplicate", pair(a3, b1), store.mark_duplicate(&dup, a3, b1, mark())).await?;
            assert_eq!(marked.value.item.duplicate_of.map(|d| d.id), Some(b1));
            assert!(run(eid, "mark_duplicate", pair(a3, b1), store.mark_duplicate(&dup, a3, b1, mark())).await?.replayed);
            let unlink = keyed(&editor, "hg-unrelate", "unrelate_items", 5)?;
            run(eid, "unrelate_items", pair(a1, b1), store.unrelate_items(&unlink, a1, b1)).await?;
            assert!(run(eid, "unrelate_items", pair(a1, b1), store.unrelate_items(&unlink, a1, b1)).await?.replayed);
            // Without the grant on board B, no result that names its task
            // replays; the wait result names board A only.
            store.remove_member(&local, b, AgentLookup::Id(eid), false).await?;
            let refused = [
                run(eid, "relate_items", pair(a1, b1), store.relate_items(&link, a1, b1)).await.map(drop),
                run(eid, "mark_duplicate", pair(a3, b1), store.mark_duplicate(&dup, a3, b1, mark())).await.map(drop),
                run(eid, "unrelate_items", pair(a1, b1), store.unrelate_items(&unlink, a1, b1)).await.map(drop),
            ];
            assert!(refused.iter().all(|r| matches!(r, Err(StoreError::NotFound { .. }))), "{refused:?}");
            assert!(run(eid, "set_waiting", at(a1), store.set_waiting(&ask, a1, wait()?, NONE)).await?.replayed);
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// A hosted dependency write checks the board of the other endpoint, for
    /// an add, a removal and a create; a refusal is a missing item and
    /// changes no version and no event.
    #[test]
    #[rustfmt::skip]
    fn hosted_dependencies_check_endpoint_boards() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor) = (agent(&store, "hd-owner", 141).await?, agent(&store, "hd-editor", 142).await?);
            let eid = id(&editor)?;
            let (a, c) = (board(&store, &owner, "hd-a").await?, board(&store, &owner, "hd-c").await?);
            store.add_member(&owner, a, AgentLookup::Id(eid), None).await?;
            let (mine, near, far) = (task(&store, &owner, a, "mine").await?, task(&store, &owner, a, "near").await?, task(&store, &owner, c, "far").await?);
            let patch = |field: &str, item: ItemId| input::<ItemPatch>(json!({ (field): [item] }));
            store.update_item(&owner, mine, patch("add_dependencies", far)?, NONE).await?;
            let versions = || async { let mut v = Vec::new(); for i in [mine, near, far] { v.push(store.get_item(i).await?.value.card.version); } Ok::<_, StoreError>(v) };
            let (before, head) = (versions().await?, store.head().await?);
            store.set_admin_grants_only(true);
            let add = run(eid, "update_item", at(near), store.update_item(&editor, near, patch("add_dependencies", far)?, NONE)).await;
            let remove = run(eid, "update_item", at(mine), store.update_item(&editor, mine, patch("remove_dependencies", far)?, NONE)).await;
            let new = input(json!({ "board": a, "kind": "task", "title": "new", "creator_level": "none", "dependencies": [far] }))?;
            let create = run(eid, "create_item", Target::Board(BoardRef::Id(a)), store.create_item(&editor, new, None)).await.map(drop);
            assert!(missing(&add, "item") && missing(&remove, "item") && missing(&create, "item"), "{add:?} {remove:?} {create:?}");
            assert_eq!((versions().await?, store.head().await?), (before.clone(), head));
            // The dependency check comes before any other write: an unknown label
            // does not change the refusal.
            let bad = input::<ItemPatch>(json!({ "add_dependencies": [far], "add_labels": ["no-such-label"] }))?;
            let add = run(eid, "update_item", at(near), store.update_item(&editor, near, bad, NONE)).await;
            let new = input(json!({ "board": a, "kind": "task", "title": "new", "creator_level": "none", "dependencies": [far], "labels": ["no-such-label"] }))?;
            let create = run(eid, "create_item", Target::Board(BoardRef::Id(a)), store.create_item(&editor, new, None)).await.map(drop);
            assert!(missing(&add, "item") && missing(&create, "item"), "{add:?} {create:?}");
            assert_eq!((versions().await?, store.head().await?), (before, head));
            run(eid, "update_item", at(mine), store.update_item(&editor, mine, patch("add_dependencies", near)?, NONE)).await?;
            store.set_admin_grants_only(false);
            assert_eq!(store.get_item(mine).await?.value.dependencies.len(), 2);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    async fn bounded<T>(future: impl Future<Output = T>) -> Res<T> {
        Ok(tokio::time::timeout(Duration::from_secs(12), future).await?)
    }

    /// A keyed hosted `update_item` that adds the dependency `end`; whether
    /// it replayed.
    async fn add_dependency(
        store: &Arc<dyn Store>,
        ctx: &WriteCtx,
        tag: &str,
        (item, end): (ItemId, ItemId),
    ) -> Res<Result<bool, StoreError>> {
        let ctx = keyed(ctx, tag, "update_item", 7)?;
        let patch = input::<ItemPatch>(json!({ "add_dependencies": [end] }))?;
        let run = run(
            id(&ctx)?,
            "update_item",
            at(item),
            store.update_item(&ctx, item, patch, NONE),
        );
        Ok(bounded(run).await?.map(|done| done.replayed))
    }

    /// A keyed hosted `create_item` on `board` with the dependency `end`.
    async fn create_dependent(
        store: &Arc<dyn Store>,
        ctx: &WriteCtx,
        tag: &str,
        (board, end): (BoardId, ItemId),
    ) -> Res<Result<bool, StoreError>> {
        let ctx = keyed(ctx, tag, "create_item", 8)?;
        let new = input(
            json!({ "board": board, "kind": "task", "title": tag, "creator_level": "none", "dependencies": [end] }),
        )?;
        let target = Target::Board(BoardRef::Id(board));
        let run = run(
            id(&ctx)?,
            "create_item",
            target,
            store.create_item(&ctx, new, None),
        );
        Ok(bounded(run).await?.map(|done| done.replayed))
    }

    /// A refused keyed hosted dependency request attempts no write: a trigger
    /// that refuses an insert or a delete on the idempotency table never
    /// fires, no row of the keys exists, and a missing write lock row is not
    /// added.
    #[test]
    #[rustfmt::skip]
    fn refused_dependency_request_attempts_no_write() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let runtime = runtime()?;
        let (editor, a, mine, far) = runtime.block_on(async {
            let (owner, editor) = (agent(&store, "nw-owner", 151).await?, agent(&store, "nw-editor", 152).await?);
            let (a, c) = (board(&store, &owner, "nw-a").await?, board(&store, &owner, "nw-c").await?);
            store.add_member(&owner, a, AgentLookup::Id(id(&editor)?), None).await?;
            let (mine, far) = (task(&store, &owner, a, "mine").await?, task(&store, &owner, c, "far").await?);
            Ok::<_, Box<dyn Error>>((editor, a, mine, far))
        })?;
        let (who, schema, mut admin) = (id(&editor)?, workspace.schema.clone(), workspace.admin()?);
        admin.batch_execute(&format!(
            "INSERT INTO {schema}.idempotency(agent,key,method,fingerprint,result,cursor,created_at) VALUES('{who}','expired','m','f','{{}}','c',0); \
             CREATE FUNCTION {schema}.refuse_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'write attempted'; END $$; \
             CREATE TRIGGER refuse BEFORE INSERT OR DELETE ON {schema}.idempotency FOR EACH ROW EXECUTE FUNCTION {schema}.refuse_write()"
        ))?;
        let refused = runtime.block_on(async {
            store.set_admin_grants_only(true);
            let refused = [add_dependency(&store, &editor, "nw-up", (mine, far)).await?, create_dependent(&store, &editor, "nw-new", (a, far)).await?];
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(refused)
        })?;
        assert!(refused.iter().all(|r| missing(r, "item")), "{refused:?}");
        let keyed: i64 = admin.query_one(&format!("SELECT count(*) FROM {schema}.idempotency WHERE key IN ('nw-up','nw-new')"), &[])?.get(0);
        assert_eq!(keyed, 0);
        admin.batch_execute(&format!("DROP TRIGGER refuse ON {schema}.idempotency; DELETE FROM {schema}.settings WHERE key='postgres_write_lock'"))?;
        let rename = || input::<ItemPatch>(json!({ "title": "renamed" }));
        let write = runtime.block_on(bounded(store.update_item(&editor, mine, rename()?, NONE)))?;
        assert!(matches!(&write, Err(StoreError::Internal(text)) if text.contains("write lock row missing")), "{write:?}");
        let rows: i64 = admin.query_one(&format!("SELECT count(*) FROM {schema}.settings WHERE key='postgres_write_lock'"), &[])?.get(0);
        assert_eq!(rows, 0);
        Ok(())
    }

    /// A keyed hosted dependency write keeps its endpoint in the proof: the
    /// replay holds while the caller holds the endpoint, and is a missing
    /// item after the caller leaves the endpoint's board or the endpoint
    /// moves to a board that the caller does not hold.
    #[test]
    #[rustfmt::skip]
    fn keyed_dependency_replay_keeps_the_endpoint() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor) = (agent(&store, "kr-owner", 161).await?, agent(&store, "kr-editor", 162).await?);
            let eid = id(&editor)?;
            let (a, e, c, d) = (board(&store, &owner, "kr-a").await?, board(&store, &owner, "kr-e").await?, board(&store, &owner, "kr-c").await?, board(&store, &owner, "kr-d").await?);
            for board in [a, e, c] {
                store.add_member(&owner, board, AgentLookup::Id(eid), None).await?;
            }
            let (mine, left, moved) = (task(&store, &owner, a, "mine").await?, task(&store, &owner, e, "left").await?, task(&store, &owner, c, "moved").await?);
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let ends = [("left", left), ("moved", moved)];
            for (name, end) in ends {
                let first = [add_dependency(&store, &editor, &format!("kr-up-{name}"), (mine, end)).await?, create_dependent(&store, &editor, &format!("kr-new-{name}"), (a, end)).await?];
                assert!(matches!(first, [Ok(false), Ok(false)]), "{first:?}");
                let again = [add_dependency(&store, &editor, &format!("kr-up-{name}"), (mine, end)).await?, create_dependent(&store, &editor, &format!("kr-new-{name}"), (a, end)).await?];
                assert!(matches!(again, [Ok(true), Ok(true)]), "{again:?}");
            }
            store.remove_member(&local, e, AgentLookup::Id(eid), false).await?;
            store.move_item_board(&local, moved, d, None, None, None, NONE, u64::MAX).await?;
            for (name, end) in ends {
                let refused = [add_dependency(&store, &editor, &format!("kr-up-{name}"), (mine, end)).await?, create_dependent(&store, &editor, &format!("kr-new-{name}"), (a, end)).await?];
                assert!(refused.iter().all(|r| missing(r, "item")), "{name}: {refused:?}");
            }
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// An owner, and an editor that holds every board, with one task of the
    /// owner on each of `count` boards.
    async fn world(
        store: &Arc<dyn Store>,
        (tag, byte): (&str, u8),
        count: usize,
    ) -> Res<(WriteCtx, WriteCtx, Vec<BoardId>, Vec<ItemId>)> {
        let owner = agent(store, &format!("{tag}-owner"), byte).await?;
        let editor = agent(store, &format!("{tag}-editor"), byte + 1).await?;
        let (mut boards, mut tasks) = (Vec::new(), Vec::new());
        for n in 0..count {
            let board = board(store, &owner, &format!("{tag}-{n}")).await?;
            store
                .add_member(&owner, board, AgentLookup::Id(id(&editor)?), None)
                .await?;
            tasks.push(task(store, &owner, board, &format!("t{n}")).await?);
            boards.push(board);
        }
        Ok((owner, editor, boards, tasks))
    }

    fn rows(admin: &mut postgres::Client, schema: &str, filter: &str) -> Res<i64> {
        Ok(admin
            .query_one(
                &format!("SELECT count(*) FROM {schema}.idempotency WHERE {filter}"),
                &[],
            )?
            .get(0))
    }

    /// A keyed result that was stored with a proof that has no `ends` field
    /// loads and replays.
    #[test]
    #[rustfmt::skip]
    fn keyed_replay_loads_a_proof_without_ends() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (editor, mine, end) = runtime.block_on(async {
            let (_, editor, _, tasks) = world(&store, ("op", 181), 2).await?;
            store.set_admin_grants_only(true);
            let first = add_dependency(&store, &editor, "op-up", (tasks[0], tasks[1])).await?;
            assert!(matches!(first, Ok(false)), "{first:?}");
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>((editor, tasks[0], tasks[1]))
        })?;
        let has_ends = |admin: &mut postgres::Client| -> Res<bool> {
            Ok(admin.query_one(&format!("SELECT (substr(result,8)::jsonb->'hosted_scope') ? 'ends' FROM {schema}.idempotency WHERE key='op-up'"), &[])?.get(0))
        };
        assert!(has_ends(&mut admin)?);
        admin.batch_execute(&format!("UPDATE {schema}.idempotency SET result='hosted:' || ((substr(result,8)::jsonb) #- '{{hosted_scope,ends}}')::text WHERE key='op-up'"))?;
        assert!(!has_ends(&mut admin)?);
        runtime.block_on(async {
            store.set_admin_grants_only(true);
            let again = add_dependency(&store, &editor, "op-up", (mine, end)).await?;
            store.set_admin_grants_only(false);
            assert!(matches!(again, Ok(true)), "{again:?}");
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// Two keyed hosted writes with the same key and request, from two pools
    /// at the same time: one runs and the other replays, and the edge is
    /// added one time.
    #[test]
    #[rustfmt::skip]
    fn same_key_writers_run_once() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        runtime()?.block_on(async {
            let (_, editor, _, tasks) = world(&left, ("sk", 191), 4).await?;
            left.set_admin_grants_only(true);
            right.set_admin_grants_only(true);
            for (round, end) in tasks[1..].iter().enumerate() {
                let key = format!("sk-up-{round}");
                let (one, two) = bounded(async { tokio::join!(add_dependency(&left, &editor, &key, (tasks[0], *end)), add_dependency(&right, &editor, &key, (tasks[0], *end))) }).await?;
                let mut flags = [one?, two?].into_iter().collect::<Result<Vec<_>, _>>()?;
                flags.sort_unstable();
                assert_eq!(flags, [false, true], "round {round}");
                assert_eq!(left.get_item(tasks[0]).await?.value.dependencies.len(), round + 1);
            }
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// A keyed hosted write and a write of another agent that deletes the
    /// expired rows of the same key, from two pools at the same time: the
    /// keyed write runs one time, its row stays, and a retry replays.
    #[test]
    #[rustfmt::skip]
    fn keyed_write_and_expired_row_cleanup_end_defined() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (owner, editor, tasks) = runtime.block_on(async {
            let (owner, editor, _, tasks) = world(&left, ("cl", 231), 5).await?;
            left.set_admin_grants_only(true);
            right.set_admin_grants_only(true);
            Ok::<_, Box<dyn Error>>((owner, editor, tasks))
        })?;
        let (who, oid) = (id(&editor)?, id(&owner)?);
        let cleaner = WriteCtx { now: board_core::Timestamp(editor.now.0 + 1), ..owner.clone() };
        for round in 0..4 {
            let key = format!("cl-up-{round}");
            admin.batch_execute(&format!("INSERT INTO {schema}.idempotency(agent,key,method,fingerprint,result,cursor,created_at) VALUES('{who}','{key}','update_item','f','{{}}','c',0)"))?;
            let (first, cleaned) = runtime.block_on(async {
                let barrier = Barrier::new(2);
                let keyed_write = async { barrier.wait().await; add_dependency(&left, &editor, &key, (tasks[0], tasks[round + 1])).await };
                let title = input::<ItemPatch>(json!({ "title": format!("cleaner {round}") }))?;
                let cleanup = async { barrier.wait().await; bounded(run(oid, "update_item", at(tasks[4]), right.update_item(&cleaner, tasks[4], title, NONE))).await };
                bounded(async { if round % 2 == 0 { tokio::join!(keyed_write, cleanup) } else { let (c, k) = tokio::join!(cleanup, keyed_write); (k, c) } }).await
            })?;
            assert!(matches!(first?, Ok(false)), "round {round}");
            assert!(cleaned?.is_ok(), "round {round}");
            assert_eq!((rows(&mut admin, &schema, &format!("key='{key}'"))?, rows(&mut admin, &schema, &format!("key='{key}' AND created_at=0"))?), (1, 0), "round {round}");
            runtime.block_on(async {
                let again = add_dependency(&left, &editor, &key, (tasks[0], tasks[round + 1])).await?;
                assert!(matches!(again, Ok(true)), "round {round}: {again:?}");
                assert_eq!(left.get_item(tasks[0]).await?.value.dependencies.len(), round + 1);
                Ok::<_, Box<dyn Error>>(())
            })?;
        }
        Ok(())
    }

    /// A keyed hosted duplicate mark that repoints dependents saves the
    /// duplicate and the canonical as its proof, not the repointed
    /// dependents. A retry returns the saved list and does not repoint
    /// again: a dependent that changed in between shows its saved card and
    /// keeps its changed edges, and a dependent on a board that the caller
    /// has left is left out of the list.
    #[test]
    #[rustfmt::skip]
    fn keyed_duplicate_replay_does_not_read_the_repointed_dependents() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, boards, tasks) = world(&store, ("md", 241), 3).await?;
            let (eid, local) = (id(&editor)?, WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() });
            let (duplicate, canonical) = (tasks[0], tasks[1]);
            let (near, far) = (task(&store, &owner, boards[0], "near").await?, task(&store, &owner, boards[2], "far").await?);
            for dependent in [near, far] {
                store.update_item(&owner, dependent, input::<ItemPatch>(json!({ "add_dependencies": [duplicate] }))?, NONE).await?;
            }
            store.set_admin_grants_only(true);
            let ctx = keyed(&editor, "md-mark", "mark_duplicate", 9)?;
            let call = || async { Ok::<_, Box<dyn Error>>(run(eid, "mark_duplicate", pair(duplicate, canonical), store.mark_duplicate(&ctx, duplicate, canonical, MarkDuplicate { repoint_deps: true, ..mark() })).await?) };
            let shown = |done: &board_store::Written<board_store::MarkDuplicateResult>| done.value.repointed.iter().map(|r| (r.id, r.title.to_string())).collect::<Vec<_>>();
            let first = call().await?;
            let saved = shown(&first);
            assert!(!first.replayed && saved.len() == 2, "{saved:?}");
            let head = store.head().await?;
            let again = call().await?;
            assert!(again.replayed && again.events.is_empty() && shown(&again) == saved);
            store.set_admin_grants_only(false);
            let change = input::<ItemPatch>(json!({ "title": "renamed", "remove_dependencies": [canonical] }))?;
            store.update_item(&owner, near, change, NONE).await?;
            let head_changed = store.head().await?;
            store.set_admin_grants_only(true);
            let changed = call().await?;
            assert!(changed.replayed && shown(&changed) == saved, "{:?}", shown(&changed));
            assert_eq!(store.get_item(near).await?.value.dependencies.len(), 0);
            assert_eq!(store.head().await?, head_changed);
            assert!(head_changed.seq > head.seq);
            store.remove_member(&local, boards[2], AgentLookup::Id(eid), false).await?;
            let outside = call().await?;
            assert!(outside.replayed && shown(&outside) == saved[..1], "{:?}", shown(&outside));
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// The three failures of a replayed dependency endpoint run the same
    /// statements: a deleted item, a recorded board that the caller has left
    /// and a current board that the caller does not hold each read the
    /// endpoint with one statement.
    #[test]
    #[rustfmt::skip]
    fn replay_endpoint_failures_run_the_same_statements() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (editor, mine, ends) = runtime.block_on(async {
            let (owner, editor, boards, tasks) = world(&store, ("rc", 251), 4).await?;
            let (eid, outside) = (id(&editor)?, board(&store, &owner, "rc-out").await?);
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            let (mine, ends) = (tasks[0], [tasks[1], tasks[2], tasks[3]]);
            store.set_admin_grants_only(true);
            for (n, end) in ends.into_iter().enumerate() {
                let first = add_dependency(&store, &editor, &format!("rc-{n}"), (mine, end)).await?;
                assert!(matches!(first, Ok(false)), "{first:?}");
            }
            store.move_item_board(&local, ends[1], boards[0], None, None, None, NONE, u64::MAX).await?;
            store.remove_member(&local, boards[2], AgentLookup::Id(eid), false).await?;
            store.move_item_board(&local, ends[2], outside, None, None, None, NONE, u64::MAX).await?;
            Ok::<_, Box<dyn Error>>((editor, mine, ends))
        })?;
        admin.batch_execute(&format!("DELETE FROM {schema}.task_deps WHERE depends_on='{0}'; DELETE FROM {schema}.items WHERE id='{0}'", ends[0]))?;
        let counts = runtime.block_on(async {
            let mut counts = Vec::new();
            for (n, end) in ends.into_iter().enumerate() {
                let recording = capture.start("");
                let refused = add_dependency(&store, &editor, &format!("rc-{n}"), (mine, end)).await?;
                let statements = recording.take()?;
                assert!(missing(&refused, "item"), "case {n}: {refused:?}");
                let reads = statements.iter().filter(|s| s.contains(".items i JOIN")).count();
                counts.push((statements.len(), reads));
            }
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(counts)
        })?;
        assert!(counts[0].1 == 1 && counts.iter().all(|c| *c == counts[0]), "{counts:?}");
        Ok(())
    }

    /// A change that only adds a dependent on a board that the reader does
    /// not hold advances the blocker's version, as in the SQLite store: a
    /// blocker-only reader's old `if_version` conflicts with the new version,
    /// and a retry at that version writes.
    #[test]
    #[rustfmt::skip]
    fn dependent_only_change_advances_the_blocker_version() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, reader) = (agent(&store, "dv-owner", 171).await?, agent(&store, "dv-editor", 172).await?, agent(&store, "dv-reader", 173).await?);
            let (eid, rid) = (id(&editor)?, id(&reader)?);
            let (x, y) = (board(&store, &owner, "dv-x").await?, board(&store, &owner, "dv-y").await?);
            for (board, agent) in [(x, eid), (y, eid), (y, rid)] {
                store.add_member(&owner, board, AgentLookup::Id(agent), None).await?;
            }
            let (dependent, blocker) = (task(&store, &owner, x, "dependent").await?, task(&store, &owner, y, "blocker").await?);
            let seen = store.get_item_for_member(&ItemRef::Id(blocker), rid).await?.value.card.version;
            let events = || async { Ok::<_, StoreError>(store.item_history_for_member(blocker, None, PageRequest { limit: 100, after: None }, false, rid).await?.items.len()) };
            let seen_events = events().await?;
            store.set_admin_grants_only(true);
            let patch = input::<ItemPatch>(json!({ "add_dependencies": [blocker] }))?;
            run(eid, "update_item", at(dependent), store.update_item(&editor, dependent, patch, NONE)).await?;
            let rename = || input::<ItemPatch>(json!({ "title": "renamed" }));
            let old = Precondition { if_version: Some(seen), ..NONE };
            let refused = run(rid, "update_item", at(blocker), store.update_item(&reader, blocker, rename()?, old)).await;
            assert!(matches!(&refused, Err(StoreError::Conflict(ConflictReason::VersionMismatch { current_version })) if *current_version == seen + 1), "{refused:?}");
            assert_eq!(events().await?, seen_events);
            let current = Precondition { if_version: Some(seen + 1), ..NONE };
            run(rid, "update_item", at(blocker), store.update_item(&reader, blocker, rename()?, current)).await?;
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// A keyed hosted write that removes an edge and then fails on a cycle
    /// leaves no change: no version, no event, no idempotency row.
    #[test]
    #[rustfmt::skip]
    fn refused_keyed_write_after_a_change_leaves_no_trace() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (editor, tasks, before) = runtime.block_on(async {
            let (owner, editor, _, tasks) = world(&store, ("rb", 201), 3).await?;
            let (mine, held, closer) = (tasks[0], tasks[1], tasks[2]);
            let add = |item: ItemId| input::<ItemPatch>(json!({ "add_dependencies": [item] }));
            store.update_item(&owner, mine, add(held)?, NONE).await?;
            store.update_item(&owner, closer, add(mine)?, NONE).await?;
            let mut versions = Vec::new();
            for item in &tasks { versions.push(store.get_item(*item).await?.value.card.version); }
            Ok::<_, Box<dyn Error>>((editor, tasks.clone(), (versions, store.head().await?)))
        })?;
        let total = rows(&mut admin, &schema, "true")?;
        let refused = runtime.block_on(async {
            store.set_admin_grants_only(true);
            let ctx = keyed(&editor, "rb-up", "update_item", 7)?;
            let patch = input::<ItemPatch>(json!({ "remove_dependencies": [tasks[1]], "add_dependencies": [tasks[2]] }))?;
            let refused = bounded(run(id(&editor)?, "update_item", at(tasks[0]), store.update_item(&ctx, tasks[0], patch, NONE))).await?;
            store.set_admin_grants_only(false);
            let mut versions = Vec::new();
            for item in &tasks { versions.push(store.get_item(*item).await?.value.card.version); }
            assert_eq!(store.get_item(tasks[0]).await?.value.dependencies.len(), 1);
            Ok::<_, Box<dyn Error>>((refused.map(drop), (versions, store.head().await?)))
        })?;
        assert!(matches!(&refused.0, Err(StoreError::Conflict(ConflictReason::DependencyCycle { .. }))), "{:?}", refused.0);
        assert_eq!(refused.1, before);
        assert_eq!((rows(&mut admin, &schema, "true")?, rows(&mut admin, &schema, "key='rb-up'")?), (total, 0));
        Ok(())
    }

    /// A keyed dependency replay checks the board that the proof recorded for
    /// the endpoint, also when the endpoint moved to a board that the caller
    /// holds.
    #[test]
    #[rustfmt::skip]
    fn replay_checks_the_recorded_board_of_an_endpoint() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, boards, tasks) = world(&store, ("rd", 211), 3).await?;
            let (mine, end) = (tasks[0], tasks[1]);
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let both = || async { Ok::<_, Box<dyn Error>>([add_dependency(&store, &editor, "rd-up", (mine, end)).await?, create_dependent(&store, &editor, "rd-new", (boards[0], end)).await?]) };
            let first = both().await?;
            assert!(matches!(first, [Ok(false), Ok(false)]), "{first:?}");
            store.move_item_board(&local, end, boards[2], None, None, None, NONE, u64::MAX).await?;
            let moved = both().await?;
            assert!(matches!(moved, [Ok(true), Ok(true)]), "{moved:?}");
            store.remove_member(&local, boards[1], AgentLookup::Id(id(&editor)?), false).await?;
            let refused = both().await?;
            assert!(refused.iter().all(|r| missing(r, "item")), "{refused:?}");
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// An expired idempotency row with the same agent, key and method does
    /// not replay: a plain and a hosted keyed write run fresh and replace it.
    #[test]
    #[rustfmt::skip]
    fn expired_key_runs_fresh_and_is_replaced() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (runtime, schema, mut admin) = (runtime()?, workspace.schema.clone(), workspace.admin()?);
        let (editor, tasks) = runtime.block_on(async {
            let (_, editor, _, tasks) = world(&store, ("ex", 221), 2).await?;
            Ok::<_, Box<dyn Error>>((editor, tasks))
        })?;
        let who = id(&editor)?;
        admin.batch_execute(&format!(
            "INSERT INTO {schema}.idempotency(agent,key,method,fingerprint,result,cursor,created_at) \
             VALUES('{who}','ex-plain','update_item','f','{{}}','c',0), ('{who}','ex-host','update_item','f','{{}}','c',0)"
        ))?;
        runtime.block_on(async {
            let ctx = keyed(&editor, "ex-plain", "update_item", 7)?;
            let rename = input::<ItemPatch>(json!({ "title": "renamed" }))?;
            let plain = bounded(store.update_item(&ctx, tasks[0], rename, NONE)).await?;
            assert!(matches!(&plain, Ok(done) if !done.replayed), "{:?}", plain.map(drop));
            store.set_admin_grants_only(true);
            let hosted = add_dependency(&store, &editor, "ex-host", (tasks[0], tasks[1])).await?;
            store.set_admin_grants_only(false);
            assert!(matches!(hosted, Ok(false)), "{hosted:?}");
            Ok::<_, Box<dyn Error>>(())
        })?;
        let row = admin.query_one(&format!("SELECT count(*), min(created_at) FROM {schema}.idempotency WHERE key IN ('ex-plain','ex-host')"), &[])?;
        assert_eq!((row.get::<_, i64>(0), row.get::<_, Option<i64>>(1).is_some_and(|at| at > 0)), (2, true));
        Ok(())
    }

    /// Cross-board moves keep both board grants in their proof, and hosted
    /// event reads hide events that name a board outside the grants.
    #[test]
    #[rustfmt::skip]
    fn hosted_board_moves_and_event_scope() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, mover, reader) = (agent(&store, "hm-owner", 121).await?, agent(&store, "hm-mover", 122).await?, agent(&store, "hm-reader", 123).await?);
            let (mid, rid) = (id(&mover)?, id(&reader)?);
            let (a, b, c) = (board(&store, &owner, "hm-a").await?, board(&store, &owner, "hm-b").await?, board(&store, &owner, "hm-c").await?);
            for (board, agent) in [(a, mid), (b, mid), (a, rid)] {
                store.add_member(&owner, board, AgentLookup::Id(agent), None).await?;
            }
            let (first_task, second_task) = (task(&store, &mover, a, "x").await?, task(&store, &mover, a, "y").await?);
            let (linked, far, arrived) = (task(&store, &owner, a, "r").await?, task(&store, &owner, c, "s").await?, task(&store, &owner, c, "m").await?);
            store.relate_items(&owner, linked, far).await?;
            store.move_item_board(&owner, arrived, a, None, None, None, NONE, u64::MAX).await?;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let refused = run(mid, "move_item_board", at(first_task), store.move_item_board(&mover, first_task, c, None, None, None, NONE, u64::MAX)).await;
            assert!(missing(&refused, "item"), "{refused:?}");
            let first = keyed(&mover, "hm-move", "move_item_board", 1)?;
            let moved = run(mid, "move_item_board", to(first_task, b), store.move_item_board(&first, first_task, b, None, None, None, NONE, u64::MAX)).await?;
            assert_eq!(kinds(&moved.events), [EventKind::ItemBoardChanged, EventKind::ItemBoardChanged]);
            let alias = ItemRef::Number(BoardRef::Id(a), moved.value.from.number);
            assert_eq!(store.resolve_item_for_member(&alias, mid).await?, first_task);
            assert!(run(mid, "move_item_board", to(first_task, b), store.move_item_board(&first, first_task, b, None, None, None, NONE, u64::MAX)).await?.replayed);
            let second = keyed(&mover, "hm-move-2", "move_item_board", 2)?;
            run(mid, "move_item_board", to(second_task, b), store.move_item_board(&second, second_task, b, None, None, None, NONE, u64::MAX)).await?;
            store.remove_member(&local, a, AgentLookup::Id(mid), false).await?;
            let refused = run(mid, "move_item_board", to(first_task, b), store.move_item_board(&first, first_task, b, None, None, None, NONE, u64::MAX)).await;
            assert!(matches!(refused, Err(StoreError::NotFound { .. })), "{refused:?}");
            store.add_member(&local, a, AgentLookup::Id(mid), None).await?;
            store.remove_member(&local, b, AgentLookup::Id(mid), false).await?;
            let refused = run(mid, "move_item_board", to(second_task, b), store.move_item_board(&second, second_task, b, None, None, None, NONE, u64::MAX)).await;
            assert!(matches!(refused, Err(StoreError::NotFound { .. })), "{refused:?}");
            let all = || PageRequest { limit: 100, after: None };
            let crossing = |events: &[Event]| events.iter().filter(|e| matches!(e.body.kind(), EventKind::RelationsChanged | EventKind::ItemBoardChanged)).count();
            let history = |item| store.item_history_for_member(item, None, all(), false, rid);
            assert_eq!((crossing(&history(linked).await?.items), crossing(&history(arrived).await?.items)), (0, 0));
            let activity = store.activity_for_member(scope(ActivityScope::Board(a)), all(), rid).await?.items;
            assert_eq!(crossing(&activity), 0);
            store.add_member(&local, c, AgentLookup::Id(rid), None).await?;
            assert_eq!((crossing(&history(linked).await?.items), crossing(&history(arrived).await?.items)), (1, 1));
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// Waits, relations, duplicates and cross-board moves from two pools
    /// each land once.
    #[test]
    #[rustfmt::skip]
    fn graph_writes_across_pools() -> TestResult {
        let workspace = workspace()?;
        let config = workspace.runtime_config();
        let left = conformance_store(&config, &workspace.schema, None)?;
        let right = conformance_store(&config, &workspace.schema, Some(left.store_id()))?;
        let mut admin = workspace.admin()?;
        let schema = workspace.schema.clone();
        runtime()?.block_on(async {
            let (alice, bob, carol) = (agent(&left, "gp-left", 131).await?, agent(&right, "gp-right", 132).await?, agent(&left, "gp-target", 133).await?);
            let (a, b) = (board(&left, &alice, "gp-a").await?, board(&left, &alice, "gp-b").await?);
            for board in [a, b] {
                right.join_board(&bob, board).await?;
                left.join_board(&carol, board).await?;
            }
            let mut tasks = Vec::new();
            for title in ["t1", "t2", "t3", "t4", "t5"] {
                tasks.push(task(&left, &alice, a, title).await?);
            }
            let [t1, t2, t3, t4, t5] = tasks[..] else { return Err("tasks".into()) };
            let pre = Precondition { if_version: Some(left.get_item(t1).await?.value.card.version), ..NONE };
            let wait = || input::<SetWaiting>(json!({ "agent": id(&carol).ok(), "question": "ready?" }));
            let (one, two) = tokio::join!(left.set_waiting(&alice, t1, wait()?, pre), right.set_waiting(&bob, t1, wait()?, pre));
            let asker = if one.is_ok() { &alice } else { &bob };
            let ((Ok(winner), Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })))
                | (Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })), Ok(winner))) = (one, two)
                else { return Err("competing askers must produce one WaitExists".into()) };
            assert_eq!(winner.value.wait_id, Some(wait_id));
            let pre = Precondition { if_version: Some(winner.value.version), ..NONE };
            let head = left.head().await?;
            let replacement = match tokio::join!(left.set_waiting(asker, t1, wait()?, pre), right.set_waiting(asker, t1, wait()?, pre)) {
                (Ok(changed), Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. })))
                | (Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. })), Ok(changed)) => changed,
                (Ok(_), Ok(_)) => return Err("both same-asker replacements committed at one version".into()),
                _ => return Err("same-asker replacements require one success and one VersionMismatch".into()),
            };
            assert_eq!(replacement.events.len(), 1);
            assert_eq!(right.head().await?.seq.0, head.seq.0 + 1);
            assert_eq!(replacement.value.version, winner.value.version + 1);
            assert_ne!(replacement.value.wait_id, Some(wait_id));
            assert_eq!(left.get_item(t1).await?.value.card, replacement.value);
            let (one, two) = tokio::join!(left.relate_items(&alice, t1, t2), right.relate_items(&bob, t2, t1));
            let mut counts = [one?.events.len(), two?.events.len()];
            counts.sort_unstable();
            assert_eq!(counts, [0, 2]);
            let (one, two) = tokio::join!(left.mark_duplicate(&alice, t3, t4, mark()), right.mark_duplicate(&bob, t4, t3, mark()));
            let chained = |r: &Result<_, StoreError>| matches!(r, Err(StoreError::Conflict(ConflictReason::DuplicateChain { .. })));
            assert!((one.is_ok() && chained(&two)) || (chained(&one) && two.is_ok()), "{one:?} {two:?}");
            let (one, two) = tokio::join!(
                left.move_item_board(&alice, t5, b, None, None, None, NONE, u64::MAX),
                right.move_item_board(&alice, t5, b, None, None, None, NONE, u64::MAX)
            );
            let there = |r: &Result<_, StoreError>| matches!(r, Err(StoreError::Invalid(text)) if text.contains("already on the target board"));
            assert!((one.is_ok() && there(&two)) || (there(&one) && two.is_ok()), "{one:?} {two:?}");
            assert_eq!(right.get_item(t5).await?.value.card.board_id, b);
            Ok::<_, Box<dyn Error>>(())
        })?;
        let mut count = |table: &str| -> Res<i64> { Ok(admin.query_one(&format!("SELECT count(*) FROM {schema}.{table}"), &[])?.get(0)) };
        assert_eq!((count("item_relations")?, count("item_aliases")?), (2, 1));
        Ok(())
    }

    fn status(statuses: &[board_core::Status], name: &str) -> Res<board_core::StatusId> {
        Ok(statuses
            .iter()
            .find(|s| s.name.as_str() == name)
            .ok_or("status")?
            .id)
    }

    /// Hosted replies, replays, conflicts and reads name no item outside the
    /// caller's current grants, and recover only waits of the task's board.
    #[test]
    #[rustfmt::skip]
    fn hosted_results_follow_current_grants() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor, reader) = (agent(&store, "r1-owner", 141).await?, agent(&store, "r1-editor", 142).await?, agent(&store, "r1-reader", 143).await?);
            let (oid, eid, rid) = (id(&owner)?, id(&editor)?, id(&reader)?);
            let (a, b, c, elsewhere) = (board(&store, &owner, "r1-a").await?, board(&store, &owner, "r1-b").await?, board(&store, &owner, "r1-c").await?, board(&store, &owner, "r1-e").await?);
            for (board, agent) in [(a, eid), (b, eid), (c, eid), (b, rid)] {
                store.add_member(&owner, board, AgentLookup::Id(agent), None).await?;
            }
            let (d1, d2, d3, loose) = (task(&store, &editor, a, "d1").await?, task(&store, &editor, a, "d2").await?, task(&store, &editor, a, "d3").await?, task(&store, &editor, a, "x").await?);
            let (canon, middle, far) = (task(&store, &owner, c, "k").await?, task(&store, &owner, a, "y").await?, task(&store, &owner, c, "z").await?);
            let asked = input::<SetWaiting>(json!({ "agent": eid, "question": "q", "questions": [{ "id": "go", "header": "Go", "question": "Go?" }] }))?;
            for (dup, of) in [(d1, canon), (d2, canon), (d3, canon), (middle, far)] {
                store.mark_duplicate(&owner, dup, of, mark()).await?;
                if [d1, d3].contains(&dup) {
                    store.set_waiting(&owner, dup, asked.clone(), NONE).await?;
                    store.clear_waiting(&editor, dup, None, NONE).await?;
                }
            }
            let keyed_task = |board, title: &str| input::<board_core::input::NewItem>(json!({ "board": board, "kind": "task", "title": title, "key": "r1-key", "creator_level": "none" }));
            let held = store.create_item(&owner, keyed_task(b, "held")?, Some(board_core::Fingerprint::from_bytes([7; 32]))).await?.value.item.id;
            store.move_item_board(&owner, held, c, None, None, None, NONE, u64::MAX).await?;
            let mover = store.create_item(&editor, keyed_task(a, "mover")?, Some(board_core::Fingerprint::from_bytes([8; 32]))).await?.value.item.id;
            let (parent, waited) = (task(&store, &owner, a, "parent").await?, task(&store, &owner, a, "waited").await?);
            let child = store.create_item(&editor, input(json!({ "board": a, "kind": "task", "title": "child", "parent": parent, "creator_level": "none" }))?, None).await?.value.item.id;
            store.set_waiting(&owner, waited, input(json!({ "agent": eid, "question": "q" }))?, NONE).await?;
            store.clear_waiting(&editor, waited, None, NONE).await?;
            let waited_ref = ItemRef::Id(waited);
            let read = |member| store.get_wait_for_member(&waited_ref, None, member);
            let wait_id = read(eid).await?.wait.ok_or("source wait")?.wait_id;
            store.move_item_board(&owner, waited, b, None, None, None, NONE, u64::MAX).await?;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            let backlog = status(&store.list_statuses(a, board_core::ItemKind::Task).await?.value, "Backlog")?;
            let to_backlog = || input::<board_core::input::MoveTo>(json!({ "status": backlog }));
            store.set_admin_grants_only(true);
            let reopen = keyed(&editor, "r1-reopen", "move_item", 1)?;
            let moved = run(eid, "move_item", at(d1), store.move_item(&reopen, d1, to_backlog()?, None, NONE)).await?;
            assert_eq!(moved.value.cleared_relation.map(|r| r.canonical.id), Some(canon));
            // A wait that ended on the task's own board, while it duplicated a
            // task of another board, comes back and takes a late answer.
            run(eid, "reactivate_wait", at(d1), store.reactivate_wait(&editor, d1, None, NONE)).await?;
            run(eid, "move_item", at(d3), store.move_item(&editor, d3, to_backlog()?, None, NONE)).await?;
            let wait = store.get_wait_for_member(&ItemRef::Id(d3), None, eid).await?.wait.ok_or("wait")?.wait_id;
            let answer = input::<AnswerWait>(json!({ "wait": wait, "answers": [{ "question_id": "go", "freeform": "yes" }] }))?;
            run(eid, "answer_wait", at(d3), store.answer_wait(&editor, d3, answer, NONE)).await?;
            let (ask, wait) = (keyed(&editor, "r1-wait", "set_waiting", 2)?, || input::<SetWaiting>(json!({ "agent": oid, "question": "why?" })));
            assert!(run(eid, "set_waiting", at(d2), store.set_waiting(&ask, d2, wait()?, NONE)).await?.value.duplicate_of.is_some());
            let child_wait = keyed(&editor, "r1-child-wait", "set_waiting", 4)?;
            let card = run(eid, "set_waiting", at(child), store.set_waiting(&child_wait, child, wait()?, NONE)).await?.value;
            assert_eq!(card.parent_id.map(ItemId::from), Some(parent));
            let detach = keyed(&editor, "r1-detach", "move_item_board", 3)?;
            let detached = run(eid, "move_item_board", to(child, b), store.move_item_board(&detach, child, b, None, None, None, NONE, u64::MAX)).await?;
            assert_eq!(detached.value.cleared.parent.map(|p| p.id), Some(parent));
            for item in [canon, parent] {
                run(oid, "move_item_board", to(item, elsewhere), store.move_item_board(&owner, item, elsewhere, None, None, None, NONE, u64::MAX)).await?;
            }
            // Custom fields named like card fields keep their values.
            let fields = json!({ "id": canon.to_string(), "status_id": "open" });
            let (create, new) = (keyed(&editor, "r1-fields", "create_item", 7)?, || input::<board_core::input::NewItem>(json!({ "board": a, "kind": "task", "title": "f", "fields": fields, "creator_level": "none" })));
            for _ in 0..2 {
                let made = run(eid, "create_item", Target::Board(BoardRef::Id(a)), store.create_item(&create, new()?, None)).await?;
                assert_eq!(serde_json::to_value(&made.value.item.fields)?, fields);
            }
            let again = run(eid, "move_item", at(d1), store.move_item(&reopen, d1, to_backlog()?, None, NONE)).await?;
            assert!(again.replayed && again.value.cleared_relation.is_none(), "{again:?}");
            assert_eq!(run(eid, "set_waiting", at(d2), store.set_waiting(&ask, d2, wait()?, NONE)).await?.value.duplicate_of, None);
            let replayed = run(eid, "move_item_board", to(child, b), store.move_item_board(&detach, child, b, None, None, None, NONE, u64::MAX)).await?;
            assert!(replayed.replayed && replayed.value.cleared.parent.is_none(), "{replayed:?}");
            let card = run(eid, "set_waiting", at(child), store.set_waiting(&child_wait, child, wait()?, NONE)).await?.value;
            assert_eq!(card.parent_id, None);
            // A wait that ended on board A is not read or brought back by a
            // member of board B only.
            assert!(read(eid).await?.wait.is_none() && read(rid).await?.wait.is_none());
            assert_eq!(store.get_wait(waited).await?.wait.ok_or("local wait")?.wait_id, wait_id);
            let refused = run(rid, "reactivate_wait", at(waited), store.reactivate_wait(&reader, waited, None, NONE)).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::WaitCleared))), "{refused:?}");
            // A wait that ended on board A is not answered or brought back on
            // board B, also by a member of both boards.
            let answer = input::<AnswerWait>(json!({ "wait": wait_id, "answers": [] }))?;
            let late = run(eid, "answer_wait", at(waited), store.answer_wait(&editor, waited, answer, NONE)).await.map(drop);
            let back = run(eid, "reactivate_wait", at(waited), store.reactivate_wait(&editor, waited, None, NONE)).await.map(drop);
            assert!([&late, &back].iter().all(|r| matches!(r, Err(StoreError::Conflict(ConflictReason::WaitCleared)))), "{late:?} {back:?}");
            let restored = store.reactivate_wait(&local, waited, Some(wait_id), NONE).await;
            assert!(matches!(restored, Err(StoreError::Conflict(ConflictReason::WaitCleared))));
            // An agent's parent is an agent, not an item.
            let new = input(json!({ "name": "r1-delegate", "kind": "agent", "parent": oid }))?;
            let delegate = store.register_agent(&local, new, board_core::TokenDigest::new([144; 32])).await?.value.id;
            let enroll = keyed(&owner, "r1-enroll", "add_member", 6)?;
            for _ in 0..2 {
                let added = run(oid, "add_member", Target::AdminBoard(BoardRef::Id(a)), store.add_member(&enroll, a, AgentLookup::Id(delegate), None)).await?;
                assert_eq!(added.value.parent.map(|p| p.id), Some(oid));
            }
            store.remove_member(&local, c, AgentLookup::Id(eid), false).await?;
            let crossed = run(eid, "move_item_board", to(d2, b), store.move_item_board(&editor, d2, b, None, None, None, NONE, u64::MAX)).await?;
            assert_eq!(crossed.value.item.duplicate_of, None);
            let chained = run(eid, "mark_duplicate", pair(loose, middle), store.mark_duplicate(&editor, loose, middle, mark())).await;
            assert!(missing(&chained, "item"), "{chained:?}");
            let taken = run(eid, "move_item_board", to(mover, b), store.move_item_board(&editor, mover, b, None, None, None, NONE, u64::MAX)).await;
            assert!(missing(&taken, "item"), "{taken:?}");
            run(oid, "add_comment", at(d2), store.add_comment(&owner, d2, body("see @r1-editor")?, CommentKind::Comment, None, NONE)).await?;
            let mentions = store.mentions_of_for_member(eid, PageRequest::first(), eid).await?.items;
            assert!(matches!(&mentions[..], [mention] if mention.item.id == d2 && mention.item.duplicate_of.is_none()), "{mentions:?}");
            store.set_admin_grants_only(false);
            assert!(store.get_item(d2).await?.value.card.duplicate_of.is_some());
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// The expiry sweep commits past a failed marker and skips a card that
    /// is not the card of its row, and a direct keyed lookup refuses a
    /// stored answer whose text a new wait refuses.
    #[test]
    #[rustfmt::skip]
    fn local_expiry_and_answer_lookup() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, temp, (a, b), tasks) = rt.block_on(async {
            let owner = agent(&store, "r1-local", 151).await?;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            let new = input(json!({ "name": "r1-temp", "kind": "agent", "ttl_secs": 60 }))?;
            let temp = store.register_agent(&local, new, board_core::TokenDigest::new([152; 32])).await?.value.id;
            let (a, b) = (board(&store, &owner, "r1-la").await?, board(&store, &owner, "r1-lb").await?);
            store.add_member(&owner, a, AgentLookup::Id(temp), None).await?;
            let tasks = [task(&store, &owner, a, "t").await?, task(&store, &owner, a, "fault-marker").await?, task(&store, &owner, a, "moved-card").await?];
            for t in tasks {
                store.set_owner(&owner, t, input(json!({ "owner": temp }))?, NONE).await?;
                store.set_waiting(&owner, t, input(json!({ "agent": temp, "question": "there?" }))?, NONE).await?;
            }
            Ok::<_, Box<dyn Error>>((owner, temp, (a, b), tasks))
        })?;
        // A card that reads, but names another board than its row.
        let sql = format!("UPDATE {schema}.items SET card=replace(card,$1,$2) WHERE id=$3");
        admin.execute(&sql, &[&a.to_string(), &b.to_string(), &tasks[2].to_string()])?;
        admin.batch_execute(&format!("CREATE FUNCTION {schema}.fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
            IF NEW.data LIKE '%fault-marker%' AND NEW.data LIKE '%\"target_expired\":true%' THEN RAISE EXCEPTION 'fault'; END IF; \
            RETURN NEW; END $$; CREATE TRIGGER fault BEFORE INSERT ON {schema}.events FOR EACH ROW EXECUTE FUNCTION {schema}.fault()"))?;
        let (ctx, key) = rt.block_on(async {
            let past_expiry = WriteCtx { actor: board_core::ActorRef::LocalAdmin, now: board_core::Timestamp(owner.now.0 + 120_000), ..owner.clone() };
            let swept = store.expire_agents(&past_expiry, 10).await?;
            assert_eq!(swept.value, [temp]);
            let marked = swept.events.iter().filter(|e| matches!(&e.body, board_core::EventBody::ItemUpdated { changes: Some(c), .. } if matches!(&c[..], [board_core::ItemChange::WaitingOn { target_expired: true, .. }])));
            assert_eq!(marked.map(|e| e.item).collect::<Vec<_>>(), [Some(tasks[0])]);
            for t in tasks {
                let card = store.get_item(t).await?.value.card;
                assert!(card.owner.is_none() && card.waiting_on.as_ref().map(|w| w.id) == Some(temp), "{card:?}");
            }
            assert_eq!(store.get_agent(&AgentLookup::Id(temp)).await?.state, board_core::AgentState::Disabled);
            let (asker, replier, of) = (agent(&store, "r1-asker", 153).await?, agent(&store, "r1-replier", 154).await?, task(&store, &owner, a, "of").await?);
            for who in [&asker, &replier] {
                store.join_board(who, a).await?;
            }
            let wait = input::<SetWaiting>(json!({ "agent": id(&replier)?, "question": "q", "questions": [{ "id": "go", "header": "Go", "question": "Go?" }] }))?;
            let wait_id = store.set_waiting(&asker, of, wait, NONE).await?.value.wait_id;
            let answer = input::<AnswerWait>(json!({ "wait": wait_id, "answers": [{ "question_id": "go", "freeform": "r1-answer-text" }] }))?;
            let ctx = keyed(&replier, "r1-answer", "answer_wait", 5)?;
            store.answer_wait(&ctx, of, answer, NONE).await?;
            Ok::<_, Box<dyn Error>>((ctx, "r1-answer"))
        })?;
        let token = format!("bat_{}", "a".repeat(52));
        admin.execute(&format!("UPDATE {schema}.idempotency SET result=replace(result,'r1-answer-text',$1) WHERE key=$2"), &[&token, &key])?;
        let idem = ctx.idempotency.clone().ok_or("key")?;
        let found = rt.block_on(store.lookup_idempotency(id(&ctx)?, &idem.key, "answer_wait", &idem.fingerprint, ctx.now));
        assert!(matches!(&found, Err(StoreError::Invalid(text)) if text.contains("stored wait text")), "{found:?}");
        Ok(())
    }

    /// A member of one board sees, counts and filters by no dependency on
    /// another board. A hosted reopen names no dependency transfer outside
    /// the caller's grants, in its reply and its replay, and a keyed mark
    /// whose scope names the duplicate only replays while the caller holds
    /// the canonical's current board.
    #[test]
    #[rustfmt::skip]
    fn hosted_duplicate_transfers_and_replays() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, editor) = (agent(&store, "t2-owner", 161).await?, agent(&store, "t2-editor", 162).await?);
            let eid = id(&editor)?;
            let (a, c, d, e) = (board(&store, &owner, "t2-a").await?, board(&store, &owner, "t2-c").await?, board(&store, &owner, "t2-d").await?, board(&store, &owner, "t2-e").await?);
            for board in [a, c] {
                store.add_member(&owner, board, AgentLookup::Id(eid), None).await?;
            }
            let (dup, canon, other, dependent) = (task(&store, &owner, a, "dup").await?, task(&store, &owner, c, "canon").await?, task(&store, &owner, a, "other").await?, task(&store, &owner, d, "dependent").await?);
            store.update_item(&owner, dependent, input(json!({ "add_dependencies": [dup] }))?, NONE).await?;
            let marked = store.mark_duplicate(&owner, dup, canon, MarkDuplicate { repoint_deps: true, ..mark() }).await?.value;
            assert_eq!(marked.repointed.iter().map(|r| r.id).collect::<Vec<_>>(), [dependent]);
            let (seen, hidden) = (task(&store, &owner, a, "seen").await?, task(&store, &owner, d, "hidden").await?);
            store.update_item(&owner, seen, input(json!({ "add_dependencies": [hidden] }))?, NONE).await?;
            let detail = store.get_item_for_member(&ItemRef::Id(seen), eid).await?.value;
            assert!(detail.dependencies.is_empty() && detail.card.dep_count.is_none(), "{detail:?}");
            assert_eq!(store.get_item_for_member(&ItemRef::Id(seen), id(&owner)?).await?.value.card.open_deps, Some(1));
            for (blocked, shown) in [(true, false), (false, true)] {
                let query = input(json!({ "board": a, "kind": "task", "blocked": blocked }))?;
                let page = store.list_items_for_member(query, board_store::ItemListRefs::default(), PageRequest { limit: 100, after: None }, eid).await?;
                let found: Vec<_> = page.items.iter().filter(|i| i.id == seen).collect();
                assert!(found.len() == usize::from(shown) && found.iter().all(|i| i.dep_count.is_none()), "{found:?}");
            }
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            let backlog = status(&store.list_statuses(a, board_core::ItemKind::Task).await?.value, "Backlog")?;
            let to_backlog = || input::<board_core::input::MoveTo>(json!({ "status": backlog }));
            store.set_admin_grants_only(true);
            let reopen = keyed(&editor, "t2-reopen", "move_item", 1)?;
            for _ in 0..2 {
                let moved = run(eid, "move_item", at(dup), store.move_item(&reopen, dup, to_backlog()?, None, NONE)).await?;
                let cleared = moved.value.cleared_relation.ok_or("cleared relation")?;
                assert!(cleared.canonical.id == canon && cleared.repointed.is_empty(), "{cleared:?}");
            }
            let narrow = keyed(&editor, "t2-mark", "mark_duplicate", 2)?;
            run(eid, "mark_duplicate", at(other), store.mark_duplicate(&narrow, other, canon, mark())).await?;
            assert!(run(eid, "mark_duplicate", at(other), store.mark_duplicate(&narrow, other, canon, mark())).await?.replayed);
            store.move_item_board(&local, canon, e, None, None, None, NONE, u64::MAX).await?;
            let replay = run(eid, "mark_duplicate", at(other), store.mark_duplicate(&narrow, other, canon, mark())).await;
            assert!(missing(&replay, "item"), "{replay:?}");
            store.set_admin_grants_only(false);
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// A board move takes the attachment bytes of the task from the source
    /// counter to the target counter, with its attachments, at the exact
    /// quota; a refusal at the quota keeps the counters, the numbering, the
    /// aliases and the event head.
    #[test]
    #[rustfmt::skip]
    fn board_moves_carry_attachments() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, (a, b), [moving, sibling, held]) = rt.block_on(async {
            let owner = agent(&store, "t8-owner", 171).await?;
            let (a, b) = (board(&store, &owner, "t8-a").await?, board(&store, &owner, "t8-b").await?);
            let tasks = [task(&store, &owner, a, "moving").await?, task(&store, &owner, a, "sibling").await?, task(&store, &owner, b, "held").await?];
            Ok::<_, Box<dyn Error>>((owner, (a, b), tasks))
        })?;
        let mut seed = |item: ItemId, board: BoardId, size: i64| -> Res<String> {
            let (id, sha) = (board_core::AttachmentId::new().to_string(), format!("{size:064x}"));
            admin.batch_execute(&format!("INSERT INTO {schema}.blob_states(key,generation) VALUES('sha256/{sha}',1)"))?;
            admin.execute(&format!("INSERT INTO {schema}.attachments(id,board_id,item_id,blob_key,name,size,content_type,sha256,uploader,uploader_name,created_at) \
                SELECT $1,$2,$3,'sha256/{sha}','f',$4,'text/plain','{sha}',created_by,created_by_name,0 FROM {schema}.items WHERE id=$3"), &[&id, &board.to_string(), &item.to_string(), &size])?;
            admin.execute(&format!("UPDATE {schema}.boards SET attachment_bytes=attachment_bytes+$2 WHERE id=$1"), &[&board.to_string(), &size])?;
            Ok(id)
        };
        let (blob, context) = (seed(moving, a, 7)?, seed(sibling, a, 3)?);
        seed(held, b, 5)?;
        let mut state = || -> Res<(i64, i64, String, String, i64, i64)> {
            let row = admin.query_one(&format!("SELECT (SELECT attachment_bytes FROM {schema}.boards WHERE id=$1),\
                (SELECT attachment_bytes FROM {schema}.boards WHERE id=$2),(SELECT board_id FROM {schema}.attachments WHERE id=$3),\
                (SELECT board_id FROM {schema}.attachments WHERE id=$4),(SELECT next_number FROM {schema}.boards WHERE id=$2),\
                (SELECT count(*) FROM {schema}.item_aliases)"), &[&a.to_string(), &b.to_string(), &blob, &context])?;
            Ok((row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5)))
        };
        let before = state()?;
        assert_eq!((before.0, before.1, &before.2, &before.3), (10, 5, &a.to_string(), &a.to_string()));
        let head = rt.block_on(async {
            let head = store.head().await?;
            let refused = store.move_item_board(&owner, moving, b, None, None, None, NONE, 11).await;
            assert!(matches!(refused, Err(StoreError::Conflict(ConflictReason::QuotaExceeded { used: 5, limit: 11 }))), "{refused:?}");
            assert_eq!(store.head().await?, head);
            Ok::<_, Box<dyn Error>>(head)
        })?;
        assert_eq!(state()?, before);
        rt.block_on(async {
            store.move_item_board(&owner, moving, b, None, None, None, NONE, 12).await?;
            assert_ne!(store.head().await?, head);
            Ok::<_, Box<dyn Error>>(())
        })?;
        assert_eq!(state()?, (3, 12, b.to_string(), a.to_string(), before.4 + 1, 1));
        Ok(())
    }

    /// Runs the shared wait-context attachment move assertions against
    /// PostgreSQL with SQL-seeded attachments, verifying attachment rows
    /// stay intact on refusal and track the moved task on success.
    #[test]
    #[rustfmt::skip]
    fn move_blocked_by_wait_context_sibling_attachment() -> TestResult {
        type AttRows = Vec<(String, String, String)>;
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, waiter, (src, tgt), [task_own, task_cleared, sibling_id]) = rt.block_on(async {
            let owner = agent(&store, "tc-owner", 191).await?;
            let waiter = id(&agent(&store, "tc-waiter", 192).await?)?;
            let (src, tgt) = (board(&store, &owner, "tc-src").await?, board(&store, &owner, "tc-tgt").await?);
            let tasks = [
                task(&store, &owner, src, "mover").await?,
                task(&store, &owner, src, "mover2").await?,
                task(&store, &owner, src, "sibling").await?,
            ];
            Ok::<_, Box<dyn Error>>((owner, waiter, (src, tgt), tasks))
        })?;
        let sib_att = board_core::AttachmentId::new();
        let own_att = board_core::AttachmentId::new();
        let sha = "0".repeat(64);
        admin.batch_execute(&format!(
            "INSERT INTO {schema}.blob_states(key,generation) VALUES('sha256/{sha}',1)"
        ))?;
        let insert_att = format!(
            "INSERT INTO {schema}.attachments(id,board_id,item_id,blob_key,name,\
             size,content_type,sha256,uploader,uploader_name,created_at) \
             SELECT $1,$2,$3,'sha256/{sha}','f',1,'text/plain','{sha}',\
             created_by,created_by_name,0 FROM {schema}.items WHERE id=$3"
        );
        admin.execute(&insert_att, &[&sib_att.to_string(), &src.to_string(), &sibling_id.to_string()])?;
        admin.execute(&insert_att, &[&own_att.to_string(), &src.to_string(), &task_own.to_string()])?;
        admin.execute(
            &format!("UPDATE {schema}.boards SET attachment_bytes=attachment_bytes+2 WHERE id=$1"),
            &[&src.to_string()],
        )?;
        let snapshot_atts = |admin: &mut postgres::Client| -> Result<AttRows, Box<dyn Error>> {
            Ok(admin
                .query(&format!("SELECT id,board_id,item_id FROM {schema}.attachments ORDER BY id"), &[])?
                .into_iter()
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .collect())
        };
        let atts_before = snapshot_atts(&mut admin)?;
        let fixture = board_store::conformance::WaitContextMoveFixture {
            waiter,
            source: src,
            target: tgt,
            task_own,
            task_cleared,
            sibling_attachment: sib_att,
            own_attachment: own_att,
        };
        rt.block_on(board_store::conformance::assert_wait_context_sibling_refusal(
            store.as_ref(),
            &owner,
            &fixture,
        ))?;
        assert_eq!(snapshot_atts(&mut admin)?, atts_before, "attachments unchanged on refusal");
        rt.block_on(board_store::conformance::assert_wait_context_attachment_positives(
            store.as_ref(),
            &owner,
            &fixture,
        ))?;
        let board_of = |admin: &mut postgres::Client, att: board_core::AttachmentId| -> Result<String, Box<dyn Error>> {
            Ok(admin.query_one(&format!("SELECT board_id FROM {schema}.attachments WHERE id=$1"), &[&att.to_string()])?.get(0))
        };
        assert_eq!(board_of(&mut admin, own_att)?, tgt.to_string(), "own attachment moved to target");
        assert_eq!(board_of(&mut admin, sib_att)?, src.to_string(), "sibling attachment stayed on source");
        Ok(())
    }

    /// Runs the shared orphaned Duplicate-role move assertions against
    /// PostgreSQL after SQL-simulating canonical deletion.
    #[test]
    #[rustfmt::skip]
    fn move_duplicate_status_no_relation_maps_to_done() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, tgt, [task_id, explicit_id]) = rt.block_on(async {
            let owner = agent(&store, "td-owner", 193).await?;
            let src = board(&store, &owner, "td-src").await?;
            let tgt = board(&store, &owner, "td-tgt").await?;
            let t = task(&store, &owner, src, "td-task").await?;
            let e = task(&store, &owner, src, "td-explicit").await?;
            let c = task(&store, &owner, src, "td-canon").await?;
            store.mark_duplicate(&owner, t, c, mark()).await?;
            store.mark_duplicate(&owner, e, c, mark()).await?;
            Ok::<_, Box<dyn Error>>((owner, tgt, [t, e]))
        })?;
        // Simulate deletion of the canonical: remove the relation rows and
        // strip duplicate_of from the JSON blobs.
        for tid in [task_id, explicit_id] {
            admin.execute(
                &format!("DELETE FROM {schema}.item_relations \
                    WHERE kind='duplicates' AND a=$1"),
                &[&tid.to_string()],
            )?;
            admin.execute(
                &format!("UPDATE {schema}.items \
                    SET data=(data::jsonb-'duplicate_of')::text WHERE id=$1"),
                &[&tid.to_string()],
            )?;
        }
        rt.block_on(board_store::conformance::assert_orphaned_duplicate_move_contract(
            store.as_ref(),
            &owner,
            tgt,
            task_id,
            explicit_id,
        ))?;
        Ok(())
    }

    /// A refused status delete or category change leaves the statuses, the
    /// items and the event head as they were.
    #[test]
    #[rustfmt::skip]
    fn refused_status_writes_keep_items() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let owner = agent(&store, "t9-owner", 181).await?;
            let a = board(&store, &owner, "t9-a").await?;
            let (one, two) = (task(&store, &owner, a, "one").await?, task(&store, &owner, a, "two").await?);
            store.mark_duplicate(&owner, two, one, mark()).await?;
            let before = store.list_statuses(a, board_core::ItemKind::Task).await?.value;
            let backlog = status(&before, "Backlog")?;
            let role = before.iter().find(|s| s.role == Some(board_core::StatusRole::Duplicate)).ok_or("role")?.id;
            let head = store.head().await?;
            let empty = store.delete_status(&owner, backlog, None).await;
            assert!(matches!(empty, Err(StoreError::Conflict(ConflictReason::NotEmpty { count: 1 }))), "{empty:?}");
            let marked = store.delete_status(&owner, backlog, Some(role)).await;
            assert!(matches!(marked, Err(StoreError::Conflict(ConflictReason::MarkDuplicateRequired { .. }))), "{marked:?}");
            let reopened = store.update_status(&owner, role, input(json!({ "category": "backlog" }))?).await;
            assert!(matches!(reopened, Err(StoreError::Conflict(ConflictReason::DuplicateStatus))), "{reopened:?}");
            assert_eq!(store.head().await?, head);
            assert_eq!(store.list_statuses(a, board_core::ItemKind::Task).await?.value, before);
            assert_eq!((store.get_item(one).await?.value.card.status_id, store.get_item(two).await?.value.card.status_id), (backlog, role));
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// A label delete and a status category change write the changed items
    /// in set-based statements: the other child rows of the items keep their
    /// row versions, and the versions and events are exact and in order.
    #[test]
    #[rustfmt::skip]
    fn label_and_status_writes_keep_child_rows() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, (ids, dup), (labels, shipped, canon, dependent)) = rt.block_on(async {
            let (owner, watcher) = (agent(&store, "t3-owner", 191).await?, agent(&store, "t3-watcher", 192).await?);
            let a = board(&store, &owner, "t3-a").await?;
            store.join_board(&watcher, a).await?;
            let mut labels = Vec::new();
            for name in ["gone", "kept"] {
                labels.push(store.create_label(&owner, a, input(json!({ "name": name }))?).await?.value.id);
            }
            let shipped = input(json!({ "name": "Shipped", "category": "done" }))?;
            let shipped = store.create_status(&owner, a, board_core::ItemKind::Task, shipped, None).await?.value.id;
            let mut ids = Vec::new();
            for title in ["x", "y", "z"] {
                let new = json!({ "board": a, "kind": "task", "title": title, "creator_level": "none", "status": shipped, "labels": ["gone", "kept"], "subscribers": [id(&watcher)?] });
                ids.push(store.create_item(&owner, input(new)?, None).await?.value.item.id);
            }
            let (dup, canon, dependent) = (ids[0], task(&store, &owner, a, "canon").await?, task(&store, &owner, a, "dependent").await?);
            store.mark_duplicate(&owner, dup, canon, mark()).await?;
            store.move_item(&owner, dup, input(json!({ "status": shipped }))?, None, NONE).await?;
            store.update_item(&owner, dependent, input(json!({ "add_dependencies": [ids[1]] }))?, NONE).await?;
            ids.sort_by_key(ToString::to_string);
            Ok::<_, Box<dyn Error>>((owner, (ids, dup), (labels, shipped, canon, dependent)))
        })?;
        let mut rows = || -> Res<Vec<Vec<String>>> { ids.iter().map(|i| super::rerank::child_rows(&mut admin, &schema, &i.to_string())).collect() };
        let versions = || async { let mut v = Vec::new(); for i in &ids { v.push(store.get_item(*i).await?.value.card.version); } Ok::<_, StoreError>(v) };
        let (before, first) = (rows()?, rt.block_on(versions())?);
        let deleted = rt.block_on(store.delete_label(&owner, labels[0]))?.events;
        let items: Vec<_> = deleted.iter().filter_map(|e| Some((e.body.kind(), e.item?))).collect();
        assert_eq!(items, ids.iter().map(|i| (EventKind::ItemUpdated, *i)).collect::<Vec<_>>());
        let after = rows()?;
        for (old, new) in before.iter().zip(&after) {
            assert!(new.len() + 1 == old.len() && new.iter().all(|r| old.contains(r)), "{old:?} {new:?}");
        }
        let second = rt.block_on(versions())?;
        assert_eq!(second, first.iter().map(|v| v + 1).collect::<Vec<_>>());
        for i in &ids {
            assert_eq!(rt.block_on(store.get_item(*i))?.value.card.labels, [labels[1]]);
        }
        let events = rt.block_on(store.update_status(&owner, shipped, input(json!({ "category": "active" }))?))?.events;
        let mut expected = Vec::new();
        for i in &ids {
            if *i == dup {
                expected.push((EventKind::RelationsChanged, canon));
            }
            expected.push((EventKind::ItemUpdated, *i));
        }
        expected.extend(ids.iter().filter(|i| **i != dup).map(|i| (EventKind::ItemUpdated, *i)));
        expected.push((EventKind::ItemUpdated, dependent));
        let seen: Vec<_> = events.iter().filter_map(|e| Some((e.body.kind(), e.item?))).collect();
        assert_eq!(seen, expected);
        assert_eq!(rows()?, after);
        assert_eq!(rt.block_on(versions())?, second.iter().map(|v| v + 1).collect::<Vec<_>>());
        let (dup_card, dependent) = (rt.block_on(store.get_item(dup))?.value.card, rt.block_on(store.get_item(dependent))?.value.card);
        assert!(dup_card.duplicate_of.is_none() && dup_card.completed_at.is_none() && dependent.open_deps == Some(1), "{dup_card:?} {dependent:?}");
        Ok(())
    }

    /// A member's list and board view count, for every card, the
    /// dependencies on the member's boards only.
    #[test]
    #[rustfmt::skip]
    fn member_cards_count_visible_dependencies() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let (owner, reader) = (agent(&store, "t4-owner", 211).await?, agent(&store, "t4-reader", 212).await?);
            let rid = id(&reader)?;
            let (a, h) = (board(&store, &owner, "t4-a").await?, board(&store, &owner, "t4-h").await?);
            store.add_member(&owner, a, AgentLookup::Id(rid), None).await?;
            let statuses = store.list_statuses(a, board_core::ItemKind::Task).await?.value;
            let done = statuses.iter().find(|s| s.category == board_core::StatusCategory::Done).ok_or("done")?.id;
            let (open, closed) = (task(&store, &owner, a, "open").await?, task(&store, &owner, a, "closed").await?);
            store.move_item(&owner, closed, input(json!({ "status": done }))?, None, NONE).await?;
            let (h1, h2) = (task(&store, &owner, h, "h1").await?, task(&store, &owner, h, "h2").await?);
            let mut expected = Vec::new();
            for (title, deps, counts) in [("t1", vec![open, h1], Some((1, 1))), ("t2", vec![closed], Some((1, 0))), ("t3", vec![h2], None)] {
                let new = json!({ "board": a, "kind": "task", "title": title, "creator_level": "none", "dependencies": deps });
                expected.push((store.create_item(&owner, input(new)?, None).await?.value.item.id, counts));
            }
            let query = input::<board_core::input::ItemQuery>(json!({ "board": a, "kind": "task" }))?;
            let listed = store.list_items_for_member(query, board_store::ItemListRefs::default(), PageRequest { limit: 100, after: None }, rid).await?.items;
            let view = store.get_board_view_for_member(a, board_core::ItemKind::Task, 50, rid).await?;
            let viewed: Vec<_> = view.columns.into_iter().flat_map(|c| c.items).collect();
            for cards in [listed, viewed] {
                for (item, counts) in &expected {
                    let card = cards.iter().find(|c| c.id == *item).ok_or("card")?;
                    assert_eq!(card.dep_count.zip(card.open_deps), *counts, "{card:?}");
                }
            }
            Ok::<_, Box<dyn Error>>(())
        })
    }

    /// Bulk item writes go in chunks of 256 items: a label delete, a status
    /// category change that recounts the dependents of its tasks, and a
    /// status delete with items each cross two chunks, with exact versions,
    /// events in order and the other child rows kept. A hosted caller's
    /// capacity refusal names no count.
    #[test]
    #[rustfmt::skip]
    fn bulk_writes_cross_chunks() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        let (mut admin, schema, rt) = (workspace.admin()?, workspace.schema.clone(), runtime()?);
        let (owner, made, (blockers, stage, shelf, backlog, label), links) = rt.block_on(async {
            let (owner, watcher, editor) = (agent(&store, "t5-owner", 221).await?, agent(&store, "t5-watcher", 222).await?, agent(&store, "t5-editor", 223).await?);
            let a = board(&store, &owner, "t5-a").await?;
            for who in [&watcher, &editor] {
                store.join_board(who, a).await?;
            }
            let label = store.create_label(&owner, a, input(json!({ "name": "bulk" }))?).await?.value.id;
            let mut ids = Vec::new();
            for (name, category) in [("Stage", "active"), ("Shelf", "backlog")] {
                ids.push(store.create_status(&owner, a, board_core::ItemKind::Task, input(json!({ "name": name, "category": category }))?, None).await?.value.id);
            }
            let backlog = status(&store.list_statuses(a, board_core::ItemKind::Task).await?.value, "Backlog")?;
            let mut links = Vec::new();
            for (kind, status) in [("project", None), ("task", Some(ids[1]))] {
                let new = json!({ "board": a, "kind": kind, "title": kind, "creator_level": "none", "status": status, "subscribers": [id(&watcher)?] });
                links.push(store.create_item(&owner, input(new)?, None).await?.value.item.id);
            }
            let mut blockers = Vec::new();
            for (title, link) in [("x", "project"), ("y", "parent")] {
                let new = json!({ "board": a, "kind": "task", "title": title, "creator_level": "none", "status": ids[0], (link): links[usize::from(link == "parent")] });
                blockers.push(store.create_item(&owner, input(new)?, None).await?.value.item.id);
            }
            let mut made = Vec::new();
            for n in 0..300 {
                let new = json!({ "board": a, "kind": "task", "title": format!("t{n}"), "creator_level": "none", "labels": ["bulk"],
                    "subscribers": [id(&watcher)?], "dependencies": [blockers[usize::from(n >= 256)]] });
                made.push(store.create_item(&owner, input(new)?, None).await?.value.item.id);
            }
            store.set_admin_grants_only(true);
            let new = json!({ "board": a, "kind": "task", "title": "over", "creator_level": "none", "dependencies": [blockers[0]] });
            let refused = run(id(&editor)?, "create_item", Target::Board(BoardRef::Id(a)), store.create_item(&editor, input(new.clone())?, None)).await;
            assert!(matches!(&refused, Err(StoreError::Invalid(text)) if !text.contains("256")), "{refused:?}");
            store.set_admin_grants_only(false);
            let refused = store.create_item(&owner, input(new)?, None).await;
            assert!(matches!(&refused, Err(StoreError::Invalid(text)) if text.contains("256")), "{refused:?}");
            Ok::<_, Box<dyn Error>>((owner, made, (blockers, ids[0], ids[1], backlog, label), links))
        })?;
        let mut sorted = made.clone();
        sorted.sort_by_key(ToString::to_string);
        let ends = [made[0], made[299]];
        let mut rows = || -> Res<Vec<Vec<String>>> { ends.iter().chain(&links).map(|i| super::rerank::child_rows(&mut admin, &schema, &i.to_string())).collect() };
        let versions = || async { let mut v = Vec::new(); for i in ends { v.push(store.get_item(i).await?.value.card.version); } Ok::<_, StoreError>(v) };
        let items = |events: &[Arc<Event>], kind| events.iter().filter(|e| e.body.kind() == kind).filter_map(|e| e.item).collect::<Vec<_>>();
        let before = (rows()?, rt.block_on(versions())?);
        let deleted = rt.block_on(store.delete_label(&owner, label))?.events;
        assert_eq!(items(&deleted, EventKind::ItemUpdated), sorted);
        let mut kept: Vec<Vec<String>> = before.0[..2].iter().map(|r| r.iter().filter(|x| x.starts_with("sub:")).cloned().collect()).collect();
        kept.extend(before.0[2..].iter().cloned());
        assert_eq!(rows()?, kept);
        assert_eq!(rt.block_on(versions())?, before.1.iter().map(|v| v + 1).collect::<Vec<_>>());
        let closed = rt.block_on(store.update_status(&owner, stage, input(json!({ "category": "done" }))?))?.events;
        let mut order = blockers.clone();
        order.sort_by_key(ToString::to_string);
        assert_eq!(items(&closed, EventKind::ItemUpdated), [order.clone(), order, sorted].concat());
        assert_eq!(rows()?, kept);
        assert_eq!(rt.block_on(store.get_item(made[299]))?.value.card.open_deps, Some(0));
        let (project, parent) = (rt.block_on(store.get_item(links[0]))?.value.card, rt.block_on(store.get_item(links[1]))?.value.card);
        assert_eq!((project.open_task_count, parent.open_child_count), (Some(0), Some(0)));
        assert_eq!(items(&closed, EventKind::ItemCounters), links);
        let moved = rt.block_on(store.delete_status(&owner, backlog, Some(shelf)))?;
        assert_eq!((moved.value, items(&moved.events, EventKind::ItemMoved)), (300, made.clone()));
        assert_eq!(rows()?, kept);
        let (first, last) = (rt.block_on(store.get_item(made[0]))?.value.card, rt.block_on(store.get_item(made[299]))?.value.card);
        assert!(first.status_id == shelf && last.status_id == shelf && first.rank < last.rank, "{first:?} {last:?}");
        assert_eq!(rt.block_on(versions())?, before.1.iter().map(|v| v + 3).collect::<Vec<_>>());
        Ok(())
    }

    /// A hosted cross-board move that changes its blocker's open state
    /// announces one count-only recount on the dependent's board, for a
    /// reader of the dependent's board and both boards of the move; a reader
    /// of fewer of them receives none, and the card names neither the blocker
    /// nor its boards. A move that keeps the open state announces none.
    #[test]
    #[rustfmt::skip]
    fn open_blocker_moves_recount_dependents() -> TestResult {
        let workspace = workspace()?;
        let store = conformance_store(&workspace.runtime_config(), &workspace.schema, None)?;
        runtime()?.block_on(async {
            let owner = agent(&store, "t6-owner", 231).await?;
            let (s, d, t) = (board(&store, &owner, "t6-s").await?, board(&store, &owner, "t6-d").await?, board(&store, &owner, "t6-t").await?);
            let blocker = task(&store, &owner, s, "blocker").await?;
            let new = json!({ "board": d, "kind": "task", "title": "dependent", "creator_level": "none", "dependencies": [blocker] });
            let dependent = store.create_item(&owner, input(new)?, None).await?.value.item;
            let done = store.list_statuses(s, board_core::ItemKind::Task).await?.value.into_iter().find(|x| x.category == board_core::StatusCategory::Done).ok_or("done")?.id;
            let local = WriteCtx { actor: board_core::ActorRef::LocalAdmin, ..owner.clone() };
            store.set_admin_grants_only(true);
            let kept = store.move_item_board(&local, blocker, t, None, None, None, NONE, u64::MAX).await?.events;
            let closed = store.move_item_board(&local, blocker, s, Some(board_core::StatusRef::Id(done)), None, None, NONE, u64::MAX).await?.events;
            store.set_admin_grants_only(false);
            assert!(!kept.iter().any(|e| e.item == Some(dependent.id)), "{kept:?}");
            let recounts: Vec<_> = closed.iter().filter(|e| e.item == Some(dependent.id)).collect();
            let reads = |held: &[BoardId]| recounts.iter().filter(|e| e.board_scope().iter().all(|b| held.contains(b))).count();
            assert_eq!([reads(&[d, s, t]), reads(&[d, s]), reads(&[d, t]), reads(&[d]), recounts.len()], [1, 0, 0, 0, 1], "{recounts:?}");
            let EventBody::ItemUpdated { item, .. } = &recounts[0].body else { return Err("body".into()) };
            assert!(recounts[0].board == Some(d) && recounts[0].body.is_dependency_recount() && item.version == dependent.version, "{recounts:?}");
            let text = serde_json::to_string(item)?;
            assert!(![blocker.to_string(), s.to_string(), t.to_string()].iter().any(|id| text.contains(id)), "{text}");
            Ok::<_, Box<dyn Error>>(())
        })
    }
}

/// The statements that the store runs, as the test hooks record them.
mod statements {
    use std::{future::Future, sync::Arc, time::Duration};

    use board_core::{
        ActorRef, AgentPatch, CommentBody, CommentKind, DeliveryChannelRegistration,
        DeliveryContent, DeliveryMessage, ItemId, ItemKind, PageRequest, Position, RepointReason,
        SubscriptionLevel, Timestamp, Topic,
        input::{MarkDuplicate, MoveTo, Precondition, SetOwner},
    };
    use board_store::{ChannelExclusion, DeliveryOutcome, Store, WriteCtx};
    use board_store_postgres::store_tests::{Capture, capturing_store};
    use serde_json::json;

    use super::{
        fixtures::{agent, input},
        graph::{Res, board, mark, task},
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    /// Runs `case` under a limit, so that a failing case never hangs.
    async fn within<T>(case: impl Future<Output = Res<T>>) -> Res<T> {
        let limit = Duration::from_secs(12);
        tokio::time::timeout(limit, case)
            .await
            .map_err(|_| Box::<dyn std::error::Error>::from("the case took over 12 s"))?
    }

    /// One inbox scoping read runs the same grant lookups for 1 and for 50
    /// notices of each shape on one board: one for the boards and one for
    /// the item.
    #[test]
    fn inbox_scoping_grant_lookups_do_not_grow_with_the_notices() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        runtime()?.block_on(within(async {
            let owner = agent(&store, "grant-reader", 91).await?;
            let reader = owner.actor.id().ok_or("agent")?;
            let board = board(&store, &owner, "grant-page").await?;
            let item = task(&store, &owner, board, "Item").await?;
            let notice = |item: Option<ItemId>| {
                serde_json::from_value::<board_core::MessageSummary>(json!({
                    "id": board_core::MessageId::new(), "recipient": reader,
                    "kind": "notification", "topic": "comment", "created_at": 1,
                    "ref": {"board": board, "item": item},
                }))
            };
            for rows in [1, 50] {
                let mut page = Vec::new();
                for _ in 0..rows {
                    page.push(notice(None)?);
                    page.push(notice(Some(item))?);
                }
                let recording = capture.start("board_members");
                let scoped = store.scope_inbox_items(reader, page.clone()).await?;
                let lookups = recording.take()?;
                assert_eq!(lookups.len(), 2, "{rows} rows: {lookups:?}");
                assert!(scoped == page, "{rows} rows: the reader holds the grant");
            }
            Ok(())
        }))
    }

    /// One scoping pass of a delivery runs the same two statements, the
    /// workspace check and one lookup, for 2 and for 40 comment and status
    /// notices, and gives each its author or status names.
    #[test]
    fn delivery_scoping_statements_do_not_grow_with_the_notices() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        runtime()?.block_on(within(async {
            let owner = agent(&store, "batch-owner", 92).await?;
            let reader = agent(&store, "batch-reader", 93).await?;
            let reader_id = reader.actor.id().ok_or("agent")?;
            let board = board(&store, &owner, "batch-page").await?;
            let item = input(json!({
                "board": board, "kind": "task", "title": "Item",
                "creator_level": "none", "subscribers": [reader_id],
            }))?;
            let item = store.create_item(&owner, item, None).await?.value.item.id;
            let pre = Precondition::default;
            let level = SubscriptionLevel::All;
            store
                .set_subscription_level(&reader, item, reader_id, level, pre())
                .await?;
            let channel = DeliveryChannelRegistration::Exec {
                argv: vec!["/unused/test-relay".to_owned()],
                cwd: None,
                timeout_secs: 30,
                env: vec![],
                content: DeliveryContent::Notice,
                escalate_to: None,
            };
            let patch = AgentPatch {
                delivery_channels: Some(vec![channel]),
                ..AgentPatch::default()
            };
            let admin = WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..owner.clone()
            };
            store.update_agent(&admin, reader_id, patch).await?;
            let statuses = store.list_statuses(board, ItemKind::Task).await?.value;
            let [first, second, ..] = statuses.as_slice() else {
                return Err("two statuses expected".into());
            };
            let (mut now, mut moves) = (owner.now.0, 0);
            for rounds in [1, 20] {
                for _ in 0..rounds {
                    let body = CommentBody::parse("Note")?;
                    let kind = CommentKind::Comment;
                    store
                        .add_comment(&owner, item, body, kind, None, pre())
                        .await?;
                    // Each move changes the status, over both rounds.
                    let status = if moves % 2 == 0 { second.id } else { first.id };
                    moves += 1;
                    let position = Position::default();
                    let to = MoveTo { status, position };
                    store.move_item(&owner, item, to, None, pre()).await?;
                }
                now += 1_000;
                let batch = store
                    .claim_delivery(Timestamp(now), &ChannelExclusion::new())
                    .await?
                    .ok_or("batch")?;
                let notices = batch.payload.messages.len();
                assert!(notices >= 2 * rounds, "{notices} notices");
                let recording = capture.start("");
                let content = DeliveryContent::Notice;
                let payload = batch.payload.clone();
                let scoped = store
                    .scope_delivery_items(reader_id, payload, content)
                    .await?;
                let statements = recording.take()?.len();
                assert_eq!(statements, 2, "statements for {notices} notices");
                let authored = |m: &&DeliveryMessage| {
                    m.topic == Some(Topic::Comment)
                        && m.sender_name.as_deref() == Some("@batch-owner")
                };
                let authors = scoped.messages.iter().filter(authored).count();
                assert_eq!(authors, rounds, "comment authors");
                let moved =
                    |m: &&DeliveryMessage| m.topic == Some(Topic::Status) && m.status_to.is_some();
                let statuses_named = scoped.messages.iter().filter(moved).count();
                assert_eq!(statuses_named, rounds, "status names");
                let outcome = DeliveryOutcome::Delivered;
                store
                    .finish_delivery(&batch, outcome, Timestamp(now + 1))
                    .await?;
            }
            Ok(())
        }))
    }

    #[test]
    fn recipient_rank_plan_and_pages() -> TestResult {
        use board_store::{FindItemsQuery, ItemSearch};
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let (recipient, statements) = runtime()?.block_on(within(async {
            let asker = agent(&store, "rank-asker", 91).await?;
            let recipient = agent(&store, "rank-agent", 92)
                .await?
                .actor
                .id()
                .ok_or("agent")?;
            let other = agent(&store, "rank-other", 93)
                .await?
                .actor
                .id()
                .ok_or("other")?;
            let mut boards = [
                board(&store, &asker, "rank-a").await?,
                board(&store, &asker, "rank-b").await?,
            ];
            boards.sort_by_key(ToString::to_string);
            let mut expected = Vec::new();
            let pre = Precondition::default();
            for board_id in boards {
                let statuses = store
                    .list_statuses(board_id, board_core::ItemKind::Task)
                    .await?
                    .value;
                for index in 0..3 {
                    let title = if board_id == boards[0] && index == 0 {
                        "Other"
                    } else {
                        "Item"
                    };
                    let category = if board_id == boards[1] && index == 2 {
                        board_core::StatusCategory::Active
                    } else {
                        board_core::StatusCategory::Queued
                    };
                    let status = statuses
                        .iter()
                        .find(|status| status.category == category)
                        .ok_or("task status")?;
                    let new = input(json!({
                        "board": board_id, "kind": "task", "title": title,
                        "status": status.id, "creator_level": "none"
                    }))?;
                    let item = store.create_item(&asker, new, None).await?.value.item.id;
                    let ask = input(json!({"agent":other, "question":"Ready?"}))?;
                    store
                        .set_waiting_with_replace(&asker, item, ask, None, pre)
                        .await?;
                    if index != 1 {
                        expected.push(item);
                    }
                }
            }
            let lower = expected[1].min(expected[2]);
            let higher = expected[1].max(expected[2]);
            let waiting = [expected[3], lower, higher, expected[0]];
            for (item, offset) in [(expected[3], 1), (higher, 2), (lower, 2), (expected[0], 3)] {
                let timed = WriteCtx {
                    now: Timestamp(asker.now.0 + offset),
                    ..asker.clone()
                };
                let ask = input(json!({"agent":recipient, "question":"Ready?"}))?;
                store
                    .set_waiting_with_replace(&timed, item, ask, None, pre)
                    .await?;
            }
            let mut query = FindItemsQuery::from_search(ItemSearch {
                waiting_on: Some(recipient),
                ..ItemSearch::default()
            });
            let recording = capture.start(".item_waits");
            let all = expected.clone();
            for pass in 0..3 {
                if pass == 1 {
                    query.prefer_board = Some(boards[1]);
                    query.search.title = Some(board_core::TitleQuery::parse("ITEM")?);
                    expected.rotate_left(2);
                    expected.retain(|item| *item != all[0]);
                } else if pass == 2 {
                    query.search.category = store
                        .get_item(expected[0])
                        .await?
                        .value
                        .card
                        .status_category;
                    assert!(query.search.category.is_some());
                    expected.retain(|item| *item != all[3]);
                }
                for limit in [1, 2] {
                    let mut after = None;
                    let mut found = Vec::new();
                    for _ in 0..=all.len() {
                        let page = store
                            .find_items(
                                query.clone(),
                                PageRequest {
                                    limit,
                                    after: after.take(),
                                },
                            )
                            .await?;
                        found.extend(page.items.iter().map(|card| card.id));
                        after = page.next;
                        if after.is_none() {
                            break;
                        }
                    }
                    assert!(after.is_none());
                    assert_eq!(
                        found, expected,
                        "title and category must each exclude a separate waited item: {pass}/{limit}"
                    );
                }
            }
            query.sort = board_core::ItemSort::Waiting;
            query.prefer_board = None;
            query.search = ItemSearch {
                waiting_on: Some(recipient),
                ..ItemSearch::default()
            };
            for limit in [1, 2] {
                let mut after = None;
                for want in waiting.chunks(usize::try_from(limit)?) {
                    let page = store
                        .find_items(query.clone(), PageRequest { limit, after })
                        .await?;
                    let ids: Vec<_> = page.items.iter().map(|card| card.id).collect();
                    assert_eq!(
                        ids, want,
                        "waiting pages must follow recipient start time and item ID (limit {limit})"
                    );
                    after = page.next;
                    assert_eq!(after.is_some(), want.last() != waiting.last());
                }
            }
            Ok((recipient, recording.take()?))
        }))?;
        let seek = statements
            .iter()
            .find(|sql| sql.contains("(w.board_id,w.item_number)>($2,$3)"))
            .ok_or("missing rank cursor")?;
        assert!(
            statements
                .iter()
                .any(|sql| sql.contains("w.item_id=i.id AND w.agent_id="))
        );
        let mut client = workspace.runtime()?;
        client.batch_execute(
            "SET enable_seqscan=off; SET enable_bitmapscan=off; SET enable_sort=off",
        )?;
        let plan = client
            .query(
                &format!("EXPLAIN (COSTS OFF) {seek}"),
                &[&recipient.to_string(), &"", &0_i64, &2_i64],
            )?
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("item_waits_active_agent_rank")
                && plan.contains("Index Cond:")
                && !plan.contains("Sort "),
            "{plan}"
        );
        Ok(())
    }

    /// The first page and the continuation of the activity list order by the
    /// expressions and the null order of the `items_board_kind_activity`
    /// index, and the pages hold the owned task first, then the unowned tasks
    /// in id order, with a page boundary between two unowned tasks.
    #[test]
    fn activity_statements_use_the_index_order() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let (pages, statements) = runtime()?.block_on(within(async {
            let ctx = agent(&store, "activity-order", 81).await?;
            let board = board(&store, &ctx, "activity-order").await?;
            let mut unowned = Vec::new();
            for n in 0..5 {
                unowned.push(task(&store, &ctx, board, &format!("unowned {n}")).await?);
            }
            let owned = task(&store, &ctx, board, "owned").await?;
            let at = WriteCtx {
                now: Timestamp(5),
                ..ctx.clone()
            };
            let owner = SetOwner {
                owner: ctx.actor.id(),
                ..SetOwner::default()
            };
            store
                .set_owner(&at, owned, owner, Precondition::default())
                .await?;
            let query: board_core::ItemQuery =
                input(json!({ "board": board, "kind": "task", "sort": "activity" }))?;
            let recording = capture.start(".items items");
            let (mut pages, mut after) = (Vec::new(), None);
            loop {
                let request = PageRequest { limit: 2, after };
                let page = store.list_items(query.clone(), request).await?;
                pages.push(page.items.iter().map(|card| card.id).collect::<Vec<_>>());
                after = page.next;
                if after.is_none() || pages.len() > 6 {
                    break;
                }
            }
            unowned.sort_by_key(ToString::to_string);
            let expected = [
                vec![owned, unowned[0]],
                unowned[1..3].to_vec(),
                unowned[3..].to_vec(),
            ];
            Ok(((pages, expected, after), recording.take()?))
        }))?;
        assert_eq!(pages.0, pages.1, "pages of two, and no token on the last");
        assert!(pages.2.is_none());
        let order = "ORDER BY (items.owner_active_at IS NULL) NULLS FIRST,\
            COALESCE(items.owner_active_at,9223372036854775807) NULLS FIRST,items.id";
        let lists: Vec<_> = statements
            .iter()
            .filter(|s| s.contains(".items items"))
            .collect();
        assert_eq!(lists.len(), 3, "{statements:?}");
        assert!(lists.iter().all(|s| s.contains(order)), "{lists:?}");
        assert!(lists[1..].iter().all(|s| s.contains(")>($")), "{lists:?}");
        Ok(())
    }

    async fn depending_on(
        (store, ctx, board): (&std::sync::Arc<dyn Store>, &WriteCtx, board_core::BoardId),
        title: &str,
        dependencies: &[ItemId],
    ) -> Res<ItemId> {
        let new = input(json!({
            "board": board, "kind": "task", "title": title, "creator_level": "none",
            "dependencies": dependencies,
        }))?;
        Ok(store.create_item(ctx, new, None).await?.value.item.id)
    }

    /// A repoint of 64 dependents asks for the canonical's closure with one
    /// statement, not one for each dependent. The dependent that is in the
    /// closure stays on the duplicate.
    #[test]
    fn duplicate_repoint_reads_the_closure_in_one_statement() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let (marked, leaf, statements) = runtime()?.block_on(within(async {
            let ctx = agent(&store, "repoint-count", 82).await?;
            let at = (&store, &ctx, board(&store, &ctx, "repoint-count").await?);
            let mut leaves = Vec::new();
            for n in 0..64 {
                leaves.push(depending_on(at, &format!("leaf {n}"), &[]).await?);
            }
            let mut middles = Vec::new();
            for group in leaves.chunks(8) {
                middles.push(depending_on(at, "middle", group).await?);
            }
            let canonical = depending_on(at, "canonical", &middles).await?;
            let duplicate = depending_on(at, "duplicate", &[]).await?;
            for n in 0..63 {
                depending_on(at, &format!("dependent {n}"), &[duplicate]).await?;
            }
            // This leaf of the closure depends on the duplicate too.
            let patch = input(json!({ "add_dependencies": [duplicate] }))?;
            store
                .update_item(&ctx, leaves[63], patch, Precondition::default())
                .await?;
            let recording = capture.start("WITH RECURSIVE reachable");
            let options = MarkDuplicate {
                repoint_deps: true,
                ..mark()
            };
            let marked = store
                .mark_duplicate(&ctx, duplicate, canonical, options)
                .await?;
            Ok((marked.value, leaves[63], recording.take()?))
        }))?;
        assert_eq!(marked.repointed.len(), 63, "{:?}", marked.repointed);
        let skipped: Vec<_> = marked
            .not_repointed
            .iter()
            .map(|n| (n.item.id, n.reason))
            .collect();
        assert_eq!(skipped, [(leaf, RepointReason::Cycle)]);
        let closure = statements
            .iter()
            .filter(|s| s.contains("WITH RECURSIVE reachable"))
            .count();
        assert_eq!(closure, 1, "closure statements");
        Ok(())
    }

    /// A dependent that already depends on the canonical only loses its edge
    /// to the duplicate: the repoint does not walk the canonical's graph.
    #[test]
    fn redundant_repoint_does_not_walk_the_closure() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        let (marked, dependencies, statements) = runtime()?.block_on(within(async {
            let ctx = agent(&store, "repoint-redundant", 83).await?;
            let at = (
                &store,
                &ctx,
                board(&store, &ctx, "repoint-redundant").await?,
            );
            let mut middles = Vec::new();
            for n in 0..3 {
                let left = depending_on(at, &format!("left {n}"), &[]).await?;
                let right = depending_on(at, &format!("right {n}"), &[]).await?;
                middles.push(depending_on(at, "middle", &[left, right]).await?);
            }
            let canonical = depending_on(at, "canonical", &middles).await?;
            let duplicate = depending_on(at, "duplicate", &[]).await?;
            let dependent = depending_on(at, "dependent", &[duplicate, canonical]).await?;
            let recording = capture.start("WITH RECURSIVE reachable");
            let options = MarkDuplicate {
                repoint_deps: true,
                ..mark()
            };
            let marked = store
                .mark_duplicate(&ctx, duplicate, canonical, options)
                .await?;
            let statements = recording.take()?;
            let detail = store.get_item(dependent).await?.value;
            let dependencies: Vec<_> = detail
                .dependencies
                .iter()
                .map(|d| ItemId::from(d.id))
                .collect();
            Ok((marked.value, (dependencies, canonical), statements))
        }))?;
        assert!(marked.repointed.is_empty() && marked.not_repointed.is_empty());
        assert_eq!(dependencies.0, [dependencies.1]);
        let closure = statements
            .iter()
            .filter(|s| s.contains("WITH RECURSIVE reachable"))
            .count();
        assert_eq!(closure, 0, "closure statements");
        Ok(())
    }

    #[test]
    fn milestone_statement_counts_match_without_milestones() -> TestResult {
        use board_core::{
            ActorRef, AgentLookup, EventBody, ItemChange, ItemSort, MilestoneName, OwnerFilter,
            PageRequest, Timestamp, TitleQuery,
            input::{ItemPatch, ItemQuery},
        };
        use board_store::{FindItemsQuery, ItemSearch};

        struct Counts {
            list: usize,
            search_p1: usize,
            search_p2: usize,
            dep_add: usize,
            dep_rem: usize,
            wait_expiry: usize,
            parent_cascade: usize,
        }

        let check_no_stored = |workspace: &super::Workspace| -> Res<()> {
            let mut admin = workspace.admin()?;
            let leaked: i64 = admin
                .query_one(
                    &format!(
                        "SELECT COUNT(*) FROM {}.items \
                         WHERE (card::jsonb ? 'milestone') OR (data::jsonb ? 'milestone')",
                        workspace.schema
                    ),
                    &[],
                )?
                .get(0);
            assert_eq!(leaked, 0);
            Ok(())
        };

        let check_inline_only = |label: &str, stmts: &[String]| {
            for sql in stmts {
                if sql.contains("project_milestones") {
                    assert!(
                        sql.contains(".items ") && (sql.contains(".card") || sql.contains(".data")),
                        "{label}: standalone milestone lookup: {sql}"
                    );
                }
            }
        };

        let setup_project = |with_milestones: bool, tag: &'static str, seed: u8| {
            let workspace = workspace()?;
            let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
            let (owner, b, project, ms) = runtime()?.block_on(within(async {
                let owner = agent(&store, tag, seed).await?;
                let b = board(&store, &owner, tag).await?;
                let project = match store
                    .create_item(
                        &owner,
                        input(json!({ "board": b, "kind": "project", "title": "P" }))?,
                        None,
                    )
                    .await?
                    .value
                    .item
                    .id
                {
                    ItemId::Project(id) => id,
                    ItemId::Task(_) => return Err("expected project".into()),
                };
                let created_ms = store
                    .create_project_milestone(&owner, project, MilestoneName::parse("Alpha")?)
                    .await?
                    .value;
                let ms = with_milestones.then_some(created_ms);
                Ok((owner, b, project, ms))
            }))?;
            Ok::<_, Box<dyn std::error::Error>>((workspace, store, capture, owner, b, project, ms))
        };

        let run_scenario = |with_milestones: bool| -> Res<Counts> {
            let (ws_read, store, capture, owner, b, project, ms) =
                setup_project(with_milestones, "ms-par-read", 91)?;
            let (list, search_p1, search_p2) = runtime()?.block_on(within(async {
                let mut target_hits = Vec::new();
                for n in 0..10 {
                    let hit = n % 2 == 0;
                    let title = if hit {
                        format!("TargetMatch {n}")
                    } else {
                        format!("Filler {n}")
                    };
                    let tid = match store
                        .create_item(
                            &owner,
                            input(json!({
                                "board": b,
                                "kind": "task",
                                "title": title,
                                "project": project,
                                "creator_level": "none",
                            }))?,
                            None,
                        )
                        .await?
                        .value
                        .item
                        .id
                    {
                        ItemId::Task(id) => id,
                        ItemId::Project(_) => return Err("expected task".into()),
                    };
                    if let Some(m) = &ms {
                        store
                            .set_task_milestone(
                                &owner,
                                tid,
                                project,
                                Some(m.id),
                                Precondition::default(),
                            )
                            .await?;
                    }
                    if hit {
                        target_hits.push(ItemId::Task(tid));
                    }
                }
                let check_card = |card: &board_core::ItemCard| {
                    let want = ms.as_ref().map(|m| (m.id, m.name.as_str()));
                    assert_eq!(
                        card.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
                        want
                    );
                };

                let rec = capture.start("");
                let listed = store
                    .list_items(
                        ItemQuery {
                            board: b,
                            kind: ItemKind::Task,
                            status: None,
                            owner: OwnerFilter::Any,
                            subscriber: None,
                            project: Some(project),
                            label: None,
                            parent: None,
                            blocked: None,
                            pull_request: None,
                            repo: None,
                            active_before: None,
                            owner_state: None,
                            sort: ItemSort::Rank,
                            fields: Vec::new(),
                        },
                        PageRequest {
                            limit: 4,
                            after: None,
                        },
                    )
                    .await?;
                let list_stmts = rec.take()?;
                check_inline_only("list", &list_stmts);
                let list = list_stmts.len();
                assert_eq!(listed.items.len(), 4);
                assert!(listed.next.is_some());
                for c in &listed.items {
                    check_card(c);
                }

                let search_query = FindItemsQuery::from_search(ItemSearch {
                    title: Some(TitleQuery::parse("TargetMatch")?),
                    ..Default::default()
                });
                let rec = capture.start("");
                let p1 = store
                    .find_items(
                        search_query.clone(),
                        PageRequest {
                            limit: 2,
                            after: None,
                        },
                    )
                    .await?;
                let search_p1_stmts = rec.take()?;
                check_inline_only("search_p1", &search_p1_stmts);
                let search_p1 = search_p1_stmts.len();
                assert_eq!(p1.items.len(), 2);
                assert!(p1.next.is_some());
                for c in &p1.items {
                    assert!(target_hits.contains(&c.id));
                    check_card(c);
                }

                let rec = capture.start("");
                let p2 = store
                    .find_items(
                        search_query,
                        PageRequest {
                            limit: 2,
                            after: p1.next.clone(),
                        },
                    )
                    .await?;
                let search_p2_stmts = rec.take()?;
                check_inline_only("search_p2", &search_p2_stmts);
                let search_p2 = search_p2_stmts.len();
                assert_eq!(p2.items.len(), 2);
                assert!(p2.next.is_some());
                for c in &p2.items {
                    assert!(target_hits.contains(&c.id));
                    assert!(!p1.items.iter().any(|prev| prev.id == c.id));
                    check_card(c);
                }
                Ok((list, search_p1, search_p2))
            }))?;
            check_no_stored(&ws_read)?;

            let (ws_dep, store, capture, owner, b, project, ms) =
                setup_project(with_milestones, "ms-par-dep", 92)?;
            let (dep_add, dep_rem) = runtime()?.block_on(within(async {
                let mut dep_tasks = Vec::new();
                for n in 0..4 {
                    let tid = match store
                        .create_item(
                            &owner,
                            input(json!({
                                "board": b,
                                "kind": "task",
                                "title": format!("DepNode {n}"),
                                "project": project,
                                "creator_level": "none",
                            }))?,
                            None,
                        )
                        .await?
                        .value
                        .item
                        .id
                    {
                        ItemId::Task(id) => id,
                        ItemId::Project(_) => return Err("expected task".into()),
                    };
                    if let Some(m) = &ms {
                        store
                            .set_task_milestone(
                                &owner,
                                tid,
                                project,
                                Some(m.id),
                                Precondition::default(),
                            )
                            .await?;
                    }
                    dep_tasks.push(tid);
                }
                let check_card = |card: &board_core::ItemCard| {
                    let want = ms.as_ref().map(|m| (m.id, m.name.as_str()));
                    assert_eq!(
                        card.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
                        want
                    );
                };
                let main_task = ItemId::Task(dep_tasks[0]);
                let deps = dep_tasks[1..].to_vec();

                let rec = capture.start("");
                let added = store
                    .update_item(
                        &owner,
                        main_task,
                        ItemPatch {
                            add_dependencies: deps.clone(),
                            ..ItemPatch::default()
                        },
                        Precondition::default(),
                    )
                    .await?;
                let dep_add_stmts = rec.take()?;
                check_inline_only("dep_add", &dep_add_stmts);
                let dep_add = dep_add_stmts.len();
                check_card(&added.value.item);
                let add_ev_cards: Vec<_> = added
                    .events
                    .iter()
                    .filter_map(|ev| match &ev.body {
                        EventBody::ItemUpdated { item, .. } => Some(item),
                        _ => None,
                    })
                    .collect();
                assert_eq!(add_ev_cards.len(), 4);
                for c in add_ev_cards {
                    check_card(c);
                }

                let rec = capture.start("");
                let removed = store
                    .update_item(
                        &owner,
                        main_task,
                        ItemPatch {
                            remove_dependencies: deps,
                            ..ItemPatch::default()
                        },
                        Precondition::default(),
                    )
                    .await?;
                let dep_rem_stmts = rec.take()?;
                check_inline_only("dep_rem", &dep_rem_stmts);
                let dep_rem = dep_rem_stmts.len();
                check_card(&removed.value.item);
                let rem_ev_cards: Vec<_> = removed
                    .events
                    .iter()
                    .filter_map(|ev| match &ev.body {
                        EventBody::ItemUpdated { item, .. } => Some(item),
                        _ => None,
                    })
                    .collect();
                assert_eq!(rem_ev_cards.len(), 4);
                for c in rem_ev_cards {
                    check_card(c);
                }
                Ok((dep_add, dep_rem))
            }))?;
            check_no_stored(&ws_dep)?;

            let (ws_wait, store, capture, owner, b, project, ms) =
                setup_project(with_milestones, "ms-par-wait", 93)?;
            let wait_expiry = runtime()?.block_on(within(async {
                let local = WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    ..owner.clone()
                };
                let temp = store
                    .register_agent(
                        &local,
                        input(json!({ "name": "ms-par-exp", "kind": "agent", "ttl_secs": 60 }))?,
                        board_core::TokenDigest::new([94; 32]),
                    )
                    .await?
                    .value
                    .id;
                store
                    .add_member(&owner, b, AgentLookup::Id(temp), None)
                    .await?;
                let mut wait_tasks = Vec::new();
                for n in 0..3 {
                    let tid = match store
                        .create_item(
                            &owner,
                            input(json!({
                                "board": b,
                                "kind": "task",
                                "title": format!("WaitNode {n}"),
                                "project": project,
                                "creator_level": "none",
                            }))?,
                            None,
                        )
                        .await?
                        .value
                        .item
                        .id
                    {
                        ItemId::Task(id) => id,
                        ItemId::Project(_) => return Err("expected task".into()),
                    };
                    if let Some(m) = &ms {
                        store
                            .set_task_milestone(
                                &owner,
                                tid,
                                project,
                                Some(m.id),
                                Precondition::default(),
                            )
                            .await?;
                    }
                    store
                        .set_waiting(
                            &owner,
                            ItemId::Task(tid),
                            input(json!({ "agent": temp, "question": format!("wait {n}?") }))?,
                            Precondition::default(),
                        )
                        .await?;
                    wait_tasks.push(ItemId::Task(tid));
                }
                let past_expiry = WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    now: Timestamp(owner.now.0 + 120_000),
                    ..owner.clone()
                };
                let rec = capture.start("");
                let expired = store.expire_agents(&past_expiry, 10).await?;
                let wait_expiry_stmts = rec.take()?;
                check_inline_only("wait_expiry", &wait_expiry_stmts);
                let wait_expiry = wait_expiry_stmts.len();
                let want = ms.as_ref().map(|m| (m.id, m.name.as_str()));
                let exp_cards: Vec<_> = expired
                    .events
                    .iter()
                    .filter_map(|ev| match &ev.body {
                        EventBody::ItemUpdated {
                            item,
                            changes: Some(changes),
                            ..
                        } if matches!(
                            changes.as_slice(),
                            [ItemChange::WaitingOn {
                                target_expired: true,
                                ..
                            }]
                        ) =>
                        {
                            Some(item)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(exp_cards.len(), wait_tasks.len());
                for c in exp_cards {
                    assert_eq!(
                        c.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
                        want
                    );
                }
                Ok(wait_expiry)
            }))?;
            check_no_stored(&ws_wait)?;

            let (ws_casc, store, capture, owner, b, project, ms) =
                setup_project(with_milestones, "ms-par-casc", 95)?;
            let parent_cascade = runtime()?.block_on(within(async {
                let parent = match store
                    .create_item(
                        &owner,
                        input(json!({
                            "board": b,
                            "kind": "task",
                            "title": "CascadeParent",
                            "project": project,
                            "creator_level": "none",
                        }))?,
                        None,
                    )
                    .await?
                    .value
                    .item
                    .id
                {
                    ItemId::Task(id) => id,
                    ItemId::Project(_) => return Err("expected task".into()),
                };
                let mut surviving_deps = Vec::new();
                let mut first_child = None;
                for n in 0..3 {
                    let child = match store
                        .create_item(
                            &owner,
                            input(json!({
                                "board": b,
                                "kind": "task",
                                "title": format!("CascadeChild {n}"),
                                "project": project,
                                "parent": parent,
                                "creator_level": "none",
                            }))?,
                            None,
                        )
                        .await?
                        .value
                        .item
                        .id
                    {
                        ItemId::Task(id) => id,
                        ItemId::Project(_) => return Err("expected task".into()),
                    };
                    if first_child.is_none() {
                        first_child = Some(ItemId::Task(child));
                    }
                    let surv = match store
                        .create_item(
                            &owner,
                            input(json!({
                                "board": b,
                                "kind": "task",
                                "title": format!("CascadeSurvivor {n}"),
                                "project": project,
                                "dependencies": [child],
                                "creator_level": "none",
                            }))?,
                            None,
                        )
                        .await?
                        .value
                        .item
                        .id
                    {
                        ItemId::Task(id) => id,
                        ItemId::Project(_) => return Err("expected task".into()),
                    };
                    if let Some(m) = &ms {
                        store
                            .set_task_milestone(
                                &owner,
                                surv,
                                project,
                                Some(m.id),
                                Precondition::default(),
                            )
                            .await?;
                    } else {
                        store
                            .update_item(
                                &owner,
                                ItemId::Task(surv),
                                ItemPatch {
                                    title: Some(board_core::ItemTitle::parse(&format!(
                                        "CascadeSurvivor {n} plain"
                                    ))?),
                                    ..ItemPatch::default()
                                },
                                Precondition::default(),
                            )
                            .await?;
                    }
                    surviving_deps.push(ItemId::Task(surv));
                }
                let dup_task = match store
                    .create_item(
                        &owner,
                        input(json!({
                            "board": b,
                            "kind": "task",
                            "title": "CascadeDuplicate",
                            "project": project,
                            "creator_level": "none",
                        }))?,
                        None,
                    )
                    .await?
                    .value
                    .item
                    .id
                {
                    ItemId::Task(id) => id,
                    ItemId::Project(_) => return Err("expected task".into()),
                };
                if let Some(m) = &ms {
                    store
                        .set_task_milestone(
                            &owner,
                            dup_task,
                            project,
                            Some(m.id),
                            Precondition::default(),
                        )
                        .await?;
                } else {
                    store
                        .update_item(
                            &owner,
                            ItemId::Task(dup_task),
                            ItemPatch {
                                title: Some(board_core::ItemTitle::parse(
                                    "CascadeDuplicate plain",
                                )?),
                                ..ItemPatch::default()
                            },
                            Precondition::default(),
                        )
                        .await?;
                }
                let canonical_child = first_child.ok_or("first child")?;
                store
                    .mark_duplicate(
                        &owner,
                        ItemId::Task(dup_task),
                        canonical_child,
                        board_core::input::MarkDuplicate {
                            repoint_deps: false,
                            message: None,
                            precondition: Precondition::default(),
                        },
                    )
                    .await?;
                let rec = capture.start("");
                let cascaded = store
                    .delete_item(
                        &owner,
                        ItemId::Task(parent),
                        true,
                        false,
                        Precondition::default(),
                    )
                    .await?;
                let parent_cascade_stmts = rec.take()?;
                check_inline_only("parent_cascade", &parent_cascade_stmts);
                let parent_cascade = parent_cascade_stmts.len();
                let want = ms.as_ref().map(|m| (m.id, m.name.as_str()));
                let casc_cards: Vec<_> = cascaded
                    .events
                    .iter()
                    .filter_map(|ev| match &ev.body {
                        EventBody::ItemUpdated { item, .. }
                            if surviving_deps.contains(&item.id) =>
                        {
                            Some(item)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(casc_cards.len(), surviving_deps.len());
                for c in casc_cards {
                    assert_eq!(
                        c.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
                        want
                    );
                }
                let dup_rel_cards: Vec<_> = cascaded
                    .events
                    .iter()
                    .filter_map(|ev| match &ev.body {
                        EventBody::RelationsChanged {
                            item_id,
                            item: Some(card),
                            derived: true,
                            ..
                        } if *item_id == ItemId::Task(dup_task) => Some(card),
                        _ => None,
                    })
                    .collect();
                assert_eq!(dup_rel_cards.len(), 1);
                assert_eq!(
                    dup_rel_cards[0]
                        .milestone
                        .as_deref()
                        .map(|m| (m.id, m.name.as_str())),
                    want
                );
                Ok(parent_cascade)
            }))?;
            check_no_stored(&ws_casc)?;

            Ok(Counts {
                list,
                search_p1,
                search_p2,
                dep_add,
                dep_rem,
                wait_expiry,
                parent_cascade,
            })
        };

        let without = run_scenario(false)?;
        let with = run_scenario(true)?;
        assert_eq!(with.list, without.list, "list_items statements");
        assert_eq!(
            with.search_p1, without.search_p1,
            "ranked search page 1 statements"
        );
        assert_eq!(
            with.search_p2, without.search_p2,
            "ranked search page 2 statements"
        );
        assert_eq!(with.dep_add, without.dep_add, "dependency add statements");
        assert_eq!(
            with.dep_rem, without.dep_rem,
            "dependency remove statements"
        );
        assert_eq!(
            with.wait_expiry, without.wait_expiry,
            "wait expiry statements"
        );
        assert_eq!(
            with.parent_cascade, without.parent_cascade,
            "parent delete cascade statements"
        );
        Ok(())
    }

    /// One `head` call runs the same statements each time.
    async fn head_statements(
        (store, capture): (&Arc<dyn Store>, &Arc<Capture>),
    ) -> Res<Vec<String>> {
        let recording = capture.start("");
        store.head().await?;
        Ok(recording.take()?)
    }

    /// A capture sees the statements of its own store only, also when
    /// another store uses the same schema, and a guard that drops without
    /// `take` leaves nothing to the next capture.
    #[test]
    fn captures_are_per_store_and_clear_on_drop() -> TestResult {
        let workspace = workspace()?;
        let runtime_config = workspace.runtime_config();
        let (first, one) = capturing_store(&runtime_config, &workspace.schema)?;
        let (second, _) = capturing_store(&runtime_config, &workspace.schema)?;
        runtime()?.block_on(within(async {
            let single = head_statements((&first, &one)).await?;
            assert_eq!(single.len(), 2, "{single:?}");
            let recording = one.start("");
            for _ in 0..3 {
                second.head().await?;
            }
            first.head().await?;
            assert_eq!(recording.take()?, single);
            assert!(!one.is_open());
            let abandoned = one.start("");
            first.head().await?;
            drop(abandoned);
            assert!(!one.is_open());
            assert_eq!(head_statements((&first, &one)).await?, single);
            Ok(())
        }))
    }

    /// A capture stops at 256 statements and says that it overflowed.
    #[test]
    fn captures_report_an_overflow() -> TestResult {
        let workspace = workspace()?;
        let (store, capture) = capturing_store(&workspace.runtime_config(), &workspace.schema)?;
        runtime()?.block_on(within(async {
            let recording = capture.start("");
            for _ in 0..150 {
                store.head().await?;
            }
            let error = recording.take().err().ok_or("no overflow reported")?;
            assert!(error.to_string().contains("overflowed"), "{error}");
            Ok(())
        }))
    }
}

/// Checks that inbox event pruning deletes only the contiguous
/// expired prefix below the first retained seq, and that the
/// hourly prune gate fires when the clock steps backward.
mod prune {
    use std::error::Error;

    use board_core::{
        ActorRef, Cursor, InboxEventBody, MessageBody, MessageRemovalReason, MessageSubject,
        PageRequest, Timestamp,
    };
    use board_store::{InboxFilter, SendMessage, StoreError, WriteCtx};
    use board_store_postgres::conformance_store;

    use super::{
        fixtures::agent,
        items::{runtime, workspace},
    };
    use crate::harness::TestResult;

    fn msg(to: board_core::AgentId) -> Result<SendMessage, StoreError> {
        Ok(SendMessage {
            recipients: vec![to],
            subject: Some(
                MessageSubject::parse("hi").map_err(|e| StoreError::Invalid(e.to_string()))?,
            ),
            body: MessageBody::parse("body").map_err(|e| StoreError::Invalid(e.to_string()))?,
            reference: None,
            urgent: false,
        })
    }

    /// Per-recipient prefix deletion:
    /// - `b`: expired seq=1, retained seq=2, out-of-order expired seq=3.
    ///   After prune: seq=1 deleted, seq=2 and seq=3 kept.
    /// - `c`: only one retained event (seq=1 at >= cutoff).
    ///   Its recent seq=1 must NOT block deletion of `b`'s expired seq=1.
    /// - `d`: only expired events (all at < cutoff). All deleted.
    #[test]
    fn prune_keeps_inbox_events_after_retained_seq() -> TestResult {
        let workspace = workspace()?;
        let cfg = workspace.runtime_config();
        let store = conformance_store(&cfg, &workspace.schema, None)?;
        let rt = runtime()?;
        rt.block_on(async {
            const ER: i64 = 30 * 86_400_000;
            let mut a = agent(&store, "pr-h1-s", 220).await?;
            let b = agent(&store, "pr-h1-r", 221).await?;
            let c = agent(&store, "pr-h1-c", 224).await?;
            let d = agent(&store, "pr-h1-d", 225).await?;
            let b_id = b.actor.id().ok_or("id")?;
            let c_id = c.actor.id().ok_or("id")?;
            let d_id = d.actor.id().ok_or("id")?;
            let store_id = store.store_id();
            a.now = Timestamp(100);
            store.send_message(&a, msg(b_id)?).await?; // b.seq=1 at=100
            store.send_message(&a, msg(d_id)?).await?; // d.seq=1 at=100
            a.now = Timestamp(ER + 1);
            store.send_message(&a, msg(b_id)?).await?; // b.seq=2 at=ER+1
            store.send_message(&a, msg(c_id)?).await?; // c.seq=1 at=ER+1
            a.now = Timestamp(200);
            store.send_message(&a, msg(b_id)?).await?; // b.seq=3 at=200
            let mut b2 = b.clone();
            b2.now = Timestamp(2 * ER);
            store.mark_read(&b2, Some(vec![])).await?;
            let start = Cursor::start(store_id);
            let b_events = store.inbox_after(b_id, &start, 100).await?;
            let b_seqs: Vec<u64> = b_events.iter().map(|e| e.seq.0).collect();
            assert_eq!(b_events.len(), 2, "b: expected seq=2,3; got {b_seqs:?}");
            assert!(
                b_seqs.contains(&2) && b_seqs.contains(&3),
                "b: seq=2 and seq=3 must remain; got {b_seqs:?}"
            );
            let c_events = store.inbox_after(c_id, &start, 100).await?;
            assert_eq!(c_events.len(), 1, "c: seq=1 must remain; got {c_events:?}");
            let d_events = store.inbox_after(d_id, &start, 100).await?;
            assert_eq!(
                d_events.len(),
                0,
                "d: all expired, must be empty; got {d_events:?}"
            );
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(())
    }

    /// Prune runs when `ts < last_pruned` (backward clock step) and
    /// the `MessagesRemoved` event names the correct message.
    #[test]
    fn prune_runs_on_backward_clock_step() -> TestResult {
        let workspace = workspace()?;
        let cfg = workspace.runtime_config();
        let store = conformance_store(&cfg, &workspace.schema, None)?;
        let rt = runtime()?;
        rt.block_on(async {
            let admin = WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(0),
                idempotency: None,
                surface: None,
                client_session: None,
            };
            let mut settings = store.get_settings().await?.value;
            settings.inbox.read_retention = 3600;
            store.set_settings(&admin, (&settings).into()).await?;
            let mut a = agent(&store, "pr-m1-s", 222).await?;
            let mut b = agent(&store, "pr-m1-r", 223).await?;
            let b_id = b.actor.id().ok_or("id")?;
            a.now = Timestamp(100);
            store.send_message(&a, msg(b_id)?).await?;
            b.now = Timestamp(100);
            store.mark_read(&b, None).await?;
            b.now = Timestamp(7_200_001);
            store.mark_read(&b, Some(vec![])).await?;
            a.now = Timestamp(100);
            store.send_message(&a, msg(b_id)?).await?;
            let list = store
                .list_inbox(b_id, InboxFilter::default(), PageRequest::first())
                .await?;
            let msg2_id = list.items[0].id;
            b.now = Timestamp(100);
            store.read_messages(&b, vec![msg2_id]).await?;
            let head = store.inbox_head(b_id).await?;
            a.now = Timestamp(7_200_000);
            store.send_message(&a, msg(b_id)?).await?;
            let events = store.inbox_after(b_id, &head, 100).await?;
            assert_eq!(
                events.len(),
                2,
                "prune must run on backward clock; got {events:?}"
            );
            let removed = events.iter().find_map(|e| {
                if let InboxEventBody::MessagesRemoved { ids, reason } = &e.body {
                    Some((ids, reason))
                } else {
                    None
                }
            });
            let (ids, reason) = removed.ok_or("no MessagesRemoved event")?;
            assert!(ids.contains(&msg2_id), "ids must contain msg2; got {ids:?}");
            assert_eq!(
                *reason,
                MessageRemovalReason::Expired,
                "reason must be Expired"
            );
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(())
    }

    #[test]
    fn watch_visibility_and_redaction_generation_contract() -> TestResult {
        use std::sync::Arc;

        use board_core::{AgentRef, BoardRole, CommentBody, ItemKind, TokenDigest};
        use board_store::{ItemVisibility, Store, VisibilityScope};
        use board_store_postgres::PgStore;
        use postgres::NoTls;

        let workspace = super::items::workspace()?;
        let store = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let rt = super::items::runtime()?;
        rt.block_on(async {
            let admin = WriteCtx {
                actor: ActorRef::LocalAdmin,
                idempotency: None,
                now: Timestamp(100),
                surface: None,
                client_session: None,
            };
            let register = |name: &str, seed: u8| {
                let store = Arc::clone(&store);
                let admin = admin.clone();
                let name = name.to_owned();
                async move {
                    let digest = TokenDigest::new([seed; 32]);
                    let agent = store
                        .register_agent(
                            &admin,
                            serde_json::from_value(serde_json::json!({
                                "name": name,
                                "kind": "agent"
                            }))?,
                            digest,
                        )
                        .await?
                        .value;
                    Ok::<_, Box<dyn Error>>((AgentRef::from(&agent), digest))
                }
            };
            let (alice, alice_tok) = register("wv-alice", 21).await?;
            let (bob, _bob_tok) = register("wv-bob", 22).await?;
            let alice_ctx = WriteCtx {
                actor: ActorRef::Agent {
                    agent: alice.clone(),
                    token_digest: alice_tok,
                },
                ..admin.clone()
            };
            let board_a = store
                .create_board(
                    &alice_ctx,
                    serde_json::from_value(serde_json::json!({"slug":"wv-a","name":"WV A"}))?,
                )
                .await?
                .value
                .board
                .id;
            let board_b = store
                .create_board(
                    &alice_ctx,
                    serde_json::from_value(serde_json::json!({"slug":"wv-b","name":"WV B"}))?,
                )
                .await?
                .value
                .board
                .id;
            store
                .add_member(
                    &admin,
                    board_a,
                    board_core::AgentLookup::Id(bob.id),
                    Some(BoardRole::Member),
                )
                .await?;
            let item = store
                .create_item(
                    &alice_ctx,
                    serde_json::from_value(serde_json::json!({
                        "board": board_a,
                        "kind": "task",
                        "title": "Watch target",
                        "creator_level": "none"
                    }))?,
                    None,
                )
                .await?
                .value
                .item
                .id;

            // 1. Scoped board/member/status reads.
            let mems = store.board_memberships(bob.id, &[board_a, board_b]).await?;
            assert!(mems.contains(&board_a) && !mems.contains(&board_b));
            assert!(store.get_board_for_member(board_a, bob.id).await.is_ok());
            assert!(store.get_board_for_member(board_b, bob.id).await.is_err());
            assert!(
                store
                    .list_statuses_for_member(board_a, ItemKind::Task, bob.id)
                    .await
                    .is_ok()
            );
            assert!(
                store
                    .list_statuses_for_member(board_b, ItemKind::Task, bob.id)
                    .await
                    .is_err()
            );

            // 2. PeerLeftSharedBoard watch ends when bob leaves shared board_a.
            let peer_watch = store
                .watch_visibility(VisibilityScope::hosted(
                    alice.id,
                    vec![],
                    ItemVisibility::PeerLeftSharedBoard,
                ))
                .await?;
            assert!(peer_watch.is_open());
            store
                .remove_member(&admin, board_a, board_core::AgentLookup::Id(bob.id), false)
                .await?;
            assert!(
                !peer_watch.is_open(),
                "PeerLeftSharedBoard watch must end when peer leaves shared board"
            );

            // 3. AllItemMoves watch ends when item moves off board_a.
            let move_watch = store
                .watch_visibility(VisibilityScope::hosted(
                    alice.id,
                    vec![],
                    ItemVisibility::AllItemMoves,
                ))
                .await?;
            let b_statuses = store.list_statuses(board_b, ItemKind::Task).await?.value;
            store
                .move_item_board(
                    &alice_ctx,
                    item,
                    board_b,
                    Some(board_core::StatusRef::Id(b_statuses[0].id)),
                    None,
                    None,
                    board_core::Precondition::default(),
                    100,
                )
                .await?;
            assert!(
                !move_watch.is_open(),
                "AllItemMoves watch must end on item move"
            );

            // 4. Token rotation revokes agent watch with no own-seq bypass.
            let cred_watch = store
                .watch_visibility(VisibilityScope::grants(alice.id, &[board_b]))
                .await?;
            let rotated = TokenDigest::new([99; 32]);
            let rot_out = store.rotate_agent_token(&admin, alice.id, rotated).await?;
            assert!(
                !cred_watch.is_open(),
                "token rotation must revoke agent watch"
            );
            assert!(
                !cred_watch.is_open_for(rot_out.events.last().map(|e| e.seq)),
                "credential revocation must not be bypassed by own seq"
            );

            // 5. redaction_generation advances on purge_comment_revisions and delete_comment.
            let alice_ctx2 = WriteCtx {
                actor: ActorRef::Agent {
                    agent: alice.clone(),
                    token_digest: rotated,
                },
                ..admin.clone()
            };
            let g0 = store.redaction_generation();
            let cmt = store
                .add_comment(
                    &alice_ctx2,
                    item,
                    CommentBody::parse("initial secret body")?,
                    board_core::CommentKind::Comment,
                    None,
                    board_core::Precondition::default(),
                )
                .await?
                .value
                .comment
                .id;
            store
                .edit_comment(&alice_ctx2, cmt, CommentBody::parse("edited body")?, None)
                .await?;
            store.purge_comment_revisions(&alice_ctx2, cmt).await?;
            let g1 = store.redaction_generation();
            assert!(
                g1.started > g0.started
                    && g1.finished == g1.started
                    && g1.committed == g1.started
                    && g1.committed_except_item_deletes == g1.started,
                "purge_comment_revisions must advance redaction_generation: {g0:?} -> {g1:?}"
            );
            store.delete_comment(&alice_ctx2, cmt).await?;
            let g2 = store.redaction_generation();
            assert!(
                g2.started > g1.started
                    && g2.finished == g2.started
                    && g2.committed == g2.started
                    && g2.committed_except_item_deletes == g2.started,
                "delete_comment must advance redaction_generation: {g1:?} -> {g2:?}"
            );
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(())
    }
}

/// Regression tests for `query_groups` (board, status) sub-group pair cap.
mod query_groups_sub_pair_cap {
    use board_core::{
        PageRequest, TaskId, Timestamp,
        filter::{Direction, Grouping, QueryOrder, ResolvedFilter},
        limits::MAX_QUERY_SUB_GROUPS,
    };
    use board_store::{FilterQuery, GroupQuery};
    use board_store_postgres::{conformance_store, migrate};
    use postgres::NoTls;
    use serde_json::json;

    use super::items::runtime;
    use crate::{fixture::Workspace, harness::TestResult};

    fn sub_pair_cap_test(pair_count: usize, expect_truncated: bool) -> TestResult {
        let workspace = Workspace::new()?;
        let schema = &workspace.schema;
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        workspace.grant_store_access()?;

        let mut db = workspace.admin()?;
        let bid = board_core::BoardId::new().to_string();
        let agent_id = board_core::AgentId::new().to_string();

        db.execute(
            &format!(
                "INSERT INTO {schema}.agents \
                 (id,name,token_sha256,kind,state,created_at,data) \
                 VALUES ($1,'subgrp',decode(repeat('01',32),'hex'),'agent','active',1,'{{}}')"
            ),
            &[&agent_id],
        )?;
        db.execute(
            &format!(
                "INSERT INTO {schema}.boards \
                 (id,slug,name,description,instructions,instructions_version, \
                  version,created_by,created_at,updated_at,data) \
                 VALUES ($1,'subgrp-board','SubgrpBoard','','',1,1,$2,1,1,'{{}}')"
            ),
            &[&bid, &agent_id],
        )?;

        let mut sid_list: Vec<String> = Vec::with_capacity(pair_count);
        for i in 0..pair_count {
            let sid = board_core::StatusId::new().to_string();
            let pos = i64::try_from(i + 1)?;
            db.execute(
                &format!(
                    "INSERT INTO {schema}.statuses \
                     (id,board_id,kind,name,category,position,data) \
                     VALUES ($1,$2,'task',$3,'active',$4,'{{}}')"
                ),
                &[&sid, &bid, &format!("s{i}"), &pos],
            )?;
            sid_list.push(sid);
        }

        let now = Timestamp::now().0;
        // Populate the first and last kept status sub-groups, plus the first
        // overflowing status when pair_count exceeds MAX_QUERY_SUB_GROUPS, so
        // the test exercises all 400/401 planned pairs and boundary card reads
        // without issuing 400 separate card queries inside the 500 ms budget.
        let mut seeded_indices = vec![0, MAX_QUERY_SUB_GROUPS - 1];
        if pair_count > MAX_QUERY_SUB_GROUPS {
            seeded_indices.push(MAX_QUERY_SUB_GROUPS);
        }
        for (item_idx, &status_idx) in seeded_indices.iter().enumerate() {
            let sid = &sid_list[status_idx];
            let iid = TaskId::new().to_string();
            let num = i64::try_from(item_idx + 1)?;
            let title = format!("item-{status_idx}");
            let title_fold = title.to_lowercase();
            let card = json!({
                "id": iid, "board_id": bid, "kind": "task", "number": num,
                "title": title, "status_id": sid, "rank": "a0",
                "priority": "none", "version": 1, "comment_count": 0,
                "attachment_count": 0, "subscriber_count": 0,
                "subscriber_ids": [], "labels": [], "pull_requests": [],
                "fields": {}, "waits": [],
                "created_by": { "id": agent_id, "name": "subgrp" },
                "created_at": now, "updated_at": now,
                "status_changed_at": now
            })
            .to_string();
            db.execute(
                &format!(
                    "INSERT INTO {schema}.items \
                     (id,board_id,kind,status_id,number,title,title_fold, \
                      description,priority,rank,version,comment_count, \
                      created_by,created_by_name,created_at,updated_at, \
                      status_changed_at,card,data) \
                     VALUES ($1,$2,'task',$3,$4,$5,$6,'',0,'a0',1,0, \
                             $7,'subgrp',$8,$9,$10,$11,$12)"
                ),
                &[
                    &iid,
                    &bid,
                    sid,
                    &num,
                    &title,
                    &title_fold,
                    &agent_id,
                    &now,
                    &now,
                    &now,
                    &card,
                    &card,
                ],
            )?;
        }
        drop(db);

        let store = conformance_store(&workspace.runtime_config(), schema, None)?;
        let rt = runtime()?;
        let page = rt.block_on(async {
            let q = GroupQuery {
                query: FilterQuery {
                    boards: vec![],
                    kind: board_core::ItemKind::Task,
                    filter: ResolvedFilter { all: vec![] },
                    order: QueryOrder::Created(Direction::Asc),
                    now: Timestamp(0),
                },
                group_by: Grouping::Board,
                sub_group_by: Some(Grouping::Status),
            };
            store.query_groups(q, PageRequest::first()).await
        })?;

        let total_sub: usize = page.groups.iter().map(|g| g.sub_groups.len()).sum();
        assert_eq!(
            page.truncated, expect_truncated,
            "truncated flag for {pair_count} pairs"
        );
        assert_eq!(
            total_sub,
            pair_count.min(MAX_QUERY_SUB_GROUPS),
            "sub-group count for {pair_count} pairs"
        );
        let subs = &page.groups[0].sub_groups;
        assert_eq!(subs[0].key, sid_list[0]);
        assert_eq!(subs[0].total, 1);
        assert_eq!(subs[0].items.len(), 1);
        let last = MAX_QUERY_SUB_GROUPS - 1;
        assert_eq!(subs[last].key, sid_list[last]);
        assert_eq!(subs[last].total, 1);
        assert_eq!(subs[last].items.len(), 1);
        if pair_count > MAX_QUERY_SUB_GROUPS {
            assert!(
                subs.iter().all(|g| g.key != sid_list[MAX_QUERY_SUB_GROUPS]),
                "overflowing status must not appear in sub_groups"
            );
        }
        Ok(())
    }

    #[test]
    fn query_groups_sub_pair_at_cap_not_truncated() -> TestResult {
        sub_pair_cap_test(MAX_QUERY_SUB_GROUPS, false)
    }

    #[test]
    fn query_groups_sub_pair_over_cap_truncated() -> TestResult {
        sub_pair_cap_test(MAX_QUERY_SUB_GROUPS + 1, true)
    }

    #[test]
    fn favorite_me_counts_and_isolation_across_members() -> TestResult {
        use board_core::filter::{
            Direction, FilterField, FilterOp, Grouping, PredicateClass, QueryOrder,
            ResolvedCondition, ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        use board_store::{CatalogQuery, FacetQuery, FilterQuery, ScopedQueryError, StoreError};

        let workspace = Workspace::new()?;
        let schema = &workspace.schema;
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        workspace.grant_store_access()?;
        let store = conformance_store(&workspace.runtime_config(), schema, None)?;
        let rt = runtime()?;

        let admin_ctx = board_store::WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            idempotency: None,
            now: Timestamp(100),
            surface: None,
            client_session: None,
        };
        let register = |name: &str,
                        seed: u8|
         -> Result<
            (board_core::AgentRef, board_core::TokenDigest),
            Box<dyn std::error::Error>,
        > {
            let digest = board_core::TokenDigest::new([seed; 32]);
            let agent = board_core::AgentRef::from(
                &rt.block_on(store.register_agent(
                    &admin_ctx,
                    serde_json::from_value(serde_json::json!({
                        "name": name,
                        "kind": "agent"
                    }))?,
                    digest,
                ))?
                .value,
            );
            Ok((agent, digest))
        };
        let (alice, alice_tok) = register("fav-alice", 11)?;
        let (bob, _bob_tok) = register("fav-bob", 12)?;
        let (charlie, _charlie_tok) = register("fav-charlie", 13)?;

        let alice_ctx = board_store::WriteCtx {
            actor: board_core::ActorRef::Agent {
                agent: alice.clone(),
                token_digest: alice_tok,
            },
            ..admin_ctx.clone()
        };
        let board = rt
            .block_on(store.create_board(
                &alice_ctx,
                serde_json::from_value(serde_json::json!({
                    "slug": "fav-iso",
                    "name": "Favorite Isolation"
                }))?,
            ))?
            .value
            .board
            .id;
        for other in [&bob, &charlie] {
            rt.block_on(store.add_member(
                &admin_ctx,
                board,
                board_core::AgentLookup::Id(other.id),
                Some(board_core::BoardRole::Member),
            ))?;
        }
        let mut items = Vec::new();
        for title in ["Alpha fav", "Beta fav", "Gamma plain"] {
            let item = rt
                .block_on(store.create_item(
                    &alice_ctx,
                    serde_json::from_value(serde_json::json!({
                        "board": board,
                        "kind": "task",
                        "title": title,
                        "creator_level": "none"
                    }))?,
                    None,
                ))?
                .value
                .item
                .id;
            items.push(item);
        }

        // Seed distinct private favorites for alice (items[0]) and bob (items[1]);
        // charlie has no favorites.
        let mut db = workspace.admin()?;
        db.execute(
            &format!("INSERT INTO {schema}.favorites (agent, item) VALUES ($1, $2), ($3, $4)"),
            &[
                &alice.id.to_string(),
                &items[0].to_string(),
                &bob.id.to_string(),
                &items[1].to_string(),
            ],
        )?;
        drop(db);

        let fav_filter = move |target: board_core::AgentId| -> FilterQuery {
            FilterQuery {
                boards: vec![board],
                kind: board_core::ItemKind::Task,
                filter: ResolvedFilter {
                    all: vec![ResolvedTerm::Condition(ResolvedCondition {
                        field: FilterField::Favorite,
                        key: None,
                        op: FilterOp::Is,
                        values: ResolvedValues::Agents(vec![target]),
                        class: PredicateClass::Server,
                    })],
                },
                order: QueryOrder::Created(Direction::Asc),
                now: Timestamp(200),
            }
        };
        let member_scope = |caller: board_core::AgentId| CatalogQuery {
            boards: None,
            member: Some(caller),
            statuses: false,
            labels: false,
            item_names: std::collections::BTreeSet::new(),
        };

        // Each caller sees only their own favorite count and items.
        for (caller, expected_count, expected_items) in [
            (alice.id, 1_u64, vec![items[0]]),
            (bob.id, 1_u64, vec![items[1]]),
            (charlie.id, 0_u64, vec![]),
        ] {
            let facets = rt.block_on(store.facet_counts_in_scope(
                member_scope(caller),
                Box::new(move |_| {
                    Ok(FacetQuery {
                        query: fav_filter(caller),
                        property: Grouping::Board,
                    })
                }),
            ))?;
            assert_eq!(
                facets.total, expected_count,
                "facet total mismatch for caller"
            );
            let sum: u64 = facets.values.iter().map(|v| v.count).sum();
            assert_eq!(sum, expected_count, "facet sum mismatch for caller");

            let page = rt.block_on(store.query_items_in_scope(
                member_scope(caller),
                Box::new(move |_| Ok(fav_filter(caller))),
                PageRequest::first(),
            ))?;
            let got_ids: Vec<_> = page.items.iter().map(|c| c.id).collect();
            assert_eq!(
                got_ids, expected_items,
                "favorite items mismatch for caller"
            );
        }

        // Cross-member favorite query is rejected by the store guard.
        let bob_id = bob.id;
        let cross_facet = rt.block_on(store.facet_counts_in_scope(
            member_scope(alice.id),
            Box::new(move |_| {
                Ok(FacetQuery {
                    query: fav_filter(bob_id),
                    property: Grouping::Board,
                })
            }),
        ));
        assert!(
            matches!(
                cross_facet,
                Err(ScopedQueryError::Store(StoreError::Invalid(_)))
            ),
            "cross-member favorite facet_counts must be rejected: {cross_facet:?}"
        );
        let cross_query = rt.block_on(store.query_items_in_scope(
            member_scope(alice.id),
            Box::new(move |_| Ok(fav_filter(bob_id))),
            PageRequest::first(),
        ));
        assert!(
            matches!(
                cross_query,
                Err(ScopedQueryError::Store(StoreError::Invalid(_)))
            ),
            "cross-member favorite query_items must be rejected: {cross_query:?}"
        );

        Ok(())
    }

    /// Covers the three PostgreSQL watch-fencing failure paths:
    /// 1. A SQL error inside `read_readers`'s savepoint leaves the enclosing
    ///    write transaction usable and conservatively ends the watch.
    /// 2. A confirmed COMMIT rollback reopens pending watches and leaves
    ///    `redaction.committed` unchanged while settling `finished`.
    /// 3. An uncertain COMMIT outcome conservatively ends pending watches and
    ///    advances `redaction.committed` so buffered readers reload.
    #[test]
    fn watch_fencing_savepoint_rollback_and_uncertain_commit() -> TestResult {
        use board_store::{ItemVisibility, Store, VisibilityScope, WriteCtx};

        let workspace = Workspace::new()?;
        let schema = &workspace.schema;
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        workspace.grant_store_access()?;
        let store =
            board_store_postgres::PgStore::open(&workspace.runtime_config(), NoTls, schema, None)?;
        let rt = runtime()?;

        let admin_ctx = WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            idempotency: None,
            now: Timestamp(100),
            surface: None,
            client_session: None,
        };
        let register =
            |name: &str, seed: u8| -> Result<board_core::AgentRef, Box<dyn std::error::Error>> {
                let digest = board_core::TokenDigest::new([seed; 32]);
                Ok(board_core::AgentRef::from(
                    &rt.block_on(store.register_agent(
                        &admin_ctx,
                        serde_json::from_value(serde_json::json!({
                            "name": name,
                            "kind": "agent"
                        }))?,
                        digest,
                    ))?
                    .value,
                ))
            };
        let alice = register("wf-alice", 21)?;
        let bob = register("wf-bob", 22)?;
        let carol = register("wf-carol", 23)?;
        let alice_ctx = WriteCtx {
            actor: board_core::ActorRef::Agent {
                agent: alice.clone(),
                token_digest: board_core::TokenDigest::new([21; 32]),
            },
            ..admin_ctx.clone()
        };
        let board = rt
            .block_on(store.create_board(
                &alice_ctx,
                serde_json::from_value(serde_json::json!({
                    "slug": "wf-board",
                    "name": "Watch Fence"
                }))?,
            ))?
            .value
            .board
            .id;
        rt.block_on(store.add_member(
            &alice_ctx,
            board,
            board_core::AgentLookup::Id(bob.id),
            Some(board_core::BoardRole::Member),
        ))?;
        let item = rt
            .block_on(store.create_item(
                &alice_ctx,
                serde_json::from_value(serde_json::json!({
                    "board": board,
                    "kind": "task",
                    "title": "Comment host",
                    "creator_level": "none"
                }))?,
                None,
            ))?
            .value
            .item
            .id;
        let c1 = rt
            .block_on(store.add_comment(
                &alice_ctx,
                item,
                board_core::CommentBody::parse("first comment")?,
                board_core::CommentKind::Comment,
                None,
                board_core::input::Precondition::default(),
            ))?
            .value
            .comment
            .id;
        let c2 = rt
            .block_on(store.add_comment(
                &alice_ctx,
                item,
                board_core::CommentBody::parse("second comment")?,
                board_core::CommentKind::Comment,
                None,
                board_core::input::Precondition::default(),
            ))?
            .value
            .comment
            .id;

        // 1. Savepoint recovery in read_readers: SQL error (1/0) inside
        //    Conn::guarded_rows rolls back only the reader read so
        //    remove_member actually commits to PostgreSQL AND falls back
        //    conservatively to None — ending even outsider `carol`'s
        //    PeerLeftSharedBoard watch (which stays open with real readers).
        let carol_watch = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            carol.id,
            vec![],
            ItemVisibility::PeerLeftSharedBoard,
        )))?;
        store.fail_next_watch_reader_query();
        rt.block_on(store.remove_member(
            &alice_ctx,
            board,
            board_core::AgentLookup::Id(bob.id),
            false,
        ))?;
        assert!(
            !carol_watch.is_open(),
            "savepoint fallback to None must conservatively end outsider peer watch"
        );
        assert!(
            rt.block_on(carol_watch.revoked()),
            "savepoint fallback watch must resolve revoked"
        );
        // Verify the write actually persisted (did not silently roll back).
        let bob_memberships = rt.block_on(store.board_memberships(bob.id, &[board]))?;
        assert!(
            bob_memberships.is_empty(),
            "remove_member must persist after savepoint recovery: {bob_memberships:?}"
        );

        // Re-add bob for rollback, uncertain-commit, and watch-kind checks.
        rt.block_on(store.add_member(
            &alice_ctx,
            board,
            board_core::AgentLookup::Id(bob.id),
            Some(board_core::BoardRole::Member),
        ))?;

        // 2. Confirmed COMMIT rollback: watch reopens and redaction.committed
        //    stays unchanged while redaction.finished settles.
        let grant_watch = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            bob.id,
            vec![board],
            ItemVisibility::Items(vec![]),
        )))?;
        store.fail_next_commit_as_rollback();
        assert!(
            rt.block_on(store.remove_member(
                &alice_ctx,
                board,
                board_core::AgentLookup::Id(bob.id),
                false,
            ))
            .is_err()
        );
        assert!(
            grant_watch.is_open(),
            "confirmed rollback must reopen pending grant watch"
        );

        let before_rb = store.redaction_generation();
        store.fail_next_commit_as_rollback();
        assert!(rt.block_on(store.delete_comment(&alice_ctx, c1)).is_err());
        let after_rb = store.redaction_generation();
        assert!(
            after_rb.started > before_rb.started && after_rb.settled(),
            "rollback must settle redaction counters: {before_rb:?} -> {after_rb:?}"
        );
        assert_eq!(
            after_rb.committed, before_rb.committed,
            "confirmed rollback must not advance redaction.committed"
        );

        // 3. Uncertain COMMIT outcome: watch ends conservatively AND
        //    redaction.committed advances so buffered readers reload.
        let uncertain_watch = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            bob.id,
            vec![board],
            ItemVisibility::Items(vec![]),
        )))?;
        store.fail_next_commit_as_uncertain();
        assert!(
            rt.block_on(store.remove_member(
                &alice_ctx,
                board,
                board_core::AgentLookup::Id(bob.id),
                false,
            ))
            .is_err()
        );
        assert!(
            !uncertain_watch.is_open(),
            "uncertain commit must conservatively end grant watch"
        );
        assert!(
            rt.block_on(uncertain_watch.revoked()),
            "uncertain commit watch must resolve revoked"
        );

        let before_unc = store.redaction_generation();
        store.fail_next_commit_as_uncertain();
        assert!(rt.block_on(store.delete_comment(&alice_ctx, c2)).is_err());
        let after_unc = store.redaction_generation();
        assert!(
            after_unc.settled() && after_unc.committed > before_unc.committed,
            "uncertain commit must advance redaction.committed: {before_unc:?} -> {after_unc:?}"
        );

        // 4. WriteReply dependency, Item watch, and Attachment watch coverage.
        //    Re-add bob to `board` (Part 3's uncertain commit persisted remove_member).
        rt.block_on(store.add_member(
            &alice_ctx,
            board,
            board_core::AgentLookup::Id(bob.id),
            Some(board_core::BoardRole::Member),
        ))?;
        let board2 = rt
            .block_on(store.create_board(
                &alice_ctx,
                serde_json::from_value(serde_json::json!({
                    "slug": "wf-board-2",
                    "name": "Watch Fence 2"
                }))?,
            ))?
            .value
            .board
            .id;
        rt.block_on(store.add_member(
            &alice_ctx,
            board2,
            board_core::AgentLookup::Id(bob.id),
            Some(board_core::BoardRole::Member),
        ))?;
        let digest_hex = board_core::Sha256Hex::parse(
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        )?;
        let att_id = rt
            .block_on(store.add_attachment(
                &alice_ctx,
                board_store::NewAttachment {
                    item,
                    comment: Some(c1),
                    blob: board_core::BlobDigest {
                        key: format!("sha256/{digest_hex}"),
                        size: 4,
                        sha256: digest_hex,
                    },
                    name: board_core::AttachmentName::sanitize("proof.txt"),
                    content_type: board_core::ContentType::parse("text/plain")?,
                    quota_bytes: 1_000_000,
                    total_quota_bytes: 10_000_000,
                    if_owner: None,
                    if_board: None,
                },
            ))?
            .value
            .id;

        let write_reply = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            bob.id,
            vec![board],
            ItemVisibility::WriteReply,
        )))?;
        let item_dep = write_reply.dependency(board_store::WriteDependency::Item(item));
        let outsider_write_reply = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            carol.id,
            vec![],
            ItemVisibility::WriteReply,
        )))?;
        let outsider_item_dep =
            outsider_write_reply.dependency(board_store::WriteDependency::Item(item));
        let item_watch = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            bob.id,
            vec![board],
            ItemVisibility::Items(vec![item]),
        )))?;
        let att_watch = rt.block_on(store.watch_visibility(VisibilityScope::Attachment {
            agent: bob.id,
            board,
            item: Some(item),
            attachment: att_id,
        }))?;
        assert!(
            item_dep.is_open()
                && outsider_item_dep.is_open()
                && item_watch.is_open()
                && att_watch.is_open()
        );

        // An item delete takes the reader savepoint before it marks watches or redaction.
        let move_watch = rt.block_on(store.watch_visibility(VisibilityScope::hosted(
            bob.id,
            vec![],
            ItemVisibility::AllItemMoves,
        )))?;
        let bob_ctx = WriteCtx {
            actor: board_core::ActorRef::Agent {
                agent: bob.clone(),
                token_digest: board_core::TokenDigest::new([22; 32]),
            },
            ..admin_ctx
        };
        rt.block_on(store.favorite(&bob_ctx, board_core::ItemRef::Id(item)))?;
        let head = rt.block_on(store.head())?;
        let inbox_head = rt.block_on(store.inbox_head(bob.id))?;
        let mut events = store.feed();
        let mut inbox = store.inbox_feed();
        let generation = store.redaction_generation();
        store.fail_next_watch_reader_rollback();
        let deletion = rt.block_on(store.delete_item(
            &alice_ctx,
            item,
            false,
            false,
            board_core::input::Precondition::default(),
        ));
        assert!(
            matches!(deletion, Err(board_store::StoreError::Internal(text))
                if text == "PostgreSQL error (SQLSTATE 3B001)"),
            "the write must return the savepoint rollback error"
        );
        assert!(rt.block_on(store.get_item(item)).is_ok());
        assert_eq!(rt.block_on(store.head())?, head);
        assert_eq!(rt.block_on(store.inbox_head(bob.id))?, inbox_head);
        assert_eq!(events.drain_ready(1), board_store::DrainStatus::Idle);
        assert_eq!(inbox.drain_ready(1), board_store::DrainStatus::Idle);
        assert!(item_watch.is_open() && att_watch.is_open() && move_watch.is_open());
        assert!(item_dep.is_open() && outsider_item_dep.is_open());
        let after = store.redaction_generation();
        assert!(after.settled());
        assert_eq!(after, generation);

        // Deleting c1 deletes its attachment and ends the attachment watch,
        // without ending the item-move watches.
        rt.block_on(store.delete_comment(&alice_ctx, c1))?;
        assert!(
            !att_watch.is_open() && rt.block_on(att_watch.revoked()),
            "comment delete must end attachment watch"
        );
        assert!(item_watch.is_open() && item_dep.is_open());

        // Moving `item` to `board2` ends member bob's Item watch and WriteReply
        // item dependency, while outsider carol's WriteReply dependency stays open.
        rt.block_on(store.move_item_board(
            &alice_ctx,
            item,
            board2,
            None,
            None,
            None,
            board_core::input::Precondition::default(),
            1_000_000,
        ))?;
        assert!(
            !item_watch.is_open() && rt.block_on(item_watch.revoked()),
            "item board move must end Item watch"
        );
        assert!(
            !item_dep.is_open() && rt.block_on(item_dep.revoked()),
            "item board move must end WriteReply item dependency"
        );
        assert!(
            outsider_item_dep.is_open(),
            "outsider WriteReply item dependency must stay open"
        );

        Ok(())
    }
}

/// PostgreSQL delivery regression tests covering registration with channels,
/// superseded overflow-digest cancellation, malformed channel JSON during
/// maintenance, and NULLS FIRST probe ordering.
mod delivery_r2 {
    use std::sync::Arc;

    use board_core::{
        ActorRef, AgentLookup, AgentPatch, DeliveryChannelRegistration, DeliveryContent, EventBody,
        MessageBody, Timestamp, TokenDigest, input::Precondition,
    };
    use board_store::{
        ChannelExclusion, DeliveryOutcome, SendMessage, Store, StoreError, WriteCtx,
    };
    use board_store_postgres::{PgStore, migrate};
    use postgres::NoTls;

    use super::{
        fixtures::{agent, input},
        graph::{board, task},
        items::{runtime, workspace},
    };
    use crate::{
        fixture::Workspace,
        harness::{TestResult, safe},
    };

    fn exec_channel(tag: &str) -> DeliveryChannelRegistration {
        DeliveryChannelRegistration::Exec {
            argv: vec![format!("/unused/{tag}")],
            cwd: None,
            timeout_secs: 30,
            env: vec![],
            content: DeliveryContent::Notice,
            escalate_to: None,
        }
    }

    fn admin_ctx(now: i64) -> WriteCtx {
        WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(now),
            idempotency: None,
            surface: None,
            client_session: None,
        }
    }

    #[test]
    fn fresh_claim_serves_the_next_due_channel_after_an_unreadable_event() -> TestResult {
        claim_with_unreadable_wait_source("{")
    }

    #[test]
    fn fresh_claim_serves_the_next_due_channel_after_an_unreadable_status_source() -> TestResult {
        let rt = runtime()?;
        for data in ["{", "{}"] {
            let workspace = workspace()?;
            let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
            let mut db = workspace.admin()?;
            let update = format!(
                "UPDATE {}.events SET data=$2 WHERE seq=$1",
                workspace.schema
            );
            rt.block_on(
                board_store::conformance::status_delivery_skips_unreadable_source(&store, |seq| {
                    let seq = i64::try_from(seq.0).map_err(|_| {
                        StoreError::Internal("status event sequence out of range".into())
                    })?;
                    let rows = tokio::task::block_in_place(|| db.execute(&update, &[&seq, &data]))
                        .map_err(|_| StoreError::Internal("set status event data".into()))?;
                    assert_eq!(rows, 1);
                    Ok(())
                }),
            )?;
            let kept: bool = db
                .query_one(
                    &format!("SELECT EXISTS(SELECT 1 FROM {}.events WHERE kind='item_moved' AND data=$1)", workspace.schema),
                    &[&data],
                )
                .and_then(|row| row.try_get(0))
                .map_err(safe("check source event"))?;
            assert!(kept, "the claim keeps source data");
            rt.block_on(store.close())?;
        }
        Ok(())
    }

    #[test]
    fn a_mixed_batch_counts_the_unreadable_delivery_and_sends_after_repair() -> TestResult {
        let workspace = workspace()?;
        let store: Arc<dyn Store> = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let rt = runtime()?;
        let (channel, healthy, event_seq, now) = rt.block_on(async {
            let sender = agent(&store, "mixed-sender", 71).await?;
            let target = agent(&store, "mixed-recipient", 72).await?;
            let target_id = target.actor.id().ok_or("recipient ID required")?;
            let board = board(&store, &sender, "mixed-board").await?;
            store.join_board(&target, board).await?;
            let item = task(&store, &sender, board, "Task").await?;
            store
                .add_subscribers(
                    &sender,
                    item,
                    vec![target_id],
                    Some(board_core::SubscriptionLevel::All),
                    Precondition::default(),
                )
                .await?;
            let channel = store
                .update_agent(
                    &admin_ctx(sender.now.0),
                    target_id,
                    AgentPatch {
                        delivery_channels: Some(vec![exec_channel("mixed")]),
                        ..AgentPatch::default()
                    },
                )
                .await?
                .value
                .delivery_channels
                .into_iter()
                .next()
                .ok_or("channel required")?
                .id;
            let healthy = store
                .send_message(
                    &sender,
                    SendMessage {
                        recipients: vec![target_id],
                        subject: None,
                        body: MessageBody::parse("Ready for review")?,
                        reference: None,
                        urgent: false,
                    },
                )
                .await?
                .value
                .ids
                .first()
                .copied()
                .ok_or("message ID required")?;
            let current = store.get_item(item).await?.value.card.status_id;
            let status = store
                .list_statuses(board, board_core::ItemKind::Task)
                .await?
                .value
                .into_iter()
                .find(|status| status.id != current)
                .ok_or("destination status required")?;
            let to = board_core::input::MoveTo {
                status: status.id,
                position: board_core::input::Position::Bottom,
            };
            let change = store
                .move_item(&sender, item, to, None, Precondition::default())
                .await?;
            let event_seq = change
                .events
                .iter()
                .find(|event| matches!(event.body, EventBody::ItemMoved { .. }))
                .ok_or("status source required")?
                .seq;
            Ok::<_, Box<dyn std::error::Error>>((
                channel,
                healthy,
                i64::try_from(event_seq.0)?,
                sender.now,
            ))
        })?;

        let mut db = workspace.admin()?;
        let schema = &workspace.schema;
        let members = db
            .query(
                &format!(
                    "SELECT d.seq,d.message_id,m.event_seq FROM {schema}.deliveries d \
                     JOIN {schema}.messages m ON m.id=d.message_id \
                     WHERE d.channel_id=$1 ORDER BY d.seq"
                ),
                &[&channel],
            )
            .map_err(safe("read batch members"))?;
        let [first, second] = members.as_slice() else {
            return Err("two delivery rows required".into());
        };
        let first_id: board_core::MessageId = first
            .try_get::<_, &str>(1)
            .map_err(safe("read message ID"))?
            .parse()
            .map_err(|_| "parse message ID")?;
        let damaged_seq: i64 = second.try_get(0).map_err(safe("read delivery sequence"))?;
        let damaged: board_core::MessageId = second
            .try_get::<_, &str>(1)
            .map_err(safe("read status notice ID"))?
            .parse()
            .map_err(|_| "parse status notice ID")?;
        let source: i64 = second
            .try_get(2)
            .map_err(safe("read status event sequence"))?;
        assert!(first_id == healthy, "the healthy message leads");
        assert_eq!(source, event_seq);
        let original: String = db
            .query_one(
                &format!("SELECT data FROM {schema}.events WHERE seq=$1"),
                &[&event_seq],
            )
            .and_then(|row| row.try_get(0))
            .map_err(safe("read source data"))?;
        let update = format!("UPDATE {schema}.events SET data=$2 WHERE seq=$1");
        assert_eq!(
            db.execute(&update, &[&event_seq, &"{"])
                .map_err(safe("set source data"))?,
            1
        );

        let output = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(output.reopen()?)
            .finish();
        let excluded = ChannelExclusion::default();
        tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                assert!(store.claim_delivery(now, &excluded).await?.is_none());
                assert_eq!(store.delivery_skipped().await?, Some(1));
                let first_log = std::fs::read_to_string(output.path())?;
                assert_eq!(
                    first_log
                        .lines()
                        .filter(|line| line.contains("delivery.claim.head_skipped"))
                        .count(),
                    1
                );
                assert!(store.claim_delivery(now, &excluded).await?.is_none());
                assert_eq!(store.delivery_skipped().await?, Some(1));
                TestResult::Ok(())
            })
        })?;
        let marked: bool = db
            .query_one(
                &format!("SELECT EXISTS(SELECT 1 FROM {schema}.settings WHERE key=$1)"),
                &[&format!("delivery.skipped:{damaged_seq}")],
            )
            .and_then(|row| row.try_get(0))
            .map_err(safe("check the skip marker"))?;
        assert!(marked, "the skip marker names the unreadable delivery");
        let text = std::fs::read_to_string(output.path())?;
        let warnings: Vec<_> = text
            .lines()
            .filter(|line| line.contains("delivery.claim.head_skipped"))
            .collect();
        assert_eq!(warnings.len(), 1);
        let delivery_field = format!("delivery_seq={damaged_seq}");
        assert!(
            warnings[0]
                .split_whitespace()
                .any(|field| field == delivery_field)
                && warnings[0].contains(&channel),
            "the warning names the unreadable delivery and its channel"
        );

        assert_eq!(
            db.execute(&update, &[&event_seq, &original])
                .map_err(safe("repair source data"))?,
            1
        );
        rt.block_on(async {
            let batch = store
                .claim_delivery(now, &excluded)
                .await?
                .ok_or("batch required after source repair")?;
            assert!(
                batch.payload.message_ids == [healthy, damaged],
                "the batch keeps both messages in order"
            );
            store
                .finish_delivery_with_failure(&batch, DeliveryOutcome::Delivered, None, now)
                .await?;
            assert_eq!(store.delivery_counts().await?.get("delivered"), Some(&2));
            assert_eq!(store.delivery_skipped().await?, Some(1));
            TestResult::Ok(())
        })
    }

    fn claim_with_unreadable_wait_source(data: &str) -> TestResult {
        let workspace = workspace()?;
        let store: Arc<dyn Store> = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let rt = runtime()?;
        let (seq, healthy, now) = rt.block_on(async {
            let sender = agent(&store, "wait-sender", 71).await?;
            let target = agent(&store, "wait-recipient", 72).await?;
            let target_id = target.actor.id().ok_or("wait recipient ID required")?;
            let healthy = agent(&store, "next-recipient", 73)
                .await?
                .actor
                .id()
                .ok_or("next recipient ID required")?;
            let board = board(&store, &sender, "wait-board").await?;
            store.join_board(&target, board).await?;
            let item = task(&store, &sender, board, "Task").await?;
            for (recipient, channel) in [(target_id, "wait"), (healthy, "next")] {
                store
                    .update_agent(
                        &admin_ctx(sender.now.0),
                        recipient,
                        AgentPatch {
                            delivery_channels: Some(vec![exec_channel(channel)]),
                            ..AgentPatch::default()
                        },
                    )
                    .await?;
            }
            let wait = input(serde_json::json!({"agent": target_id, "question": "Ready?"}))?;
            let change = store
                .set_waiting(&sender, item, wait, Precondition::default())
                .await?;
            let seq = change
                .events
                .iter()
                .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
                .ok_or("source event required")?
                .seq;
            store
                .send_message(
                    &sender,
                    SendMessage {
                        recipients: vec![healthy],
                        subject: None,
                        body: MessageBody::parse("Ready for review")?,
                        reference: None,
                        urgent: false,
                    },
                )
                .await?;
            Ok::<_, Box<dyn std::error::Error>>((i64::try_from(seq.0)?, healthy, sender.now))
        })?;
        let count = workspace
            .admin()?
            .execute(
                &format!(
                    "UPDATE {}.events SET data=$2 WHERE seq=$1",
                    workspace.schema
                ),
                &[&seq, &data],
            )
            .map_err(safe("set event data"))?;
        assert_eq!(count, 1);

        let batch = rt
            .block_on(store.claim_delivery(now, &ChannelExclusion::default()))?
            .ok_or("a due batch is required")?;
        assert_eq!(batch.agent.id, healthy);
        assert_eq!(batch.attempt, 1);
        let kept: bool = workspace
            .admin()?
            .query_one(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {}.events WHERE seq=$1 AND data=$2)",
                    workspace.schema
                ),
                &[&seq, &data],
            )
            .and_then(|row| row.try_get(0))
            .map_err(safe("check source event"))?;
        assert!(kept, "the claim keeps source data");
        Ok(())
    }

    #[test]
    fn register_agent_with_delivery_channels() -> TestResult {
        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
        let rt = runtime()?;

        let mut new_agent: board_core::NewAgent = serde_json::from_value(serde_json::json!({
            "name": "reg-with-chan",
            "kind": "agent"
        }))?;
        new_agent.delivery_channels = vec![exec_channel("reg-chan")];
        let created = rt.block_on(store.register_agent(
            &admin_ctx(100),
            new_agent,
            TokenDigest::new([71; 32]),
        ))?;
        assert_eq!(created.value.delivery_channels.len(), 1);
        let fetched = rt.block_on(store.get_agent(&AgentLookup::Id(created.value.id)))?;
        assert_eq!(fetched.delivery_channels.len(), 1);
        assert_eq!(
            fetched.delivery_channels[0].id,
            created.value.delivery_channels[0].id
        );

        // Non-admin registration with delivery channels must be refused.
        let non_admin = WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&created.value),
                token_digest: TokenDigest::new([71; 32]),
            },
            ..admin_ctx(101)
        };
        let mut forbidden_agent: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({
                "name": "reg-chan-non-admin",
                "kind": "agent"
            }))?;
        forbidden_agent.delivery_channels = vec![exec_channel("denied")];
        let refused = rt.block_on(store.register_agent(
            &non_admin,
            forbidden_agent,
            TokenDigest::new([72; 32]),
        ));
        assert!(
            matches!(refused, Err(StoreError::Invalid(_))),
            "non-admin registration with channels must fail: {refused:?}"
        );
        Ok(())
    }

    #[test]
    fn overflow_digest_supersede_cancels_retrying_delivery() -> TestResult {
        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
        let rt = runtime()?;

        let sender = rt
            .block_on(store.register_agent(
                &admin_ctx(10),
                serde_json::from_value(serde_json::json!({"name": "ov-sender", "kind": "agent"}))?,
                TokenDigest::new([73; 32]),
            ))?
            .value;
        let recip = rt
            .block_on(store.register_agent(
                &admin_ctx(11),
                serde_json::from_value(serde_json::json!({"name": "ov-recip", "kind": "agent"}))?,
                TokenDigest::new([74; 32]),
            ))?
            .value;
        let sender_ctx = |now: i64| WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&sender),
                token_digest: TokenDigest::new([73; 32]),
            },
            ..admin_ctx(now)
        };
        let board = rt
            .block_on(store.create_board(
                &sender_ctx(12),
                serde_json::from_value(serde_json::json!({"slug": "ov-board", "name": "OV"}))?,
            ))?
            .value
            .board
            .id;
        rt.block_on(store.add_member(
            &sender_ctx(13),
            board,
            AgentLookup::Id(recip.id),
            Some(board_core::BoardRole::Member),
        ))?;

        // Reach the 10,000-message regular unread limit so the next notices fold into overflow digests.
        workspace.admin()?.execute(
            &format!(
                "UPDATE {}.agents SET unread_count=10000 WHERE id=$1",
                workspace.schema
            ),
            &[&recip.id.to_string()],
        )?;
        // Configure a delivery channel so only the overflow digests enqueue deliveries.
        rt.block_on(store.update_agent(
            &admin_ctx(100),
            recip.id,
            AgentPatch {
                delivery_channels: Some(vec![exec_channel("ov-ch")]),
                ..AgentPatch::default()
            },
        ))?;

        // First overflow notice creates digest #1 and enqueues its delivery.
        let item1 = rt
            .block_on(store.create_item(
                &sender_ctx(110),
                serde_json::from_value(serde_json::json!({
                    "board": board, "kind": "task", "title": "ov1", "creator_level": "none"
                }))?,
                None,
            ))?
            .value
            .item
            .id;
        rt.block_on(store.set_owner(
            &sender_ctx(111),
            item1,
            board_core::SetOwner {
                owner: Some(recip.id),
                ..board_core::SetOwner::default()
            },
            board_core::input::Precondition::default(),
        ))?;
        let first_batch = rt
            .block_on(store.claim_delivery(Timestamp(120), &ChannelExclusion::default()))?
            .ok_or("first overflow digest delivery missing")?;
        assert_eq!(
            first_batch.payload.messages[0].topic,
            Some(board_core::Topic::Overflow),
            "first batch must carry an overflow digest"
        );
        let wt = Some(board_core::Topic::InboxWarning);
        assert_eq!(first_batch.payload.messages[1].topic, wt);
        // Park digest #1's frozen batch in retrying far in the future.
        rt.block_on(store.finish_delivery(
            &first_batch,
            DeliveryOutcome::Retry {
                next_at: Timestamp(9_000_000),
            },
            Timestamp(125),
        ))?;
        let (mut rc, digest) = (admin_ctx(126), TokenDigest::new([74; 32]));
        rc.actor = ActorRef::Agent {
            agent: (&recip).into(),
            token_digest: digest,
        };
        rt.block_on(store.mark_read(&rc, Some(vec![first_batch.payload.messages[1].id])))?;

        // Second overflow notice supersedes digest #1; its retrying batch must be
        // cancelled so digest #2 is claimable right away without waiting for 9_000_000.
        let item2 = rt
            .block_on(store.create_item(
                &sender_ctx(130),
                serde_json::from_value(serde_json::json!({
                    "board": board, "kind": "task", "title": "ov2", "creator_level": "none"
                }))?,
                None,
            ))?
            .value
            .item
            .id;
        rt.block_on(store.set_owner(
            &sender_ctx(131),
            item2,
            board_core::SetOwner {
                owner: Some(recip.id),
                ..board_core::SetOwner::default()
            },
            board_core::input::Precondition::default(),
        ))?;
        let second_batch = rt
            .block_on(store.claim_delivery(Timestamp(140), &ChannelExclusion::default()))?
            .ok_or("superseding overflow digest blocked by old retrying batch")?;
        assert_ne!(
            second_batch.key, first_batch.key,
            "old retrying batch must be cancelled, not reclaimed"
        );
        assert_eq!(second_batch.payload.messages.len(), 1);
        let q = format!(
            "UPDATE {}.agents SET unread_count=8000 WHERE id=$1",
            workspace.schema
        );
        workspace.admin()?.execute(&q, &[&recip.id.to_string()])?;
        let c = board_core::CommentBody::parse("recross")?;
        let pre = board_core::input::Precondition::default();
        let ck = board_core::CommentKind::Comment;
        rt.block_on(store.add_comment(&sender_ctx(145), item2, c, ck, None, pre))?;
        let mut wf = board_store::InboxFilter::default();
        (wf.topic, wf.unread_only) = (wt, true);
        let pg = rt.block_on(store.list_inbox(recip.id, wf, board_core::PageRequest::first()))?;
        assert_eq!(pg.items.len(), 1);
        Ok(())
    }

    #[test]
    fn maintain_deliveries_survives_malformed_channel_json() -> TestResult {
        maintain_survives_damaged_channel("{bad-json")
    }

    #[test]
    fn maintain_deliveries_survives_an_oversized_channel_timeout() -> TestResult {
        // 18 digits fits bigint, but the lease arithmetic (x 1000) does not.
        maintain_survives_damaged_channel(
            r#"{"kind":"exec","argv":["x"],"timeout_secs":999999999999999999}"#,
        )?;
        // Out of the 1-60 range but small: fall back to the default too.
        maintain_survives_damaged_channel(
            r#"{"kind":"exec","argv":["x"],"timeout_secs":4000000000}"#,
        )
    }

    fn maintain_survives_damaged_channel(payload: &str) -> TestResult {
        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
        let rt = runtime()?;

        let mut damaged_new: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "bad-ch-agent", "kind": "agent"}))?;
        damaged_new.delivery_channels = vec![exec_channel("bad-ch")];
        let damaged = rt
            .block_on(store.register_agent(
                &admin_ctx(10),
                damaged_new,
                TokenDigest::new([75; 32]),
            ))?
            .value;
        let mut healthy_new: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "ok-ch-agent", "kind": "agent"}))?;
        healthy_new.delivery_channels = vec![exec_channel("ok-ch")];
        let healthy = rt
            .block_on(store.register_agent(
                &admin_ctx(11),
                healthy_new,
                TokenDigest::new([76; 32]),
            ))?
            .value;

        let healthy_ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&healthy),
                token_digest: TokenDigest::new([76; 32]),
            },
            ..admin_ctx(12)
        };
        let damaged_ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&damaged),
                token_digest: TokenDigest::new([75; 32]),
            },
            ..admin_ctx(13)
        };
        rt.block_on(store.send_message(
            &healthy_ctx,
            SendMessage {
                recipients: vec![healthy.id],
                subject: None,
                body: MessageBody::parse("healthy lease")?,
                reference: None,
                urgent: false,
            },
        ))?;
        rt.block_on(store.send_message(
            &damaged_ctx,
            SendMessage {
                recipients: vec![damaged.id],
                subject: None,
                body: MessageBody::parse("damaged lease")?,
                reference: None,
                urgent: false,
            },
        ))?;
        // Claim both batches so both are in_flight.
        let b1 = rt
            .block_on(store.claim_delivery(Timestamp(100), &ChannelExclusion::default()))?
            .ok_or("first batch missing")?;
        let ex = ChannelExclusion::from([b1.channel.id.clone()]);
        let b2 = rt
            .block_on(store.claim_delivery(Timestamp(100), &ex))?
            .ok_or("second batch missing")?;
        let healthy_batch = if b1.agent.id == healthy.id { b1 } else { b2 };

        // Corrupt the damaged channel's JSON payload.
        let sql = format!(
            "UPDATE {}.delivery_channels SET data=$2 WHERE id=$1",
            workspace.schema
        );
        workspace
            .admin()?
            .execute(&sql, &[&damaged.delivery_channels[0].id, &payload])?;

        // Maintenance past lease expiry (30s timeout + 60s grace = 90s; +120s for bad-json fallback)
        // must succeed without SQLSTATE 22P02 and reclaim the healthy batch.
        rt.block_on(store.maintain_deliveries(Timestamp(200_000)))?;
        let reclaimed = rt
            .block_on(store.claim_delivery(Timestamp(200_000), &ChannelExclusion::default()))?
            .ok_or("healthy expired batch was not reclaimed")?;
        assert_eq!(reclaimed.key, healthy_batch.key);
        assert_eq!(reclaimed.agent.id, healthy.id);
        Ok(())
    }

    #[test]
    fn claim_probes_orders_null_next_probe_at_first() -> TestResult {
        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
        let rt = runtime()?;

        let mut dated_new: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "probe-dated", "kind": "agent"}))?;
        dated_new.delivery_channels = vec![exec_channel("dated")];
        let dated = rt
            .block_on(store.register_agent(&admin_ctx(10), dated_new, TokenDigest::new([77; 32])))?
            .value;

        let mut null_new: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "probe-null", "kind": "agent"}))?;
        null_new.delivery_channels = vec![exec_channel("null")];
        let null_agent = rt
            .block_on(store.register_agent(&admin_ctx(11), null_new, TokenDigest::new([78; 32])))?
            .value;

        let dated_ch = &dated.delivery_channels[0].id;
        let null_ch = &null_agent.delivery_channels[0].id;
        let mut admin = workspace.admin()?;
        admin.execute(
            &format!(
                "UPDATE {}.delivery_channels SET state='degraded', next_probe_at=50 WHERE id=$1",
                workspace.schema
            ),
            &[dated_ch],
        )?;
        admin.execute(
            &format!(
                "UPDATE {}.delivery_channels SET state='degraded', next_probe_at=NULL WHERE id=$1",
                workspace.schema
            ),
            &[null_ch],
        )?;

        let claimed = rt.block_on(store.claim_channel_probes(Timestamp(100), None, 1))?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(
            claimed[0].channel.id, *null_ch,
            "NULL next_probe_at must be claimed before dated due channels (SQLite NULLS FIRST parity)"
        );
        Ok(())
    }

    #[test]
    fn postgres_milestone_catalog_and_counts() -> TestResult {
        use board_core::{
            BoardSlug, CreatorLevel, Description, ItemFields, ItemKind, ItemTitle, MilestoneName,
            Priority, StatusCategory,
            input::{NewBoard, NewItem, Position},
        };
        use std::sync::Arc;

        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let rt = runtime()?;
        assert!(store.supports_milestones());

        let new_agent: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "pg-ms-cat", "kind": "agent"}))?;
        let agent = rt
            .block_on(store.register_agent(&admin_ctx(100), new_agent, TokenDigest::new([88; 32])))?
            .value;
        let aid = agent.id;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&agent),
                token_digest: TokenDigest::new([88; 32]),
            },
            ..admin_ctx(100)
        };
        let created = rt
            .block_on(store.create_board(
                &ctx,
                NewBoard {
                    slug: BoardSlug::parse("pg-ms-counts")?,
                    name: "PG MS Counts".into(),
                    description: String::new(),
                    instructions: board_core::Instructions::empty(),
                    task_statuses: None,
                    project_statuses: None,
                    icon: None,
                    color: None,
                },
            ))?
            .value;
        let board = created.board.id;
        let active_st = created
            .task_statuses
            .iter()
            .find(|s| s.category == StatusCategory::Active)
            .ok_or("active status")?
            .id;
        let done_st = created
            .task_statuses
            .iter()
            .find(|s| s.category == StatusCategory::Done)
            .ok_or("done status")?
            .id;
        let open_st = created
            .task_statuses
            .iter()
            .find(|s| s.category == StatusCategory::Queued)
            .ok_or("queued status")?
            .id;
        let project = match rt
            .block_on(store.create_item(
                &ctx,
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: Some(CreatorLevel::None),
                    board,
                    kind: ItemKind::Project,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse("Proj Counts")?,
                    description: Description::empty(),
                    status: None,
                    position: Position::Bottom,
                    owner: None,
                    priority: Priority::None,
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: ItemFields::new(),
                    parent: None,
                    dependencies: Vec::new(),
                    key: None,
                },
                None,
            ))?
            .value
            .item
            .id
        {
            board_core::ItemId::Project(id) => id,
            board_core::ItemId::Task(_) => return Err("expected project".into()),
        };
        let ms = rt
            .block_on(store.create_project_milestone(
                &ctx,
                project,
                MilestoneName::parse("Alpha")?,
            ))?
            .value;

        let mut admin = workspace.admin()?;
        let base_num: i32 = 10;
        let bulk_sql = format!(
            "INSERT INTO {s}.items \
             (id,board_id,kind,status_id,number,title,title_fold,description,priority,rank,project_id,\
              milestone_id,version,comment_count,attachment_count,open_deps,dep_count,\
              created_by,created_by_name,created_at,updated_at,status_changed_at,card,data) \
             SELECT 'tsk_bulk' || lpad(g::text, 22, '0'), $1, 'task', \
               CASE WHEN g <= 700 THEN $2 WHEN g <= 1300 THEN $3 ELSE $4 END, \
               $5 + g, 'Bulk', 'bulk', '', 0, 'z' || lpad(g::text, 6, '0'), $6, \
               CASE WHEN g <= 1900 THEN $7 ELSE NULL END, \
               1, 0, 0, 0, 0, $8, 'pg-ms-cat', 100, 100, 100, '{{}}', '{{}}' \
             FROM generate_series(1, 2050) AS g",
            s = workspace.schema
        );
        admin.execute(
            &bulk_sql,
            &[
                &board.to_string(),
                &active_st.to_string(),
                &done_st.to_string(),
                &open_st.to_string(),
                &base_num,
                &project.to_string(),
                &ms.id.to_string(),
                &aid.to_string(),
            ],
        )?;
        let catalog = rt
            .block_on(store.list_project_milestones(project, Some(aid)))?
            .value;
        assert_eq!(catalog.milestones.len(), 1);
        assert_eq!(catalog.milestones[0].counts.scope, 1900);
        assert_eq!(catalog.milestones[0].counts.started, 700);
        assert_eq!(catalog.milestones[0].counts.completed, 600);
        assert_eq!(catalog.unassigned.scope, 150);
        assert_eq!(catalog.unassigned.started, 0);
        assert_eq!(catalog.unassigned.completed, 0);
        Ok(())
    }

    #[test]
    fn postgres_milestone_set_and_projections() -> TestResult {
        use board_core::{
            BoardSlug, CreatorLevel, Description, ItemFields, ItemKind, ItemTitle, MilestoneName,
            PageRequest, Priority,
            input::{NewBoard, NewItem, Position, Precondition},
        };
        use std::sync::Arc;

        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let store = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let rt = runtime()?;
        assert!(store.supports_milestones());

        let now = Timestamp::now().0;
        let new_agent: board_core::NewAgent =
            serde_json::from_value(serde_json::json!({"name": "pg-ms-mention", "kind": "agent"}))?;
        let agent = rt
            .block_on(store.register_agent(&admin_ctx(now), new_agent, TokenDigest::new([89; 32])))?
            .value;
        let aid = agent.id;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: board_core::AgentRef::from(&agent),
                token_digest: TokenDigest::new([89; 32]),
            },
            ..admin_ctx(now)
        };
        let board = rt
            .block_on(store.create_board(
                &ctx,
                NewBoard {
                    slug: BoardSlug::parse("pg-ms-mentions")?,
                    name: "PG MS Mentions".into(),
                    description: String::new(),
                    instructions: board_core::Instructions::empty(),
                    task_statuses: None,
                    project_statuses: None,
                    icon: None,
                    color: None,
                },
            ))?
            .value
            .board
            .id;
        let blank_item = |kind, title: &str| -> Result<NewItem, Box<dyn std::error::Error>> {
            Ok(NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(CreatorLevel::None),
                board,
                kind,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse(title)?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: ItemFields::new(),
                parent: None,
                dependencies: Vec::new(),
                key: None,
            })
        };
        let project = match rt
            .block_on(store.create_item(&ctx, blank_item(ItemKind::Project, "Proj M")?, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Project(id) => id,
            board_core::ItemId::Task(_) => return Err("expected project".into()),
        };
        let ms = rt
            .block_on(store.create_project_milestone(
                &ctx,
                project,
                MilestoneName::parse("Alpha")?,
            ))?
            .value;
        let mut tin = blank_item(ItemKind::Task, "Mention task")?;
        tin.project = Some(project);
        tin.description = Description::parse("Ping @pg-ms-mention")?;
        let task_id = match rt
            .block_on(store.create_item(&ctx, tin, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        let mut dep_in = blank_item(ItemKind::Task, "Dep task")?;
        dep_in.project = Some(project);
        let dep_id = match rt
            .block_on(store.create_item(&ctx, dep_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        rt.block_on(store.set_task_milestone(
            &ctx,
            task_id,
            project,
            Some(ms.id),
            Precondition::default(),
        ))?;
        rt.block_on(store.set_task_milestone(
            &ctx,
            dep_id,
            project,
            Some(ms.id),
            Precondition::default(),
        ))?;
        let check_alpha = |card: &board_core::ItemCard| {
            assert_eq!(
                card.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
                Some((ms.id, "Alpha"))
            );
        };
        let tid = board_core::ItemId::Task(task_id);
        let mentions = rt
            .block_on(store.mentions_of(aid, PageRequest::first()))?
            .items;
        let found = mentions
            .iter()
            .find(|m| m.item.id == tid)
            .ok_or("mentions task")?;
        check_alpha(&found.item);

        let statuses = rt
            .block_on(store.list_statuses(board, ItemKind::Task))?
            .value;
        let active_st = statuses
            .iter()
            .find(|s| s.category == board_core::StatusCategory::Active)
            .ok_or("active status")?
            .id;
        let claimed = rt.block_on(store.claim_item(
            &ctx,
            tid,
            board_core::input::ClaimItem {
                owner: aid,
                to_status: Some(active_st),
                steal: false,
                reopen: false,
                message: None,
            },
            Precondition::default(),
        ))?;
        check_alpha(&claimed.value.item);
        assert!(claimed.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemClaimed { item, .. }
                if item.id == tid && item.milestone.as_deref().map(|m| m.id) == Some(ms.id)
        )));
        let ranked = rt.block_on(store.move_item(
            &ctx,
            tid,
            board_core::input::MoveTo {
                status: active_st,
                position: Position::Top,
            },
            None,
            Precondition::default(),
        ))?;
        check_alpha(&ranked.value.item);
        rt.block_on(store.add_comment_with_options(
            &ctx,
            tid,
            board_core::CommentBody::parse("milestone comment")?,
            board_store::CommentOptions::default(),
        ))?;
        let temp_new: board_core::NewAgent = serde_json::from_value(
            serde_json::json!({"name": "pg-ms-exp", "kind": "agent", "ttl_secs": 60}),
        )?;
        let temp_id = rt
            .block_on(store.register_agent(&admin_ctx(now), temp_new, TokenDigest::new([90; 32])))?
            .value
            .id;
        rt.block_on(store.add_member(&ctx, board, board_core::AgentLookup::Id(temp_id), None))?;

        let waited = rt.block_on(store.set_waiting_single(
            &ctx,
            tid,
            board_core::SetWaiting {
                agent: temp_id,
                question: board_core::WaitingQuestion::parse("ready?")?,
                questions: None,
            },
            false,
            Precondition::default(),
        ))?;
        check_alpha(&waited.value);
        let waiting_found = rt
            .block_on(store.find_items(
                board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                    waiting_on: Some(temp_id),
                    ..Default::default()
                }),
                PageRequest::first(),
            ))?
            .items;
        let wf = waiting_found
            .iter()
            .find(|c| c.id == tid)
            .ok_or("waiting find_items task")?;
        check_alpha(wf);
        let cleared_wait =
            rt.block_on(store.clear_waiting(&ctx, tid, None, Precondition::default()))?;
        check_alpha(&cleared_wait.value);
        let dep_added = rt.block_on(store.update_item(
            &ctx,
            tid,
            board_core::input::ItemPatch {
                add_dependencies: vec![dep_id],
                ..board_core::input::ItemPatch::default()
            },
            Precondition::default(),
        ))?;
        check_alpha(&dep_added.value.item);
        let dep_removed = rt.block_on(store.update_item(
            &ctx,
            tid,
            board_core::input::ItemPatch {
                remove_dependencies: vec![dep_id],
                ..board_core::input::ItemPatch::default()
            },
            Precondition::default(),
        ))?;
        check_alpha(&dep_removed.value.item);
        let released = rt.block_on(store.release_item(
            &ctx,
            tid,
            board_core::input::ReleaseItem {
                to_status: None,
                steal: false,
                message: None,
            },
            Precondition::default(),
        ))?;
        check_alpha(&released.value.item);
        assert!(released.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemReleased { item, .. }
                if item.id == tid && item.milestone.as_deref().map(|m| m.id) == Some(ms.id)
        )));

        rt.block_on(store.set_owner(
            &ctx,
            board_core::ItemId::Task(dep_id),
            board_core::input::SetOwner {
                owner: Some(temp_id),
                steal: false,
                message: None,
            },
            Precondition::default(),
        ))?;
        rt.block_on(store.set_waiting_single(
            &ctx,
            tid,
            board_core::SetWaiting {
                agent: temp_id,
                question: board_core::WaitingQuestion::parse("expiring?")?,
                questions: None,
            },
            false,
            Precondition::default(),
        ))?;
        let expired = rt.block_on(store.expire_agents(&admin_ctx(now + 120_000), 10))?;
        assert!(expired.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemReleased { item, .. }
                if item.id == board_core::ItemId::Task(dep_id)
                    && item.milestone.as_deref().map(|m| (m.id, m.name.as_str()))
                        == Some((ms.id, "Alpha"))
        )));
        assert!(expired.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemUpdated {
                item,
                changes: Some(changes),
                ..
            } if item.id == tid
                && matches!(
                    changes.as_slice(),
                    [board_core::ItemChange::WaitingOn {
                        target_expired: true,
                        ..
                    }]
                )
                && item.milestone.as_deref().map(|m| (m.id, m.name.as_str()))
                    == Some((ms.id, "Alpha"))
        )));

        let mut parent_in = blank_item(ItemKind::Task, "Parent")?;
        parent_in.project = Some(project);
        let parent_id = match rt
            .block_on(store.create_item(&ctx, parent_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        let mut child_in = blank_item(ItemKind::Task, "Child")?;
        child_in.project = Some(project);
        child_in.parent = Some(parent_id);
        let child_id = match rt
            .block_on(store.create_item(&ctx, child_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        rt.block_on(store.update_item(
            &ctx,
            tid,
            board_core::input::ItemPatch {
                add_dependencies: vec![child_id],
                ..board_core::input::ItemPatch::default()
            },
            Precondition::default(),
        ))?;
        rt.block_on(store.mark_duplicate(
            &ctx,
            board_core::ItemId::Task(dep_id),
            board_core::ItemId::Task(child_id),
            board_core::input::MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        ))?;
        let cascaded = rt.block_on(store.delete_item(
            &ctx,
            board_core::ItemId::Task(parent_id),
            true,
            false,
            Precondition::default(),
        ))?;
        assert!(cascaded.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemUpdated { item, .. }
                if item.id == tid
                    && item.milestone.as_deref().map(|m| (m.id, m.name.as_str()))
                        == Some((ms.id, "Alpha"))
        )));
        assert!(cascaded.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::RelationsChanged {
                item_id,
                item: Some(item),
                derived: true,
                ..
            } if *item_id == board_core::ItemId::Task(dep_id)
                && item.milestone.as_deref().map(|m| (m.id, m.name.as_str()))
                    == Some((ms.id, "Alpha"))
        )));

        let mut admin = workspace.admin()?;
        let leaked: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.items \
                     WHERE (card::jsonb ? 'milestone') OR (data::jsonb ? 'milestone')",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        assert_eq!(leaked, 0);

        let milestone_col = |admin: &mut postgres::Client,
                             id: board_core::ItemId|
         -> Result<Option<String>, postgres::Error> {
            Ok(admin
                .query_one(
                    &format!(
                        "SELECT milestone_id FROM {}.items WHERE id=$1",
                        workspace.schema
                    ),
                    &[&id.to_string()],
                )?
                .get(0))
        };
        let proj_exit = match rt
            .block_on(store.create_item(&ctx, blank_item(ItemKind::Project, "ProjExit")?, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Project(id) => id,
            board_core::ItemId::Task(_) => return Err("expected project".into()),
        };
        let keyed_create = WriteCtx {
            idempotency: Some(board_store::Idempotency {
                key: board_core::IdempotencyKey::parse("pg-ms-exit-create")?,
                method: "create_project_milestone".into(),
                fingerprint: board_core::Fingerprint::from_bytes([81; 32]),
            }),
            ..ctx.clone()
        };
        let ms_exit = rt
            .block_on(store.create_project_milestone(
                &keyed_create,
                proj_exit,
                MilestoneName::parse("SecretExitMs")?,
            ))?
            .value;
        let b_exit_dst = rt
            .block_on(store.create_board(
                &ctx,
                NewBoard {
                    slug: BoardSlug::parse("pg-ms-exit-dst")?,
                    name: "PG MS Exit Dst".into(),
                    description: String::new(),
                    instructions: board_core::Instructions::empty(),
                    task_statuses: None,
                    project_statuses: None,
                    icon: None,
                    color: None,
                },
            ))?
            .value
            .board
            .id;
        let mut t_clear_in = blank_item(ItemKind::Task, "ExitClear")?;
        t_clear_in.project = Some(proj_exit);
        let t_clear = match rt
            .block_on(store.create_item(&ctx, t_clear_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        let mut t_mv_in = blank_item(ItemKind::Task, "ExitMove")?;
        t_mv_in.project = Some(proj_exit);
        let t_mv = match rt
            .block_on(store.create_item(&ctx, t_mv_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        let mut t_det_in = blank_item(ItemKind::Task, "ExitDetach")?;
        t_det_in.project = Some(proj_exit);
        let t_det = match rt
            .block_on(store.create_item(&ctx, t_det_in, None))?
            .value
            .item
            .id
        {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        let keyed_set = WriteCtx {
            idempotency: Some(board_store::Idempotency {
                key: board_core::IdempotencyKey::parse("pg-ms-exit-set")?,
                method: "set_task_milestone".into(),
                fingerprint: board_core::Fingerprint::from_bytes([82; 32]),
            }),
            ..ctx.clone()
        };
        for tid_u in [t_clear, t_mv] {
            rt.block_on(store.set_task_milestone(
                &ctx,
                tid_u,
                proj_exit,
                Some(ms_exit.id),
                Precondition::default(),
            ))?;
            assert_eq!(
                milestone_col(&mut admin, board_core::ItemId::Task(tid_u))?.as_deref(),
                Some(ms_exit.id.to_string().as_str())
            );
        }
        rt.block_on(store.set_task_milestone(
            &keyed_set,
            t_det,
            proj_exit,
            Some(ms_exit.id),
            Precondition::default(),
        ))?;
        assert_eq!(
            milestone_col(&mut admin, board_core::ItemId::Task(t_det))?.as_deref(),
            Some(ms_exit.id.to_string().as_str())
        );
        let stored_before: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.idempotency WHERE result LIKE '%SecretExitMs%'",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        assert_eq!(stored_before, 2);
        let ev_before: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.events WHERE data LIKE '%SecretExitMs%'",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        assert!(ev_before >= 2);
        let upd_clear = rt.block_on(store.update_item(
            &ctx,
            board_core::ItemId::Task(t_clear),
            board_core::input::ItemPatch {
                project: Some(None),
                ..board_core::input::ItemPatch::default()
            },
            Precondition::default(),
        ))?;
        assert!(milestone_col(&mut admin, board_core::ItemId::Task(t_clear))?.is_none());
        assert!(matches!(
            &upd_clear.events[0].body,
            board_core::EventBody::ItemUpdated {
                fields,
                changes: Some(changes),
                ..
            } if fields.iter().any(|f| f == "milestone")
                && changes.contains(&board_core::ItemChange::MilestoneId {
                    from: Some(ms_exit.id),
                    to: None,
                })
        ));
        let mv_out = rt.block_on(store.move_item_board(
            &ctx,
            board_core::ItemId::Task(t_mv),
            b_exit_dst,
            None,
            None,
            None,
            Precondition::default(),
            board_core::limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
        ))?;
        assert!(milestone_col(&mut admin, board_core::ItemId::Task(t_mv))?.is_none());
        assert!(mv_out.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemBoardChanged { changes, .. }
                if changes.contains(&board_core::ItemChange::MilestoneId {
                    from: Some(ms_exit.id),
                    to: None,
                })
        )));
        let pdel = rt.block_on(store.delete_item(
            &ctx,
            board_core::ItemId::Project(proj_exit),
            false,
            true,
            Precondition::default(),
        ))?;
        assert!(milestone_col(&mut admin, board_core::ItemId::Task(t_det))?.is_none());
        assert!(pdel.events.iter().any(|ev| matches!(
            &ev.body,
            board_core::EventBody::ItemUpdated {
                item,
                changes: Some(changes),
                ..
            } if item.id == board_core::ItemId::Task(t_det)
                && changes.contains(&board_core::ItemChange::MilestoneId {
                    from: Some(ms_exit.id),
                    to: None,
                })
        )));
        let leaked_ev: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.events WHERE data LIKE '%SecretExitMs%'",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        let leaked_idem: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.idempotency WHERE result LIKE '%SecretExitMs%'",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        let redacted_idem: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.idempotency WHERE result LIKE '%(deleted milestone)%'",
                    workspace.schema
                ),
                &[],
            )?
            .get(0);
        assert_eq!((leaked_ev, leaked_idem, redacted_idem), (0, 0, 2));
        let replayed_create = rt.block_on(store.create_project_milestone(
            &keyed_create,
            proj_exit,
            MilestoneName::parse("SecretExitMs")?,
        ))?;
        assert!(replayed_create.replayed);
        assert_eq!(replayed_create.value.name.as_str(), "(deleted milestone)");
        let replayed_set = rt.block_on(store.set_task_milestone(
            &keyed_set,
            t_det,
            proj_exit,
            Some(ms_exit.id),
            Precondition::default(),
        ))?;
        assert!(replayed_set.replayed);
        assert_eq!(
            replayed_set
                .value
                .milestone
                .as_deref()
                .map(|m| m.name.as_str()),
            Some("(deleted milestone)")
        );

        let ms_batch = rt
            .block_on(store.create_project_milestone(
                &ctx,
                project,
                MilestoneName::parse("BatchDetachMs")?,
            ))?
            .value;
        let mut batch_ids = Vec::with_capacity(135);
        for idx in 0..135 {
            let mut bin = blank_item(ItemKind::Task, &format!("Batch {idx}"))?;
            bin.project = Some(project);
            let b_tid = match rt
                .block_on(store.create_item(&ctx, bin, None))?
                .value
                .item
                .id
            {
                board_core::ItemId::Task(id) => id,
                board_core::ItemId::Project(_) => return Err("expected task".into()),
            };
            rt.block_on(store.set_task_milestone(
                &ctx,
                b_tid,
                project,
                Some(ms_batch.id),
                Precondition::default(),
            ))?;
            batch_ids.push(board_core::ItemId::Task(b_tid));
        }
        batch_ids.sort_by_key(ToString::to_string);
        let detached =
            rt.block_on(store.delete_project_milestone(&ctx, project, ms_batch.id, true))?;
        assert_eq!(detached.events.len(), 136);
        let got_ids: Vec<_> = detached.events[..135]
            .iter()
            .map(|ev| match &ev.body {
                board_core::EventBody::ItemUpdated { item, .. } => item.id,
                other => panic!("expected ItemUpdated, got {other:?}"),
            })
            .collect();
        assert_eq!(got_ids, batch_ids);
        let remaining_ms: i64 = admin
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {}.items WHERE milestone_id=$1",
                    workspace.schema
                ),
                &[&ms_batch.id.to_string()],
            )?
            .get(0);
        assert_eq!(remaining_ms, 0);
        Ok(())
    }

    #[test]
    fn postgres_milestone_two_store_guard_races() -> TestResult {
        use board_core::{
            AgentLookup, BoardSlug, ConflictReason, CreatorLevel, Description, EventBody,
            ItemChange, ItemFields, ItemId, ItemKind, ItemTitle, MilestoneName, Priority,
            input::{NewBoard, NewItem, Position, Precondition},
            limits,
        };
        use board_store::StoreError;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let workspace = Workspace::new()?;
        migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
        workspace.grant_store_access()?;
        let left = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let right = Arc::new(PgStore::open(
            &workspace.runtime_config(),
            NoTls,
            &workspace.schema,
            None,
        )?);
        let schema = workspace.schema.clone();
        let role = workspace
            .runtime_config()
            .get_user()
            .ok_or("runtime user")?
            .to_owned();
        workspace
            .migrator_config()
            .connect(NoTls)?
            .batch_execute(&format!(
                "CREATE FUNCTION {schema}.pause_ms_guard() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN \
                   IF NEW.kind = 'member_left' THEN PERFORM pg_catalog.pg_advisory_xact_lock(7101); \
                   ELSIF NEW.kind = 'item_board_changed' THEN PERFORM pg_catalog.pg_advisory_xact_lock(7102); \
                   ELSIF NEW.kind = 'project_milestone_deleted' THEN PERFORM pg_catalog.pg_advisory_xact_lock(7103); \
                   ELSIF NEW.kind = 'item_deleted' THEN PERFORM pg_catalog.pg_advisory_xact_lock(7104); \
                   ELSIF NEW.kind = 'item_updated' AND NEW.data LIKE '%milestone%' THEN PERFORM pg_catalog.pg_advisory_xact_lock(7105); \
                   END IF; \
                   RETURN NEW; \
                 END $$; \
                 CREATE TRIGGER pause_ms_guard AFTER INSERT ON {schema}.events \
                 FOR EACH ROW EXECUTE FUNCTION {schema}.pause_ms_guard()"
            ))?;

        let locker = Arc::new(Mutex::new(workspace.admin()?));
        let observer = Arc::new(Mutex::new(workspace.admin()?));
        let rt = runtime()?;

        let exec_lock = |client: Arc<Mutex<postgres::Client>>, sql: String| async move {
            tokio::task::spawn_blocking(
                move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                    client
                        .lock()
                        .map_err(|_| "lock poisoned")?
                        .batch_execute(&sql)?;
                    Ok(())
                },
            )
            .await
            .map_err(|e| format!("join error: {e}"))?
            .map_err(|e| e.to_string())
        };
        let wait_lock = |observer: Arc<Mutex<postgres::Client>>, cond: String| async move {
            for _ in 0..200 {
                let obs = Arc::clone(&observer);
                let sql = cond.clone();
                let seen = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                    let mut c = obs.lock().map_err(|_| "lock poisoned".to_owned())?;
                    c.query_one(&sql, &[])
                        .map(|r| r.get::<_, bool>(0))
                        .map_err(|e| e.to_string())
                })
                .await
                .map_err(|e| format!("join error: {e}"))??;
                if seen {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Err(format!("lock condition timed out: {cond}"))
        };

        let run_ordered = |lock_id: i64,
                           first: std::pin::Pin<
            Box<dyn std::future::Future<Output = ()> + Send>,
        >,
                           second: std::pin::Pin<
            Box<dyn std::future::Future<Output = ()> + Send>,
        >| {
            let locker = Arc::clone(&locker);
            let observer = Arc::clone(&observer);
            let role = role.clone();
            async move {
                exec_lock(
                    Arc::clone(&locker),
                    format!("SELECT pg_advisory_lock({lock_id})"),
                )
                .await?;
                let h1 = tokio::spawn(first);
                let adv_sql = format!(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
                     WHERE a.usename = '{role}' AND NOT l.granted \
                       AND l.locktype = 'advisory' AND l.objid = {lock_id})"
                );
                let wait_adv = wait_lock(Arc::clone(&observer), adv_sql).await;
                if let Err(err) = wait_adv {
                    let _ = exec_lock(
                        Arc::clone(&locker),
                        "SELECT pg_advisory_unlock_all()".into(),
                    )
                    .await;
                    let _ = h1.await;
                    return Err(err);
                }
                let h2 = tokio::spawn(second);
                let tx_sql = format!(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
                     WHERE a.usename = '{role}' AND NOT l.granted AND l.locktype = 'transactionid')"
                );
                let wait_tx = wait_lock(Arc::clone(&observer), tx_sql).await;
                let _ = exec_lock(
                    Arc::clone(&locker),
                    format!("SELECT pg_advisory_unlock({lock_id})"),
                )
                .await;
                wait_tx?;
                h1.await.map_err(|e| format!("first join error: {e}"))?;
                h2.await.map_err(|e| format!("second join error: {e}"))?;
                Ok::<(), String>(())
            }
        };

        rt.block_on(async {
            let now = Timestamp::now().0;
            let owner_agent = left
                .register_agent(
                    &admin_ctx(now),
                    serde_json::from_value(
                        serde_json::json!({"name": "pg-2s-owner", "kind": "agent"}),
                    )?,
                    TokenDigest::new([71; 32]),
                )
                .await?
                .value;
            let member_agent = left
                .register_agent(
                    &admin_ctx(now),
                    serde_json::from_value(
                        serde_json::json!({"name": "pg-2s-member", "kind": "agent"}),
                    )?,
                    TokenDigest::new([72; 32]),
                )
                .await?
                .value;
            let member_id = member_agent.id;
            let owner = WriteCtx {
                actor: ActorRef::Agent {
                    agent: board_core::AgentRef::from(&owner_agent),
                    token_digest: TokenDigest::new([71; 32]),
                },
                ..admin_ctx(now)
            };
            let member = WriteCtx {
                actor: ActorRef::Agent {
                    agent: board_core::AgentRef::from(&member_agent),
                    token_digest: TokenDigest::new([72; 32]),
                },
                ..admin_ctx(now)
            };
            let mk_board = |slug: &str| NewBoard {
                slug: BoardSlug::parse(slug).expect("slug"),
                name: slug.into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                task_statuses: None,
                project_statuses: None,
                icon: None,
                color: None,
            };
            let board = left
                .create_board(&owner, mk_board("pg-2s-src"))
                .await?
                .value
                .board
                .id;
            let b_move_target = left
                .create_board(&owner, mk_board("ms-move-target"))
                .await?
                .value
                .board
                .id;
            left.add_member(&owner, board, AgentLookup::Id(member_id), None)
                .await?;
            left.add_member(&owner, b_move_target, AgentLookup::Id(member_id), None)
                .await?;
            let mk_item = |kind, title: &str, project| NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(CreatorLevel::None),
                board,
                kind,
                project,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse(title).expect("title"),
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: ItemFields::new(),
                parent: None,
                dependencies: Vec::new(),
                key: None,
            };
            let proj = match left
                .create_item(&owner, mk_item(ItemKind::Project, "MainProj", None), None)
                .await?
                .value
                .item
                .id
            {
                ItemId::Project(id) => id,
                ItemId::Task(_) => return Err("expected project".into()),
            };
            let mk_task = |store: &Arc<PgStore>, owner: &WriteCtx, title: &str, p| {
                let store = Arc::clone(store);
                let owner = owner.clone();
                let item = mk_item(ItemKind::Task, title, Some(p));
                async move {
                    match store.create_item(&owner, item, None).await?.value.item.id {
                        ItemId::Task(id) => Ok::<_, Box<dyn std::error::Error>>(id),
                        ItemId::Project(_) => Err("expected task".into()),
                    }
                }
            };

            let m_rm = left
                .create_project_milestone(&owner, proj, MilestoneName::parse("MemberRemovalSet")?)
                .await?
                .value;
            let t_rm = mk_task(&left, &owner, "TaskRmSet", proj).await?;
            let rm_out = Arc::new(Mutex::new(None));
            let set_out = Arc::new(Mutex::new(None));
            run_ordered(
                7101,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&rm_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.remove_member(&o, board, AgentLookup::Id(member_id), false)
                                .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_rm,
                                proj,
                                Some(m_rm.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            rm_out.lock().unwrap().take().unwrap()?;
            assert!(matches!(
                set_out.lock().unwrap().take().unwrap(),
                Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
            ));
            assert!(
                left.get_item(ItemId::Task(t_rm))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );
            left.add_member(&owner, board, AgentLookup::Id(member_id), None)
                .await?;

            let set_out = Arc::new(Mutex::new(None));
            let rm_out = Arc::new(Mutex::new(None));
            run_ordered(
                7105,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_rm,
                                proj,
                                Some(m_rm.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&rm_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.remove_member(&o, board, AgentLookup::Id(member_id), false)
                                .await,
                        );
                    })
                },
            )
            .await?;
            let set_w = set_out.lock().unwrap().take().unwrap()?;
            let rm_w = rm_out.lock().unwrap().take().unwrap()?;
            assert!(set_w.events[0].seq < rm_w.events[0].seq);
            assert_eq!(
                left.get_item(ItemId::Task(t_rm))
                    .await?
                    .value
                    .card
                    .milestone
                    .as_deref()
                    .map(|m| m.id),
                Some(m_rm.id)
            );
            left.set_task_milestone(&owner, t_rm, proj, None, Precondition::default())
                .await?;
            left.add_member(&owner, board, AgentLookup::Id(member_id), None)
                .await?;

            let rm_out = Arc::new(Mutex::new(None));
            let del_out = Arc::new(Mutex::new(None));
            run_ordered(
                7101,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&rm_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.remove_member(&o, board, AgentLookup::Id(member_id), false)
                                .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&m, proj, m_rm.id, false).await);
                    })
                },
            )
            .await?;
            rm_out.lock().unwrap().take().unwrap()?;
            assert!(matches!(
                del_out.lock().unwrap().take().unwrap(),
                Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
            ));
            assert!(
                left.list_project_milestones(proj, None)
                    .await?
                    .value
                    .milestones
                    .iter()
                    .any(|r| r.milestone.id == m_rm.id)
            );
            left.add_member(&owner, board, AgentLookup::Id(member_id), None)
                .await?;

            let del_out = Arc::new(Mutex::new(None));
            let rm_out = Arc::new(Mutex::new(None));
            run_ordered(
                7103,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&m, proj, m_rm.id, false).await);
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&rm_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.remove_member(&o, board, AgentLookup::Id(member_id), false)
                                .await,
                        );
                    })
                },
            )
            .await?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            let rm_w = rm_out.lock().unwrap().take().unwrap()?;
            assert!(del_w.events[0].seq < rm_w.events[0].seq);
            assert!(
                !left
                    .list_project_milestones(proj, None)
                    .await?
                    .value
                    .milestones
                    .iter()
                    .any(|r| r.milestone.id == m_rm.id)
            );
            left.add_member(&owner, board, AgentLookup::Id(member_id), None)
                .await?;

            let m_mv = left
                .create_project_milestone(&owner, proj, MilestoneName::parse("MoveSet")?)
                .await?
                .value;
            let t_mv_a = mk_task(&left, &owner, "TaskMoveSet", proj).await?;
            let mv_out = Arc::new(Mutex::new(None));
            let set_out = Arc::new(Mutex::new(None));
            run_ordered(
                7102,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&mv_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.move_item_board(
                                &o,
                                ItemId::Task(t_mv_a),
                                b_move_target,
                                None,
                                None,
                                None,
                                Precondition::default(),
                                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_mv_a,
                                proj,
                                Some(m_mv.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            mv_out.lock().unwrap().take().unwrap()?;
            assert!(matches!(
                set_out.lock().unwrap().take().unwrap(),
                Err(StoreError::Conflict(ConflictReason::TaskProjectChanged))
            ));
            assert!(
                left.get_item(ItemId::Task(t_mv_a))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );

            let t_mv_b = mk_task(&left, &owner, "TaskMoveSetSecond", proj).await?;
            let set_out = Arc::new(Mutex::new(None));
            let mv_out = Arc::new(Mutex::new(None));
            run_ordered(
                7105,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_mv_b,
                                proj,
                                Some(m_mv.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&mv_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.move_item_board(
                                &o,
                                ItemId::Task(t_mv_b),
                                b_move_target,
                                None,
                                None,
                                None,
                                Precondition::default(),
                                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            let set_w = set_out.lock().unwrap().take().unwrap()?;
            let mv_w = mv_out.lock().unwrap().take().unwrap()?;
            assert!(set_w.events[0].seq < mv_w.events[0].seq);
            assert!(mv_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemBoardChanged { changes, .. }
                    if changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_mv.id),
                        to: None,
                    })
            )));
            assert!(
                left.get_item(ItemId::Task(t_mv_b))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );

            let t_mv_del_a = mk_task(&left, &owner, "TaskMoveDelete", proj).await?;
            left.set_task_milestone(
                &owner,
                t_mv_del_a,
                proj,
                Some(m_mv.id),
                Precondition::default(),
            )
            .await?;
            let mv_out = Arc::new(Mutex::new(None));
            let del_out = Arc::new(Mutex::new(None));
            run_ordered(
                7102,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&mv_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.move_item_board(
                                &o,
                                ItemId::Task(t_mv_del_a),
                                b_move_target,
                                None,
                                None,
                                None,
                                Precondition::default(),
                                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&m, proj, m_mv.id, true).await);
                    })
                },
            )
            .await?;
            let mv_w = mv_out.lock().unwrap().take().unwrap()?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            assert!(mv_w.events[0].seq < del_w.events[0].seq);
            assert_eq!(del_w.events.len(), 1);
            assert!(mv_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemBoardChanged { changes, .. }
                    if changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_mv.id),
                        to: None,
                    })
            )));

            let m_mv_b = left
                .create_project_milestone(&owner, proj, MilestoneName::parse("MoveDelete")?)
                .await?
                .value;
            let t_mv_del_b = mk_task(&left, &owner, "TaskMoveDeleteSecond", proj).await?;
            left.set_task_milestone(
                &owner,
                t_mv_del_b,
                proj,
                Some(m_mv_b.id),
                Precondition::default(),
            )
            .await?;
            let del_out = Arc::new(Mutex::new(None));
            let mv_out = Arc::new(Mutex::new(None));
            run_ordered(
                7103,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&m, proj, m_mv_b.id, true).await);
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&mv_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.move_item_board(
                                &o,
                                ItemId::Task(t_mv_del_b),
                                b_move_target,
                                None,
                                None,
                                None,
                                Precondition::default(),
                                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            let mv_w = mv_out.lock().unwrap().take().unwrap()?;
            assert!(del_w.events[0].seq < mv_w.events[0].seq);
            assert_eq!(del_w.events.len(), 2);
            assert!(!mv_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemBoardChanged { changes, .. }
                    if changes.iter().any(|c| matches!(c, ItemChange::MilestoneId { .. }))
            )));

            let m_det_a = left
                .create_project_milestone(&owner, proj, MilestoneName::parse("DetachSet")?)
                .await?
                .value;
            let t_det_a = mk_task(&left, &owner, "TaskDetachSet", proj).await?;
            let del_out = Arc::new(Mutex::new(None));
            let set_out = Arc::new(Mutex::new(None));
            run_ordered(
                7103,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&o, proj, m_det_a.id, true).await);
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_det_a,
                                proj,
                                Some(m_det_a.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            assert_eq!(del_w.events.len(), 1);
            assert!(matches!(
                set_out.lock().unwrap().take().unwrap(),
                Err(StoreError::NotFound { what: "milestone" })
            ));
            assert!(
                left.get_item(ItemId::Task(t_det_a))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );

            let m_det_b = left
                .create_project_milestone(&owner, proj, MilestoneName::parse("DetachSetSecond")?)
                .await?
                .value;
            let set_out = Arc::new(Mutex::new(None));
            let del_out = Arc::new(Mutex::new(None));
            run_ordered(
                7105,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_det_a,
                                proj,
                                Some(m_det_b.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() =
                            Some(s.delete_project_milestone(&o, proj, m_det_b.id, true).await);
                    })
                },
            )
            .await?;
            let set_w = set_out.lock().unwrap().take().unwrap()?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            assert!(set_w.events[0].seq < del_w.events[0].seq);
            assert_eq!(del_w.events.len(), 2);
            assert!(
                left.get_item(ItemId::Task(t_det_a))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );

            let p_det_a = match left
                .create_item(
                    &owner,
                    mk_item(ItemKind::Project, "ProjectDetach", None),
                    None,
                )
                .await?
                .value
                .item
                .id
            {
                ItemId::Project(id) => id,
                ItemId::Task(_) => return Err("expected project".into()),
            };
            let m_pdet_a = left
                .create_project_milestone(&owner, p_det_a, MilestoneName::parse("ProjectDetach")?)
                .await?
                .value;
            let t_pdet_a = mk_task(&left, &owner, "TaskProjectDetach", p_det_a).await?;
            let pdel_out = Arc::new(Mutex::new(None));
            let set_out = Arc::new(Mutex::new(None));
            run_ordered(
                7104,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&pdel_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_item(
                                &o,
                                ItemId::Project(p_det_a),
                                false,
                                true,
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_pdet_a,
                                p_det_a,
                                Some(m_pdet_a.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            pdel_out.lock().unwrap().take().unwrap()?;
            assert!(matches!(
                set_out.lock().unwrap().take().unwrap(),
                Err(StoreError::Conflict(ConflictReason::TaskProjectChanged))
            ));

            let p_det_b = match left
                .create_item(
                    &owner,
                    mk_item(ItemKind::Project, "ProjectDetachSecond", None),
                    None,
                )
                .await?
                .value
                .item
                .id
            {
                ItemId::Project(id) => id,
                ItemId::Task(_) => return Err("expected project".into()),
            };
            let m_pdet_b = left
                .create_project_milestone(&owner, p_det_b, MilestoneName::parse("ProjectDetach")?)
                .await?
                .value;
            let t_pdet_b = mk_task(&left, &owner, "TaskProjectDetachSecond", p_det_b).await?;
            let set_out = Arc::new(Mutex::new(None));
            let pdel_out = Arc::new(Mutex::new(None));
            run_ordered(
                7105,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&set_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.set_task_milestone(
                                &m,
                                t_pdet_b,
                                p_det_b,
                                Some(m_pdet_b.id),
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&pdel_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_item(
                                &o,
                                ItemId::Project(p_det_b),
                                false,
                                true,
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            let set_w = set_out.lock().unwrap().take().unwrap()?;
            let pdel_w = pdel_out.lock().unwrap().take().unwrap()?;
            assert!(set_w.events[0].seq < pdel_w.events[0].seq);
            assert!(pdel_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_pdet_b)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_pdet_b.id),
                        to: None,
                    })
            )));

            let p_dd_a = match left
                .create_item(
                    &owner,
                    mk_item(ItemKind::Project, "ProjectDetachDelete", None),
                    None,
                )
                .await?
                .value
                .item
                .id
            {
                ItemId::Project(id) => id,
                ItemId::Task(_) => return Err("expected project".into()),
            };
            let m_dd_a = left
                .create_project_milestone(
                    &owner,
                    p_dd_a,
                    MilestoneName::parse("ProjectDetachDelete")?,
                )
                .await?
                .value;
            let t_dd_a = mk_task(&left, &owner, "TaskProjectDetachDelete", p_dd_a).await?;
            left.set_task_milestone(
                &owner,
                t_dd_a,
                p_dd_a,
                Some(m_dd_a.id),
                Precondition::default(),
            )
            .await?;
            let pdel_out = Arc::new(Mutex::new(None));
            let del_out = Arc::new(Mutex::new(None));
            run_ordered(
                7104,
                {
                    let (s, o, out) = (Arc::clone(&left), owner.clone(), Arc::clone(&pdel_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_item(
                                &o,
                                ItemId::Project(p_dd_a),
                                false,
                                true,
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
                {
                    let (s, m, out) = (Arc::clone(&right), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_project_milestone(&m, p_dd_a, m_dd_a.id, true)
                                .await,
                        );
                    })
                },
            )
            .await?;
            let pdel_w = pdel_out.lock().unwrap().take().unwrap()?;
            assert!(matches!(
                del_out.lock().unwrap().take().unwrap(),
                Err(StoreError::NotFound { what: "project" })
            ));
            assert!(pdel_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_dd_a)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_dd_a.id),
                        to: None,
                    })
            )));

            let p_dd_b = match left
                .create_item(
                    &owner,
                    mk_item(ItemKind::Project, "ProjectDetachDeleteSecond", None),
                    None,
                )
                .await?
                .value
                .item
                .id
            {
                ItemId::Project(id) => id,
                ItemId::Task(_) => return Err("expected project".into()),
            };
            let m_dd_b = left
                .create_project_milestone(
                    &owner,
                    p_dd_b,
                    MilestoneName::parse("ProjectDetachDelete")?,
                )
                .await?
                .value;
            let t_dd_b = mk_task(&left, &owner, "TaskProjectDetachDeleteSecond", p_dd_b).await?;
            left.set_task_milestone(
                &owner,
                t_dd_b,
                p_dd_b,
                Some(m_dd_b.id),
                Precondition::default(),
            )
            .await?;
            let del_out = Arc::new(Mutex::new(None));
            let pdel_out = Arc::new(Mutex::new(None));
            run_ordered(
                7103,
                {
                    let (s, m, out) = (Arc::clone(&left), member.clone(), Arc::clone(&del_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_project_milestone(&m, p_dd_b, m_dd_b.id, true)
                                .await,
                        );
                    })
                },
                {
                    let (s, o, out) = (Arc::clone(&right), owner.clone(), Arc::clone(&pdel_out));
                    Box::pin(async move {
                        *out.lock().unwrap() = Some(
                            s.delete_item(
                                &o,
                                ItemId::Project(p_dd_b),
                                false,
                                true,
                                Precondition::default(),
                            )
                            .await,
                        );
                    })
                },
            )
            .await?;
            let del_w = del_out.lock().unwrap().take().unwrap()?;
            let pdel_w = pdel_out.lock().unwrap().take().unwrap()?;
            assert!(del_w.events[0].seq < pdel_w.events[0].seq);
            assert!(del_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_dd_b)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_dd_b.id),
                        to: None,
                    })
            )));
            assert!(!pdel_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    changes: Some(changes),
                    ..
                } if changes.iter().any(|c| matches!(c, ItemChange::MilestoneId { .. }))
            )));
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        Ok(())
    }
}
