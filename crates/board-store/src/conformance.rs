//! Backend-neutral storage semantics shared by every store implementation.
//!
//! The exported [`crate::conformance_tests!`] macro creates a separate
//! multi-thread Tokio test per case. Its factory is a zero-argument async
//! expression returning a fresh `Arc<dyn Store>`. The `with_guard` arm accepts
//! `(Arc<dyn Store>, G)` and keeps `G` alive until that case finishes.

use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use board_core::{
    AgentId, BoardId, BoardRef, BoardRole, BoardSlug, ClaimNextOwner, Color, CommentBody,
    CommentKind, ConflictReason, Cursor, Event, EventBody, EventKind, EventTag, Fingerprint,
    IdempotencyKey, ItemId, ItemKey, ItemRef, MoveReason, OwnerFilter, PageRequest, Priority, Seq,
    StatusCategory, StatusId, StatusName, StatusRef, StoreId, TaskId, Timestamp,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, MoveTo, NewBoard, NewItem,
        NewStatus, Position, Precondition, ReleaseItem, SetOwner,
    },
};

use crate::{
    BoardWithStatuses, DeletedKind, EVENT_FEED_CAPACITY, ErasureSource, EventFeed, EventFilter,
    FeedError, Idempotency, ItemCreated, Store, StoreError, WriteCtx,
};

mod urgency;
pub use urgency::delivery_urgency_contract;
mod lanes;
pub use lanes::{
    delivery_lanes_always_immediate_contract, delivery_lanes_contract,
    delivery_lanes_failure_contract, delivery_lanes_order_contract, delivery_lanes_quiet_contract,
    delivery_lanes_race_contract,
};
mod hosted_notices;
pub use hosted_notices::{
    hosted_delivery_notice_text_contract, hosted_delivery_retry_scope_contract,
    hosted_delivery_scope_contract, hosted_delivery_watch_contract,
    hosted_duplicate_summary_contract, hosted_inbox_board_filter_contract,
    hosted_inbox_scope_contract, hosted_new_comment_notice_grant_contract,
    hosted_notice_scope_contract, hosted_wait_delivery_retry_contract,
    rolled_back_board_deletion_preserves_grants_and_private_cursors,
    status_delivery_skips_unreadable_source, wait_delivery_source_deletion_contract,
};
mod delivery;
pub use delivery::{
    delivery_batch_cap_contract, delivery_degrade_escalation_contract,
    delivery_escalate_to_validation_contract, delivery_exclusion_contract,
    delivery_exclusion_lift_contract, delivery_hook_ack_race_contract, delivery_hook_contract,
    delivery_last_delivery_contract, delivery_last_error_contract,
    delivery_lease_reclaim_notice_contract, delivery_lease_renewal_contract,
    delivery_one_pass_reclaims_two_expired_batches, delivery_outbox_contract,
    delivery_probe_claim_race_contract, delivery_probe_schedule_contract,
    delivery_quiet_window_contract, delivery_reclaim_disable_contract,
    delivery_recovery_drain_contract, delivery_recovery_rearm_contract, delivery_repoint_contract,
    delivery_wait_accounting_contract,
};
mod activity;
pub use activity::{
    disable_agent_releases_owned_items_contract, heartbeat_idempotency_contract,
    heartbeat_steal_race_contract, owner_activity_list_contract, owner_activity_queries_contract,
    owner_activity_refresh_contract, write_surface_contract,
};
mod attachments;
pub use attachments::{
    attachment_comment_limit_contract, attachment_crud_contract, attachment_idempotency_contract,
    attachment_if_board_contract, attachment_key_contract, attachment_owner_activity_contract,
    attachment_permissions_contract, attachment_quota_contract,
    attachment_quota_race_and_backup_contract, attachment_storage_full_contract,
    attachment_total_usage_contract, attachment_usage_contract, fixture_blob_digest,
    hosted_delete_replay_after_parent_delete_contract, idempotency_method_contract,
};
mod comment_edits;
pub use comment_edits::{
    comment_delete_contract, comment_edit_contract, comment_edit_participants_contract,
    comment_edit_without_delete_contract, comment_edit_without_inbox_contract,
    comment_reactions_contract, comment_reactions_without_inbox_contract,
    comment_threads_without_inbox_contract, commit_generation_contract,
};
mod item_redaction;
pub use item_redaction::{
    board_delete_redaction_contract, delete_blob_erasure_contract,
    item_delete_former_canonical_contract, item_delete_purged_summary_contract,
    item_delete_quote_contract, item_delete_quote_subject_contract, item_delete_redaction_contract,
};
mod favorites;
pub use favorites::{board_delete_favorites_contract, favorites_contract};
mod milestones;
pub use milestones::{
    milestone_assignment_and_delete_contract, milestone_assignment_and_delete_contract_for,
    milestone_catalog_contract, milestone_exit_and_redaction_contract,
    run_milestone_catalog_contract, run_milestone_set_contract,
};
mod inbox;
pub use inbox::{
    comment_threads_contract, inbox_board_access_contract, inbox_board_access_local_contract,
    inbox_direct_contract, inbox_keyed_replay_and_settings_patch_contract,
    inbox_notifications_contract, inbox_overflow_contract, inbox_races_contract,
    inbox_retention_horizon_contract, send_message_expired_recipient_contract,
    settings_patch_contract, structured_wait_answer_race_contract, structured_wait_contract,
    wait_answered_comment_delete_contract, wait_lookup_ignores_custom_field_contract,
    wait_reactivate_attachment_context_board_contract, wait_reactivate_concurrency_contract,
    wait_reactivate_contract, wait_reactivate_duplicate_active_contract,
    wait_reactivate_stored_text_contract, wait_target_expired_concurrency_contract,
    wait_target_expired_contract, wait_target_expired_delivery_contract,
    wait_target_expired_stored_text_contract, waiting_on_contract,
};
pub use inbox::{
    multi_wait_concurrency_contract, multi_wait_contract, multi_wait_duplicate_contract,
};
mod history;
pub use history::{
    activity_filters_refused_for_members, activity_hosted_grant_first_contract,
    activity_paging_filters_and_scope_contract, description_revisions_contract,
    history_keyed_replay_race_contract, item_change_values_contract,
    item_history_since_cursor_contract, optional_history_fields_compatibility_contract,
    owner_and_subscriber_history_contract, project_activity_history_contract,
};
mod due;
pub use due::{due_move_board_contract, due_write_contract};
mod estimates;
pub use estimates::{
    estimate_move_board_contract, estimate_scale_contract, estimate_scale_race_contract,
    estimate_write_contract,
};
mod boards_items;
pub use boards_items::{
    atomic_key_replay_contract, board_alias_release_contract, board_aliases_contract,
    board_move_policy_contract, board_roles_admin_operations_contract,
    board_roles_last_admin_contract, bounds_contract, claim_next_filters_contract,
    expired_item_owner_release_contract, hosted_existing_key_replay_contract,
    hosted_keyed_board_delete_replay_contract, hosted_keyed_create_retry_contract,
    hosted_keyed_item_delete_replay_contract, hosted_retained_owner_claim_contract,
    hosted_retry_of_local_write_contract, label_catalog_contract,
    label_membership_counter_races_contract, labels_contract, member_item_statuses_contract,
    membership_ownership_contract, projects_messages_instructions_contract,
    released_alias_keyed_retry_contract, status_category_completion_contract,
    unresolved_mentions_contract,
};
mod board_watches;
pub use board_watches::{
    admin_on_behalf_of_event_and_self_notice_contract, board_watch_create_race_contract,
    board_watch_deduplication_contract, board_watch_expiry_boundary_contract,
    board_watch_levels_and_membership_contract, board_watch_membership_cleanup_contract,
};
mod agents;
pub use agents::{
    agents_contract, agents_sharing_a_board_contract, delegate_expiry_contract,
    identity_attribution_contract, list_boards_member_filter_contract, member_board_reads_contract,
    shared_board_members_contract, stale_credential_writes_contract, write_time_expiry_contract,
};
mod unified;
pub use unified::unified_column_contract;
mod query;
pub use query::{
    filter_catalog_contract, filter_catalog_without_queries_contract, query_items_filter_contract,
    query_items_filter_with_comment_mentions_contract, query_items_filter_without_groups_contract,
    query_items_order_contract, query_items_small_set_contract,
};
mod group;
pub use group::{
    facet_counts_contract, grouped_paging_change_contract, grouped_scope_snapshot_contract,
    query_groups_contract,
};
mod newest_first;
pub use newest_first::newest_first_contract;
mod stats;
pub use stats::{stats_contract, stats_member_scoping_contract};
mod title_search;
pub use title_search::title_search_contract;
mod regressions;
pub use regressions::{item_page_status_anchor_contract, move_rerank_old_rank_contract};
mod child_counters;
pub use child_counters::open_child_count_contract;
mod races;
pub use races::{
    comment_edit_races_contract, comment_thread_races_contract, move_board_races_contract,
    open_child_count_races_contract, precondition_and_retry_races_contract,
    query_items_paging_race_contract, query_items_paging_race_without_delete_contract,
    query_items_scope_snapshot_contract, snapshot_read_race_contract, wait_identity_contract,
};
mod move_board;
pub use move_board::{
    WaitContextMoveFixture, assert_orphaned_duplicate_move_contract,
    assert_wait_context_attachment_positives, assert_wait_context_sibling_refusal,
    move_board_dependencies_and_quota_contract, move_board_duplicate_cards_contract,
    move_board_hosted_enrollment_contract, move_board_identity_aliases_history_contract,
    move_board_member_limit_contract, move_board_people_notifications_contract,
    move_board_permissions_contract, move_board_status_associations_contract,
    move_board_wait_context_attachment_contract,
};
mod pull_requests;
pub use pull_requests::{
    pull_request_add_race_contract, pull_request_mutations_contract, pull_request_search_contract,
    waiting_on_search_contract,
};
mod event_scope;
pub use event_scope::event_scope_scenario;
mod updates;
pub use updates::item_patch_and_timestamps_contract;
mod dependencies;
pub use dependencies::{
    claim_next_dependencies_contract, cross_board_dependency_contract,
    cross_board_dependency_recount_contract, dependencies_contract,
    dependency_counter_maintenance_contract, dependency_counter_transitions_contract,
    dependency_cycle_race_contract, dependency_notifications_contract,
    duplicate_repoint_large_closure_contract, hosted_dependent_capacity_contract,
    member_history_dependency_counts_contract,
};
mod ownership;
pub use ownership::{
    done_claim_reopen_contract, if_owner_handoff_race_contract, owner_preconditions_contract,
    owner_transitions_and_release_contract, set_owner_to_self_race_contract,
};
mod mentions;
pub use mentions::{
    creator_subscription_contract, mentions_caps_changes_and_mentioners_contract,
    mentions_concurrent_subscriber_limit_contract, mentions_notice_routing_and_hourly_cap_contract,
    mentions_pair_rate_limit_and_replay_contract, mentions_rate_limited_comment_fallback_contract,
    mentions_resolution_bounds_contract, mentions_side_effects_and_current_search_contract,
};
mod relations;
pub use relations::{
    duplicate_dependency_repoint_contract, duplicate_dependency_repoint_without_inbox_contract,
    duplicate_mark_and_reopen_contract, duplicate_permission_and_races_contract,
    duplicate_replacement_and_deletion_contract, duplicate_status_role_contract,
    related_items_contract,
};
mod resolve_refs;
pub use resolve_refs::{resolve_items_contract, resolve_items_without_delete_contract};
mod wiki;
pub use wiki::{
    wiki_append_contract, wiki_board_delete_contract, wiki_board_delete_expiry_contract,
    wiki_revision_byte_limits_contract, wiki_revision_expiry_contract,
    wiki_revision_keyed_replay_contract, wiki_revision_rollback_contract,
};

type CaseResult<T = ()> = Result<T, StoreError>;

async fn owner(store: &dyn Store, name: &str) -> CaseResult<AgentId> {
    context_as(store, name, 1)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)
}

fn task_id(id: ItemId) -> CaseResult<TaskId> {
    match id {
        ItemId::Task(id) => Ok(id),
        ItemId::Project(_) => Err(StoreError::Invalid("task fixture expected".into())),
    }
}

async fn context(store: &dyn Store, now: i64) -> CaseResult<WriteCtx> {
    context_as(store, "board-store-conformance", now).await
}

async fn context_as(store: &dyn Store, name: &str, now: i64) -> CaseResult<WriteCtx> {
    use board_core::{
        ActorRef, AgentKind, AgentLookup, AgentName, AgentRef, NewAgent, TokenDigest,
    };
    let name = AgentName::parse(&name.replace(':', "-"))?;
    let token_digest = TokenDigest::new({
        let mut bytes = [0; 32];
        for (i, b) in name.as_str().bytes().enumerate() {
            bytes[i % 32] ^= b;
        }
        bytes
    });
    let reference = AgentLookup::Name(name.clone());
    let agent = match store.get_agent(&reference).await {
        Ok(a) => a,
        Err(StoreError::NotFound { .. }) => {
            let admin = WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(now),
                idempotency: None,
                surface: None,
                client_session: None,
            };
            match store
                .register_agent(
                    &admin,
                    NewAgent {
                        name: name.clone(),
                        parent: None,
                        ttl_secs: None,
                        kind: AgentKind::Agent,
                        display_name: None,
                        harness: None,
                        harness_ref: None,
                        delivery_channels: Vec::new(),
                    },
                    token_digest,
                )
                .await
            {
                Ok(w) => w.value,
                Err(StoreError::Conflict(ConflictReason::NameTaken)) => {
                    store.get_agent(&reference).await?
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: agent.id,
                name: agent.name,
                presence: None,
            },
            token_digest,
        },
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    })
}

async fn context_with_idempotency(
    store: &dyn Store,
    now: i64,
    key: &str,
    method: &str,
    fingerprint: Fingerprint,
) -> CaseResult<WriteCtx> {
    let mut ctx = context(store, now).await?;
    ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse(key)?,
        method: method.to_owned(),
        fingerprint,
    });
    Ok(ctx)
}

fn status_input(name: &str, category: StatusCategory) -> CaseResult<NewStatus> {
    Ok(NewStatus {
        name: StatusName::parse(name)?,
        category,
        color: None,
    })
}

fn board_input(slug: &str, statuses: Option<Vec<NewStatus>>) -> CaseResult<NewBoard> {
    Ok(NewBoard {
        slug: BoardSlug::parse(slug)?,
        name: slug.to_owned(),
        description: String::new(),
        icon: None,
        color: None,
        task_statuses: statuses,
        project_statuses: None,
        instructions: board_core::Instructions::empty(),
    })
}

fn item_input(
    board: BoardId,
    status: Option<StatusId>,
    title: &str,
    position: Position,
    parent: Option<TaskId>,
    key: Option<&str>,
) -> CaseResult<NewItem> {
    Ok(NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        // The cases predate creator subscriptions and count subscribers and
        // notices exactly; `creator_subscription_contract` covers the default.
        creator_level: Some(board_core::CreatorLevel::None),
        pull_requests: Vec::new(),
        board,
        kind: board_core::ItemKind::Task,
        project: None,
        subscribers: vec![],
        create_missing: true,
        title: board_core::ItemTitle::parse(title)?,
        description: board_core::Description::empty(),
        status,
        position,
        owner: None,
        priority: Priority::None,
        labels: Vec::new(),
        links: Vec::new(),
        fields: BTreeMap::new(),
        parent,
        key: key.map(ItemKey::parse).transpose()?,
        dependencies: Vec::new(),
    })
}

/// Seeds a plain project and a styled project with a retained create result.
pub async fn fixture_project_appearance(store: &dyn Store) -> CaseResult<(WriteCtx, ItemId)> {
    let ctx = context(store, 10).await?;
    let board = store
        .create_board(&ctx, board_input("appearance", None)?)
        .await?
        .value
        .board
        .id;
    let mut project = item_input(board, None, "Plain", Position::Bottom, None, None)?;
    project.kind = board_core::ItemKind::Project;
    store.create_item(&ctx, project.clone(), None).await?;
    project.title = board_core::ItemTitle::parse("Styled")?;
    project.appearance.icon = Some("folder".into());
    project.appearance.color = Some(Color::parse("#112233")?);
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("styled-project")?,
            method: "create_item".into(),
            fingerprint: Fingerprint::from_bytes([3; 32]),
        }),
        ..ctx.clone()
    };
    let styled = store.create_item(&keyed, project, None).await?;
    Ok((ctx, styled.value.item.id))
}

/// Clears both project appearance fields with a normal store update.
pub async fn clear_fixture_project_appearance(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
) -> CaseResult {
    let patch = ItemPatch {
        appearance: board_core::appearance::ProjectAppearancePatch {
            icon: Some(None),
            color: Some(None),
        },
        ..ItemPatch::default()
    };
    store
        .update_item(ctx, item, patch, Precondition::default())
        .await?;
    Ok(())
}

async fn make_board(store: &Arc<dyn Store>, slug: &str, now: i64) -> CaseResult<BoardWithStatuses> {
    Ok(store
        .create_board(
            &context(store.as_ref(), now).await?,
            board_input(slug, None)?,
        )
        .await?
        .value)
}

async fn make_item(
    store: &Arc<dyn Store>,
    board: BoardId,
    status: Option<StatusId>,
    title: &str,
    now: i64,
) -> CaseResult<ItemCreated> {
    store
        .create_item(
            &context(store.as_ref(), now).await?,
            item_input(board, status, title, Position::default(), None, None)?,
            None,
        )
        .await
        .map(|written| written.value)
}

fn item_query(board: BoardId, status: Option<StatusId>) -> ItemQuery {
    ItemQuery {
        pull_request: None,
        repo: None,
        board,
        kind: board_core::ItemKind::Task,
        project: None,
        subscriber: None,
        status,
        owner: OwnerFilter::Any,
        label: None,
        parent: None,
        active_before: None,
        owner_state: None,
        sort: board_core::ItemSort::Rank,
        blocked: None,
        fields: Vec::new(),
    }
}

/// Checks board creation, default statuses, board/status updates, ordering,
/// name and slug conflicts, status bounds, and last-status protection.
#[doc(hidden)]
pub async fn board_status_contract(store: Arc<dyn Store>) -> CaseResult {
    let created = store
        .create_board(
            &context(store.as_ref(), 100).await?,
            board_input("conformance", None)?,
        )
        .await?;
    let board = created.value;
    let expected = [
        ("Backlog", StatusCategory::Backlog),
        ("Queued", StatusCategory::Queued),
        ("In Progress", StatusCategory::Active),
        ("In Review", StatusCategory::Review),
        ("Blocked", StatusCategory::Blocked),
        ("Done", StatusCategory::Done),
    ];
    assert_eq!(board.task_statuses.len(), expected.len());
    for (index, (name, category)) in expected.into_iter().enumerate() {
        let status = &board.task_statuses[index];
        assert_eq!(status.name.as_str(), name);
        assert_eq!(status.category, category);
        assert_eq!(status.position, u32::try_from(index).unwrap_or(u32::MAX));
    }
    assert!(matches!(
        store
            .create_board(
                &context(store.as_ref(), 101).await?,
                board_input("conformance", None)?
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::SlugTaken))
    ));

    let board_snapshot = store.get_board(board.board.id).await?;
    assert_eq!(board_snapshot.value, board);
    store.check_cursor(&board_snapshot.cursor).await?;
    let renamed = store
        .update_board(
            &context(store.as_ref(), 102).await?,
            board.board.id,
            BoardPatch {
                name: Some("Conformance Board".to_owned()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(renamed.value.board.name, "Conformance Board");
    assert_eq!(renamed.value.board.version, board.board.version + 1);
    assert_eq!(renamed.value.board.updated_at, Timestamp(102));
    let no_op = store
        .update_board(
            &context(store.as_ref(), 103).await?,
            board.board.id,
            BoardPatch::default(),
        )
        .await?;
    assert_eq!(no_op.events.len(), 0);
    assert_eq!(no_op.value.board.version, renamed.value.board.version);
    assert_eq!(no_op.cursor, store.head().await?);

    assert_eq!(renamed.value.task_statuses, board.task_statuses);
    assert_eq!(no_op.value.task_statuses, board.task_statuses);

    let backlog = board.task_statuses[0].id;
    let inserted = store
        .create_status(
            &context(store.as_ref(), 104).await?,
            board.board.id,
            board_core::ItemKind::Task,
            status_input("Planning", StatusCategory::Queued)?,
            Some(backlog),
        )
        .await?;
    assert_eq!(inserted.value.position, 1);
    assert!(matches!(
        store
            .create_status(
                &context(store.as_ref(), 105).await?,
                board.board.id,
                board_core::ItemKind::Task,
                status_input("planning", StatusCategory::Review)?,
                None
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    // Names fold ASCII letters only (SQLite NOCASE): both of these exist.
    for name in ["\u{fc}ber", "\u{dc}ber"] {
        store
            .create_status(
                &context(store.as_ref(), 105).await?,
                board.board.id,
                board_core::ItemKind::Task,
                status_input(name, StatusCategory::Review)?,
                None,
            )
            .await?;
    }
    let updated = store
        .update_status(
            &context(store.as_ref(), 106).await?,
            inserted.value.id,
            board_core::input::StatusPatch {
                name: Some(StatusName::parse("Ready for Planning")?),
                category: Some(StatusCategory::Backlog),
                color: Some(Some(Color::parse("#abc")?)),
            },
        )
        .await?;
    assert_eq!(updated.value.name.as_str(), "Ready for Planning");
    assert_eq!(updated.value.category, StatusCategory::Backlog);
    assert_eq!(
        updated.value.color.as_ref().map(Color::as_str),
        Some("#abc")
    );
    let status_snapshot = store
        .list_statuses(board.board.id, board_core::ItemKind::Task)
        .await?;
    store.check_cursor(&status_snapshot.cursor).await?;
    assert_eq!(status_snapshot.value[1], updated.value);

    let mut reordered_ids: Vec<_> = status_snapshot.value.iter().map(|s| s.id).collect();
    reordered_ids.reverse();
    let reordered = store
        .reorder_statuses(
            &context(store.as_ref(), 107).await?,
            board.board.id,
            board_core::ItemKind::Task,
            reordered_ids.clone(),
        )
        .await?;
    assert_eq!(
        reordered.value.iter().map(|s| s.id).collect::<Vec<_>>(),
        reordered_ids
    );
    assert!(matches!(
        reordered.events.last().map(|event| event.body.kind()),
        Some(EventKind::StatusesReordered)
    ));
    let reorder_noop = store
        .reorder_statuses(
            &context(store.as_ref(), 108).await?,
            board.board.id,
            board_core::ItemKind::Task,
            reordered_ids,
        )
        .await?;
    assert_eq!(reorder_noop.events.len(), 0);

    let one_status = store
        .create_board(
            &context(store.as_ref(), 109).await?,
            board_input(
                "one-status",
                Some(vec![status_input("Only", StatusCategory::Done)?]),
            )?,
        )
        .await?
        .value;
    assert!(matches!(
        store
            .delete_status(
                &context(store.as_ref(), 110).await?,
                one_status.task_statuses[0].id,
                None
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::LastStatus))
    ));

    let maximum = (0..32)
        .map(|index| status_input(&format!("column-{index}"), StatusCategory::Queued))
        .collect::<CaseResult<Vec<_>>>()?;
    let full = store
        .create_board(
            &context(store.as_ref(), 111).await?,
            board_input("thirty-two", Some(maximum))?,
        )
        .await?
        .value;
    assert_eq!(full.task_statuses.len(), 32);
    assert!(matches!(
        store
            .create_status(
                &context(store.as_ref(), 112).await?,
                full.board.id,
                board_core::ItemKind::Task,
                status_input("column-33", StatusCategory::Queued)?,
                None
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    Ok(())
}

/// Checks item creation, item-key idempotency, reference resolution,
/// optimistic preconditions, claims, releases, and effective/no-op updates.
#[doc(hidden)]
pub async fn item_key_precondition_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "item-contract", 300).await?;
    let backlog = board.task_statuses[0].id;
    let queued = board.task_statuses[1].id;
    let active = board.task_statuses[2].id;
    let key_fingerprint = Fingerprint::from_bytes([7; 32]);
    let request = item_input(
        board.board.id,
        None,
        "Original keyed title",
        Position::default(),
        None,
        Some("fanout/one"),
    )?;
    let created = store
        .create_item(
            &context(store.as_ref(), 301).await?,
            request.clone(),
            Some(key_fingerprint.clone()),
        )
        .await?;
    assert!(created.value.created);
    assert_eq!(created.value.item.status_id, backlog);
    assert_eq!(created.value.item.version, 1);
    assert!(matches!(
        created.events.last().map(|event| event.body.kind()),
        Some(EventKind::ItemCreated)
    ));

    let by_id = store
        .resolve_item(&ItemRef::Id(created.value.item.id))
        .await?;
    assert_eq!(by_id, created.value.item.id);
    let board_ref = BoardRef::Slug(BoardSlug::parse("item-contract")?);
    assert_eq!(store.resolve_board(&board_ref).await?, board.board.id);
    assert_eq!(
        store.resolve_board(&BoardRef::Id(board.board.id)).await?,
        board.board.id
    );
    assert_eq!(
        store
            .resolve_status(
                board.board.id,
                board_core::ItemKind::Task,
                &StatusRef::Name(StatusName::parse("backlog")?)
            )
            .await?,
        backlog
    );
    assert_eq!(
        store
            .resolve_item(&ItemRef::Number(
                board_ref.clone(),
                created.value.item.number,
            ))
            .await?,
        created.value.item.id
    );
    assert_eq!(
        store
            .resolve_item(&ItemRef::Key(board_ref, ItemKey::parse("fanout/one")?,))
            .await?,
        created.value.item.id
    );
    let detail = store.get_item(created.value.item.id).await?;
    store.check_cursor(&detail.cursor).await?;
    assert_eq!(detail.value.card, created.value.item);

    let status_mismatch = store
        .move_item(
            &context(store.as_ref(), 302).await?,
            created.value.item.id,
            MoveTo {
                status: queued,
                position: Position::default(),
            },
            None,
            Precondition {
                if_version: Some(1),
                if_status: Some(queued),
                ..Precondition::default()
            },
        )
        .await;
    assert!(matches!(
        status_mismatch,
        Err(StoreError::Conflict(ConflictReason::StatusMismatch {
            current_status
        })) if current_status == backlog
    ));
    let moved = store
        .move_item(
            &context(store.as_ref(), 303).await?,
            created.value.item.id,
            MoveTo {
                status: queued,
                position: Position::default(),
            },
            None,
            Precondition {
                if_version: Some(1),
                if_status: Some(backlog),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(moved.value.status_id, queued);
    assert_eq!(moved.value.version, 2);
    assert!(matches!(
        store
            .move_item(
                &context(store.as_ref(), 304).await?,
                created.value.item.id,
                MoveTo {
                    status: backlog,
                    position: Position::default(),
                },
                None,
                Precondition {
                    if_version: Some(1),
                    if_status: None,
                    ..Precondition::default()
                }
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch {
            current_version: 2
        }))
    ));

    let claimed_by = owner(store.as_ref(), "agent:conformance-claimant").await?;
    let claimed = store
        .claim_item(
            &context(store.as_ref(), 305).await?,
            created.value.item.id,
            ClaimItem {
                message: None,
                owner: claimed_by,
                to_status: None,
                steal: false,
                reopen: false,
            },
            Precondition {
                if_version: Some(2),
                if_status: Some(queued),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(claimed.value.owner.as_ref().map(|a| a.id), Some(claimed_by));
    assert_eq!(claimed.value.status_id, active);
    assert_eq!(claimed.value.version, 3);
    assert!(
        claimed
            .events
            .iter()
            .any(|event| event.body.kind() == EventKind::ItemClaimed)
    );
    assert!(matches!(
        store
            .claim_item(
                &context(store.as_ref(), 306).await?,
                created.value.item.id,
                ClaimItem {
                    message: None,
                    owner: owner(store.as_ref(), "agent:other").await?,
                    to_status: None,
                    steal: false,
                    reopen: false,
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::AlreadyOwned { .. }))
    ));
    let own_claim = store
        .claim_item(
            &context(store.as_ref(), 307).await?,
            created.value.item.id,
            ClaimItem {
                message: None,
                owner: claimed_by,
                to_status: None,
                steal: false,
                reopen: false,
            },
            Precondition {
                if_version: Some(3),
                if_status: Some(active),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(own_claim.events.len(), 0);
    assert_eq!(own_claim.value.version, 3);

    let released = store
        .release_item(
            &context(store.as_ref(), 308).await?,
            created.value.item.id,
            ReleaseItem {
                message: None,
                to_status: Some(queued),
                steal: true,
            },
            Precondition {
                if_version: Some(3),
                if_status: Some(active),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(released.value.owner, None);
    assert_eq!(released.value.status_id, queued);
    assert_eq!(released.value.version, 4);
    assert_eq!(released.events.len(), 1);
    assert!(matches!(
        released.events.first().map(|event| event.body.kind()),
        Some(EventKind::ItemReleased)
    ));

    let updated = store
        .update_item(
            &context(store.as_ref(), 309).await?,
            created.value.item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Updated keyed title")?),
                ..ItemPatch::default()
            },
            Precondition {
                if_version: Some(4),
                if_status: None,
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(updated.value.item.version, 5);
    assert_eq!(updated.value.item.title.as_str(), "Updated keyed title");
    let no_op = store
        .update_item(
            &context(store.as_ref(), 310).await?,
            created.value.item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Updated keyed title")?),
                ..ItemPatch::default()
            },
            Precondition {
                if_version: Some(5),
                if_status: None,
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(no_op.events.len(), 0);
    assert_eq!(no_op.value.item.version, 5);
    assert_eq!(no_op.cursor, store.head().await?);

    let duplicate = store
        .create_item(
            &context(store.as_ref(), 311).await?,
            request.clone(),
            Some(key_fingerprint.clone()),
        )
        .await?;
    assert!(!duplicate.value.created);
    assert_eq!(duplicate.events.len(), 0);
    assert_eq!(duplicate.value.item.id, created.value.item.id);
    assert_eq!(duplicate.value.item.title.as_str(), "Updated keyed title");
    let different_key_request = item_input(
        board.board.id,
        None,
        "Different title under same key",
        Position::default(),
        None,
        Some("fanout/one"),
    )?;
    assert!(matches!(
        store
            .create_item(
                &context(store.as_ref(), 312).await?,
                different_key_request,
                Some(Fingerprint::from_bytes([8; 32])),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { item }))
            if item == created.value.item.id
    ));
    let deleted = store
        .delete_item(
            &context(store.as_ref(), 313).await?,
            created.value.item.id,
            false,
            false,
            Precondition {
                if_version: Some(5),
                if_status: None,
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(deleted.value, 1);
    let recreated = store
        .create_item(
            &context(store.as_ref(), 314).await?,
            request,
            Some(key_fingerprint),
        )
        .await?;
    assert!(recreated.value.created);
    assert_ne!(recreated.value.item.id, created.value.item.id);
    assert_eq!(recreated.value.item.number, created.value.item.number + 1);
    Ok(())
}

/// Checks pre-resolution replay after deletion, conflict detection and expiry.
#[doc(hidden)]
pub async fn idempotency_lookup_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "lookup-contract", 100).await?;
    let fingerprint = Fingerprint::from_bytes([91; 32]);
    let key = IdempotencyKey::parse("delete-lookup")?;
    let ctx = context_with_idempotency(
        store.as_ref(),
        101,
        key.as_str(),
        "delete_board",
        fingerprint.clone(),
    )
    .await?;
    let deleted = store.delete_board(&ctx, board.board.id).await?;
    // Advance the head so returning the current cursor would fail this test.
    make_board(&store, "after-lookup-delete", 102).await?;
    let replay = store
        .lookup_idempotency(
            context(store.as_ref(), 0)
                .await?
                .actor
                .id()
                .ok_or_else(|| StoreError::Internal("agent missing".into()))?,
            &key,
            "delete_board",
            &fingerprint,
            Timestamp(103),
        )
        .await?
        .ok_or_else(|| StoreError::Internal("missing stored delete result".into()))?;
    assert_eq!(replay.value, serde_json::json!(deleted.value));
    assert_eq!(replay.cursor, deleted.cursor);
    assert_ne!(replay.cursor, store.head().await?);
    // The row's own time tells it from a later row under the same key.
    assert_eq!(replay.created_at, ctx.now);
    for (method, fingerprint) in [
        ("delete_board", Fingerprint::from_bytes([92; 32])),
        ("delete_item", fingerprint.clone()),
    ] {
        assert!(matches!(
            store
                .lookup_idempotency(
                    context(store.as_ref(), 0)
                        .await?
                        .actor
                        .id()
                        .ok_or_else(|| StoreError::Internal("agent missing".into()))?,
                    &key,
                    method,
                    &fingerprint,
                    Timestamp(103)
                )
                .await,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        ));
    }
    assert!(
        store
            .lookup_idempotency(
                context(store.as_ref(), 0)
                    .await?
                    .actor
                    .id()
                    .ok_or_else(|| StoreError::Internal("agent missing".into()))?,
                &IdempotencyKey::parse("unknown-lookup")?,
                "delete_board",
                &fingerprint,
                Timestamp(103)
            )
            .await?
            .is_none()
    );
    assert!(
        store
            .lookup_idempotency(
                context(store.as_ref(), 0)
                    .await?
                    .actor
                    .id()
                    .ok_or_else(|| StoreError::Internal("agent missing".into()))?,
                &key,
                "delete_board",
                &fingerprint,
                Timestamp(101 + 604_800_001)
            )
            .await?
            .is_none()
    );
    Ok(())
}

/// Checks idempotency-key replay and rejects a reused key with another fingerprint.
#[doc(hidden)]
pub async fn idempotency_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "idempotency-contract", 400).await?;
    let fingerprint = Fingerprint::from_bytes([21; 32]);
    let request = item_input(
        board.board.id,
        None,
        "Retry-safe create",
        Position::default(),
        None,
        None,
    )?;
    let first = store
        .create_item(
            &context_with_idempotency(
                store.as_ref(),
                401,
                "retry-create-1",
                "item.create",
                fingerprint.clone(),
            )
            .await?,
            request.clone(),
            None,
        )
        .await?;
    assert!(!first.replayed);
    assert_ne!(first.events.len(), 0);
    let changed = store
        .update_item(
            &context(store.as_ref(), 402).await?,
            first.value.item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Changed after create")?),
                ..ItemPatch::default()
            },
            Precondition {
                if_version: Some(1),
                if_status: None,
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(changed.value.item.version, 2);
    let current_head = store.head().await?;
    let replay = store
        .create_item(
            &context_with_idempotency(
                store.as_ref(),
                403,
                "retry-create-1",
                "item.create",
                fingerprint,
            )
            .await?,
            request.clone(),
            None,
        )
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value.item, first.value.item);
    assert_eq!(replay.cursor, first.cursor);
    assert_ne!(replay.cursor, current_head);
    assert_eq!(store.head().await?, current_head);
    assert!(matches!(
        store
            .create_item(
                &context_with_idempotency(
                    store.as_ref(),
                    404,
                    "retry-create-1",
                    "item.create",
                    Fingerprint::from_bytes([22; 32]),
                )
                .await?,
                request,
                None,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    Ok(())
}

/// Checks status deletion semantics, self-position validation, and 450
/// repeated same-gap inserts that must trigger rank re-spacing before 64 bytes.
#[doc(hidden)]
pub async fn status_delete_rank_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "rank-contract", 500).await?;
    let backlog = board.task_statuses[0].id;
    let queued = board.task_statuses[1].id;
    let item = make_item(&store, board.board.id, Some(backlog), "self-position", 501).await?;
    let same_column_self = store
        .move_item(
            &context(store.as_ref(), 502).await?,
            item.item.id,
            MoveTo {
                status: backlog,
                position: Position::Before(item.item.id),
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(same_column_self.events.len(), 0);
    assert_eq!(same_column_self.value.version, item.item.version);
    assert!(matches!(
        store
            .move_item(
                &context(store.as_ref(), 503).await?,
                item.item.id,
                MoveTo {
                    status: queued,
                    position: Position::Before(item.item.id),
                },
                None,
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));

    let temporary = store
        .create_status(
            &context(store.as_ref(), 504).await?,
            board.board.id,
            board_core::ItemKind::Task,
            status_input("Temporary", StatusCategory::Done)?,
            Some(backlog),
        )
        .await?
        .value;
    let first = make_item(
        &store,
        board.board.id,
        Some(temporary.id),
        "temporary-1",
        505,
    )
    .await?;
    let second = make_item(
        &store,
        board.board.id,
        Some(temporary.id),
        "temporary-2",
        506,
    )
    .await?;
    let mover = context(store.as_ref(), 507).await?;
    let other_owner = context_as(store.as_ref(), "status-delete-owner", 507).await?;
    store.join_board(&other_owner, board.board.id).await?;
    for (item, ctx) in [(first.item.id, &mover), (second.item.id, &other_owner)] {
        store
            .set_owner(
                ctx,
                item,
                SetOwner {
                    owner: ctx.actor.id(),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    assert!(matches!(
        store
            .delete_status(&context(store.as_ref(), 507).await?, temporary.id, None)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotEmpty { count: 2 }))
    ));
    let deleted = store
        .delete_status(
            &context(store.as_ref(), 508).await?,
            temporary.id,
            Some(queued),
        )
        .await?;
    assert_eq!(deleted.value, 2);
    assert_eq!(deleted.events.len(), 3);
    let moves: Vec<_> = deleted
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemMoved {
                item,
                from_status,
                reason,
                ..
            } => Some((item, from_status, reason)),
            _ => None,
        })
        .collect();
    assert_eq!(moves.len(), 2);
    for (moved, from_status, reason) in moves {
        assert_eq!(*from_status, temporary.id);
        assert_eq!(moved.status_id, queued);
        assert_eq!(*reason, MoveReason::StatusDeleted);
        assert_eq!(moved.owner_assigned_at, Some(Timestamp(508)));
    }
    assert!(matches!(
        deleted.events.last().map(|event| &event.body),
        Some(EventBody::StatusDeleted { moved: 2, .. })
    ));
    for (item, active_at) in [(first.item.id, 508), (second.item.id, 507)] {
        let card = store.get_item(item).await?.value.card;
        assert_eq!(card.status_id, queued);
        assert_eq!(card.owner_assigned_at, Some(Timestamp(508)));
        assert_eq!(card.owner_active_at, Some(Timestamp(active_at)));
    }
    let mut stale = item_query(board.board.id, Some(queued));
    stale.active_before = Some(Timestamp(508));
    assert_eq!(
        store.list_items(stale, PageRequest::first()).await?.items,
        []
    );
    child_counters::status_delete_counter_events(&store).await?;

    let before_column = store
        .create_status(
            &context(store.as_ref(), 509).await?,
            board.board.id,
            board_core::ItemKind::Task,
            status_input("Before Target", StatusCategory::Blocked)?,
            None,
        )
        .await?
        .value;
    let before_reference = make_item(
        &store,
        board.board.id,
        Some(before_column.id),
        "before-reference",
        510,
    )
    .await?;
    let before_candidate = make_item(
        &store,
        board.board.id,
        Some(before_column.id),
        "before-candidate",
        511,
    )
    .await?;
    let placed_before = store
        .move_item(
            &context(store.as_ref(), 512).await?,
            before_candidate.item.id,
            MoveTo {
                status: before_column.id,
                position: Position::Before(before_reference.item.id),
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert!(placed_before.value.rank < before_reference.item.rank);
    assert!(matches!(
        placed_before.events.last().map(|event| event.body.kind()),
        Some(EventKind::ItemMoved)
    ));
    let candidate_owner = context(store.as_ref(), 512).await?;
    let assigned = store
        .set_owner(
            &candidate_owner,
            before_candidate.item.id,
            SetOwner {
                owner: candidate_owner.actor.id(),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?
        .value;
    let done = board.task_statuses[5].id;
    store
        .delete_status(
            &context(store.as_ref(), 513).await?,
            before_column.id,
            Some(done),
        )
        .await?;
    let closed = store.get_item(assigned.id).await?.value.card;
    assert_eq!(closed.status_id, done);
    assert_eq!(closed.owner_assigned_at, assigned.owner_assigned_at);
    assert_eq!(closed.owner_active_at, assigned.owner_active_at);

    let lower = make_item(&store, board.board.id, Some(backlog), "lower-bound", 513).await?;
    let upper = make_item(&store, board.board.id, Some(backlog), "upper-bound", 514).await?;
    let mut reranked = false;
    let mut gap_ids = Vec::with_capacity(450);
    for index in 0..450 {
        let request = item_input(
            board.board.id,
            Some(backlog),
            &format!("gap-{index}"),
            Position::After(lower.item.id),
            None,
            None,
        )?;
        let written = store
            .create_item(
                &context(store.as_ref(), 515 + i64::from(index)).await?,
                request,
                None,
            )
            .await?;
        reranked |= written
            .events
            .iter()
            .any(|event| event.body.kind() == EventKind::ColumnReranked);
        assert!(written.value.item.rank.len() <= board_core::limits::MAX_RANK_LEN);
        gap_ids.push(written.value.item.id);
    }
    assert!(
        reranked,
        "450 insertions into one gap should force a column rerank"
    );
    assert!(lower.item.rank < upper.item.rank);
    let page = store
        .list_items(
            item_query(board.board.id, Some(backlog)),
            PageRequest {
                limit: 500,
                after: None,
            },
        )
        .await?;
    assert_eq!(page.items.len(), 453);
    assert!(
        page.items
            .iter()
            .all(|item| item.rank.len() <= board_core::limits::MAX_RANK_LEN)
    );
    assert!(
        page.items
            .windows(2)
            .all(|items| items[0].rank < items[1].rank)
    );
    let mut expected_order = vec![item.item.id, lower.item.id];
    expected_order.extend(gap_ids.into_iter().rev());
    expected_order.push(upper.item.id);
    assert_eq!(
        page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        expected_order
    );
    Ok(())
}

/// Checks keyset pagination, item filters, list ordering, and board column pages.
#[doc(hidden)]
pub async fn pagination_board_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "page-board", 600).await?;
    let _alpha = make_board(&store, "alpha-board", 601).await?;
    let backlog = board.task_statuses[0].id;
    let selected_label = board_core::LabelRef::parse("needs-review")?;
    let assigned = owner(store.as_ref(), "agent:assigned").await?;
    let mut created_ids = Vec::new();
    for index in 0..5 {
        let mut request = item_input(
            board.board.id,
            Some(backlog),
            &format!("page-item-{index}"),
            Position::default(),
            None,
            None,
        )?;
        if index < 3 {
            request.labels = vec![selected_label.clone()];
        }
        if index == 0 {
            request.owner = Some(assigned);
        }
        if index == 4 {
            request.priority = Priority::Urgent;
        }
        let item = store
            .create_item(
                &context(store.as_ref(), 602 + i64::from(index)).await?,
                request,
                None,
            )
            .await?
            .value
            .item;
        created_ids.push(item.id);
    }

    let first = store
        .list_items(
            item_query(board.board.id, Some(backlog)),
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    assert_eq!(first.items.len(), 2);
    let selected_label_id = store.resolve_label(board.board.id, &selected_label).await?;
    assert!(first.next.is_some());
    let second = store
        .list_items(
            item_query(board.board.id, Some(backlog)),
            PageRequest {
                limit: 2,
                after: first.next.clone(),
            },
        )
        .await?;
    assert_eq!(second.items.len(), 2);
    assert!(second.next.is_some());
    let third = store
        .list_items(
            item_query(board.board.id, Some(backlog)),
            PageRequest {
                limit: 2,
                after: second.next.clone(),
            },
        )
        .await?;
    assert_eq!(third.items.len(), 1);
    assert_eq!(third.next, None);
    let ordered_ids: Vec<_> = first
        .items
        .iter()
        .chain(&second.items)
        .chain(&third.items)
        .map(|item| item.id)
        .collect();
    assert_eq!(ordered_ids, created_ids);
    assert_eq!(first.cursor, second.cursor);
    assert_eq!(second.cursor, third.cursor);

    let selected = store
        .list_items(
            ItemQuery {
                pull_request: None,
                repo: None,
                board: board.board.id,
                kind: board_core::ItemKind::Task,
                project: None,
                subscriber: None,
                status: Some(backlog),
                owner: OwnerFilter::Unowned,
                label: Some(selected_label),
                parent: None,
                active_before: None,
                owner_state: None,
                sort: board_core::ItemSort::Rank,
                blocked: None,
                fields: Vec::new(),
            },
            PageRequest {
                limit: 10,
                after: None,
            },
        )
        .await?;
    assert_eq!(selected.items.len(), 2);
    assert!(selected.items.iter().all(|item| item.owner.is_none()));
    assert!(
        selected
            .items
            .iter()
            .all(|item| { item.labels.contains(&selected_label_id) })
    );
    let assigned_page = store
        .list_items(
            ItemQuery {
                pull_request: None,
                repo: None,
                board: board.board.id,
                kind: board_core::ItemKind::Task,
                project: None,
                subscriber: None,
                status: Some(backlog),
                owner: OwnerFilter::Is(assigned),
                label: None,
                parent: None,
                active_before: None,
                owner_state: None,
                sort: board_core::ItemSort::Rank,
                blocked: None,
                fields: Vec::new(),
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(assigned_page.items.len(), 1);

    let board = store
        .get_board_view(board.board.id, board_core::ItemKind::Task, 2, None)
        .await?;
    store.check_cursor(&board.cursor).await?;
    let backlog_column = board
        .columns
        .iter()
        .find(|column| column.status.id == backlog)
        .ok_or_else(|| StoreError::Internal("board omitted its backlog column".into()))?;
    assert_eq!(backlog_column.total, 5);
    assert_eq!(backlog_column.items.len(), 2);
    let column_next = backlog_column
        .next
        .clone()
        .ok_or_else(|| StoreError::Internal("board omitted its next page token".into()))?;
    let after_board = store
        .list_items(
            item_query(board.board.id, Some(backlog)),
            PageRequest {
                limit: 2,
                after: Some(column_next),
            },
        )
        .await?;
    assert_eq!(after_board.items[0].id, second.items[0].id);
    assert_eq!(after_board.cursor, board.cursor);
    assert!(matches!(
        store
            .get_board_view(board.board.id, board_core::ItemKind::Task, 0, None)
            .await,
        Err(StoreError::Invalid(_))
    ));

    let boards_first = store
        .list_boards(
            PageRequest {
                limit: 1,
                after: None,
            },
            None,
        )
        .await?;
    assert_eq!(boards_first.items[0].slug.as_str(), "alpha-board");
    let boards_second = store
        .list_boards(
            PageRequest {
                limit: 1,
                after: boards_first.next.clone(),
            },
            None,
        )
        .await?;
    assert_eq!(boards_second.items[0].slug.as_str(), "page-board");
    assert_eq!(boards_second.next, None);
    assert_eq!(boards_first.cursor, boards_second.cursor);
    Ok(())
}

/// Checks that `get_board_view` and `list_boards` populate `viewer_role` for
/// members and leave it `None` for non-members and unidentified callers.
#[doc(hidden)]
pub async fn viewer_role_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "role-board", 620).await?.board.id;
    let admin_id = owner(store.as_ref(), "role-admin").await?;
    let member_id = owner(store.as_ref(), "role-member").await?;
    let outsider_id = owner(store.as_ref(), "role-outsider").await?;

    // The board creator (context actor) is already an admin; use them to add
    // admin_id with admin role and member_id with the default member role.
    let creator = context(store.as_ref(), 621).await?;
    store
        .add_member(
            &creator,
            board,
            board_core::AgentLookup::Id(admin_id),
            Some(BoardRole::Admin),
        )
        .await?;
    store
        .add_member(
            &creator,
            board,
            board_core::AgentLookup::Id(member_id),
            None,
        )
        .await?;

    // --- get_board_view ---
    let view_admin = store
        .get_board_view(board, board_core::ItemKind::Task, 1, Some(admin_id))
        .await?;
    assert_eq!(
        view_admin.viewer_role,
        Some(BoardRole::Admin),
        "admin viewer should see Admin role"
    );

    let view_member = store
        .get_board_view(board, board_core::ItemKind::Task, 1, Some(member_id))
        .await?;
    assert_eq!(
        view_member.viewer_role,
        Some(BoardRole::Member),
        "member viewer should see Member role"
    );

    let view_outsider = store
        .get_board_view(board, board_core::ItemKind::Task, 1, Some(outsider_id))
        .await?;
    assert_eq!(
        view_outsider.viewer_role, None,
        "non-member viewer should get no role"
    );

    let view_none = store
        .get_board_view(board, board_core::ItemKind::Task, 1, None)
        .await?;
    assert_eq!(
        view_none.viewer_role, None,
        "unauthenticated caller should get no role"
    );

    // --- list_boards (viewer is the filter member) ---
    let boards_admin = store
        .list_boards(PageRequest::first(), Some(admin_id))
        .await?;
    let found = boards_admin
        .items
        .iter()
        .find(|b| b.id == board)
        .ok_or_else(|| StoreError::Internal("admin missing board in list".into()))?;
    assert_eq!(
        found.viewer_role,
        Some(BoardRole::Admin),
        "list_boards should carry admin's role"
    );

    let boards_member = store
        .list_boards(PageRequest::first(), Some(member_id))
        .await?;
    let found = boards_member
        .items
        .iter()
        .find(|b| b.id == board)
        .ok_or_else(|| StoreError::Internal("member missing board in list".into()))?;
    assert_eq!(
        found.viewer_role,
        Some(BoardRole::Member),
        "list_boards should carry member's role"
    );

    let boards_unfiltered = store.list_boards(PageRequest::first(), None).await?;
    let found = boards_unfiltered
        .items
        .iter()
        .find(|b| b.id == board)
        .ok_or_else(|| StoreError::Internal("unfiltered list_boards missing board".into()))?;
    assert_eq!(
        found.viewer_role, None,
        "unfiltered list_boards should leave viewer_role unset"
    );

    // --- get_board_view_for_member ---
    let hosted_admin = store
        .get_board_view_for_member(board, board_core::ItemKind::Task, 1, admin_id)
        .await?;
    assert_eq!(hosted_admin.viewer_role, Some(BoardRole::Admin));
    let hosted_member = store
        .get_board_view_for_member(board, board_core::ItemKind::Task, 1, member_id)
        .await?;
    assert_eq!(hosted_member.viewer_role, Some(BoardRole::Member));

    Ok(())
}

/// Checks caller sessions on events and comments.
#[doc(hidden)]
pub async fn client_session_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "session-contract", 700).await?.board.id;
    let item = make_item(&store, board, None, "Session item", 701)
        .await?
        .item
        .id;
    let recipient_name = "session-recipient";
    let recipient = context_as(store.as_ref(), recipient_name, 702).await?;
    store.join_board(&recipient, board).await?;

    let start = store.head().await?;
    let mut ctx = context(store.as_ref(), 703).await?;
    ctx.client_session = Some("ses_contract_single".into());
    let single = store
        .update_board(
            &ctx,
            board,
            BoardPatch {
                name: Some("Session board".into()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(single.events.len(), 1);
    assert_eq!(
        single.events[0].client_session.as_deref(),
        Some("ses_contract_single")
    );

    ctx.now = Timestamp(704);
    ctx.client_session = Some("ses_contract_batch".into());
    let comment = store
        .add_comment(
            &ctx,
            item,
            CommentBody::parse(&format!("Review with @{recipient_name}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        comment.value.comment.client_session.as_deref(),
        Some("ses_contract_batch")
    );
    for kind in [EventKind::CommentAdded, EventKind::SubscribersChanged] {
        assert!(comment.events.iter().any(|event| event.body.kind() == kind));
    }
    assert_eq!(
        comment
            .events
            .iter()
            .map(|event| event.client_session.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("ses_contract_batch"); comment.events.len()]
    );
    let comments = store.list_comments(item, PageRequest::first()).await?;
    assert_eq!(comments.items, vec![comment.value.comment]);

    let events = store
        .events_after(&start, &EventFilter::default(), 20)
        .await?;
    let written = [single.events, comment.events].concat();
    assert_eq!(events.len(), written.len());
    for (event, written) in events.iter().zip(&written) {
        assert_eq!(event.seq, written.seq);
        assert_eq!(event.client_session, written.client_session);
    }
    Ok(())
}

/// Checks immutable comments, parent reparent/delete counters, and board
/// deletion counts.
#[doc(hidden)]
pub async fn comments_counters_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "counter-contract", 700).await?;
    let parent_one = make_item(&store, board.board.id, None, "parent-one", 701).await?;
    let parent_two = make_item(&store, board.board.id, None, "parent-two", 702).await?;
    let child_one = store
        .create_item(
            &context(store.as_ref(), 703).await?,
            item_input(
                board.board.id,
                None,
                "child-one",
                Position::default(),
                Some(task_id(parent_one.item.id)?),
                None,
            )?,
            None,
        )
        .await?;
    let child_two = store
        .create_item(
            &context(store.as_ref(), 704).await?,
            item_input(
                board.board.id,
                None,
                "child-two",
                Position::default(),
                Some(task_id(parent_one.item.id)?),
                None,
            )?,
            None,
        )
        .await?;
    let counter_event = child_one
        .events
        .iter()
        .find(|event| matches!(&event.body, EventBody::ItemCounters { .. }))
        .ok_or_else(|| StoreError::Internal("child creation omitted ItemCounters".into()))?;
    assert_eq!(counter_event.board, Some(board.board.id));
    assert_eq!(counter_event.item, Some(parent_one.item.id));
    assert!(matches!(
        &counter_event.body,
        EventBody::ItemCounters { item_id, .. } if *item_id == parent_one.item.id
    ));
    let before_reparent = store.get_item(parent_one.item.id).await?.value.card;
    assert_eq!(before_reparent.child_count, Some(2));
    assert_eq!(before_reparent.version, 1);
    assert!(child_one.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCounters {
            child_count: Some(1),
            ..
        }
    )));

    let reparented = store
        .update_item(
            &context(store.as_ref(), 705).await?,
            child_one.value.item.id,
            ItemPatch {
                parent: Some(Some(task_id(parent_two.item.id)?)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        reparented.value.item.parent_id,
        Some(task_id(parent_two.item.id)?)
    );
    assert!(reparented.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCounters { item_id, child_count: Some(1), .. }
            if *item_id == parent_two.item.id
    )));
    let parent_one_after_reparent = store.get_item(parent_one.item.id).await?.value.card;
    let parent_two_after_reparent = store.get_item(parent_two.item.id).await?.value.card;
    assert_eq!(parent_one_after_reparent.child_count, Some(1));
    assert_eq!(parent_two_after_reparent.child_count, Some(1));
    assert_eq!(parent_one_after_reparent.version, 1);
    assert_eq!(parent_two_after_reparent.version, 1);

    let comment = store
        .add_comment(
            &context(store.as_ref(), 706).await?,
            parent_one.item.id,
            CommentBody::parse("A durable comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(comment.value.comment_count, 1);
    assert_eq!(comment.value.comment.item_id, parent_one.item.id);
    assert!(matches!(
        comment.events.last().map(|event| event.body.kind()),
        Some(EventKind::CommentAdded)
    ));
    let progress = store
        .add_comment(
            &context(store.as_ref(), 707).await?,
            parent_one.item.id,
            CommentBody::parse("Progress update")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(progress.value.comment_count, 2);
    let parent_after_comments = store.get_item(parent_one.item.id).await?.value.card;
    assert_eq!(parent_after_comments.comment_count, 2);
    assert_eq!(parent_after_comments.version, 1);
    let comments_first = store
        .list_comments(
            parent_one.item.id,
            PageRequest {
                limit: 1,
                after: None,
            },
        )
        .await?;
    assert_eq!(comments_first.items.len(), 1);
    assert_eq!(comments_first.items[0].kind, CommentKind::Comment);
    assert!(comments_first.next.is_some());
    let comments_second = store
        .list_comments(
            parent_one.item.id,
            PageRequest {
                limit: 1,
                after: comments_first.next.clone(),
            },
        )
        .await?;
    assert_eq!(comments_second.items.len(), 1);
    assert_eq!(comments_second.items[0].kind, CommentKind::Progress);
    assert_eq!(comments_second.next, None);
    let parent_history = store
        .item_history(parent_one.item.id, PageRequest::first())
        .await?;
    assert!(parent_history.items.iter().any(|event| {
        event.item == Some(parent_one.item.id)
            && matches!(
                &event.body,
                EventBody::ItemCounters { item_id, .. } if *item_id == parent_one.item.id
            )
    }));

    let removed_child = store
        .delete_item(
            &context(store.as_ref(), 708).await?,
            child_two.value.item.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(removed_child.value, 1);
    let parent_one_after_child_delete = store.get_item(parent_one.item.id).await?.value.card;
    assert_eq!(parent_one_after_child_delete.child_count, Some(0));
    assert_eq!(parent_one_after_child_delete.version, 1);
    assert!(removed_child.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemCounters { item_id, child_count: Some(0), .. }
            if *item_id == parent_one.item.id
    )));
    // A keyed replay of a delete by number, key or slug
    // finds the deleted item from the delete's own event, also when the
    // write's last event is another item's (the parent's counters here).
    assert!(matches!(
        removed_child.events.last().map(|event| event.body.kind()),
        Some(EventKind::ItemCounters)
    ));
    assert_eq!(
        store
            .deleted_at(&removed_child.cursor, DeletedKind::Item)
            .await?,
        Some(ErasureSource::Item(child_two.value.item.id))
    );
    let stale = Cursor {
        tag: EventTag(removed_child.cursor.tag.0 ^ 1),
        ..removed_child.cursor
    };
    assert_eq!(store.deleted_at(&stale, DeletedKind::Item).await?, None);

    assert!(matches!(
        store
            .delete_item(
                &context(store.as_ref(), 709).await?,
                parent_two.item.id,
                false,
                false,
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::HasChildren {
            count: 1
        }))
    ));
    let cascade = store
        .delete_item(
            &context(store.as_ref(), 710).await?,
            parent_two.item.id,
            true,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(cascade.value, 2);
    assert_eq!(
        store.deleted_at(&cascade.cursor, DeletedKind::Item).await?,
        Some(ErasureSource::Item(parent_two.item.id)),
        "a cascade names the item that the request named"
    );
    assert!(matches!(
        store.get_item(child_one.value.item.id).await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert_eq!(
        store
            .delete_item(
                &context(store.as_ref(), 711).await?,
                parent_one.item.id,
                false,
                false,
                Precondition::default()
            )
            .await?
            .value,
        1
    );

    let board_to_delete = make_board(&store, "delete-board", 712).await?;
    make_item(&store, board_to_delete.board.id, None, "delete-one", 713).await?;
    make_item(&store, board_to_delete.board.id, None, "delete-two", 714).await?;
    let deleted_board = store
        .delete_board(
            &context(store.as_ref(), 715).await?,
            board_to_delete.board.id,
        )
        .await?;
    assert_eq!(deleted_board.value, 2);
    assert!(matches!(
        deleted_board.events.last().map(|event| event.body.kind()),
        Some(EventKind::BoardDeleted)
    ));
    assert_eq!(
        store
            .deleted_at(&deleted_board.cursor, DeletedKind::Board)
            .await?,
        Some(ErasureSource::Board(board_to_delete.board.id))
    );
    Ok(())
}

/// Checks item defaults that depend on status categories and missing-category errors.
#[doc(hidden)]
pub async fn default_categories_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = store
        .create_board(
            &context(store.as_ref(), 800).await?,
            board_input(
                "category-fallback",
                Some(vec![status_input("Finished", StatusCategory::Done)?]),
            )?,
        )
        .await?
        .value;
    let item = make_item(&store, board.board.id, None, "fallback-item", 801).await?;
    assert_eq!(item.item.status_id, board.task_statuses[0].id);
    assert!(matches!(
        store
            .claim_item(
                &context(store.as_ref(), 802).await?,
                item.item.id,
                ClaimItem { message: None,
                    owner: owner(store.as_ref(),"agent:missing-active").await?,
                    to_status: None,
                    steal: false,
                    reopen: true,
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(message))
            if message.contains("active") && message.contains("to_status")
    ));
    assert!(matches!(
        store
            .claim_next_task(
                &context(store.as_ref(), 803).await?,
                ClaimNext { project:None,message:None,
                    board: board.board.id,
                    owner: ClaimNextOwner::Unowned(owner(store.as_ref(),"agent:missing-queued").await?),
                    from: Vec::new(),
                    to_status: None,
                    labels: Vec::new(),
                    min_priority: None,
                    reopen: false,
                },
            )
            .await,
        Err(StoreError::Invalid(message))
            if message.contains("queued") || message.contains("active")
    ));

    let ctx = context(store.as_ref(), 804).await?;
    let caller = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    for (slug, queued, backlog, source) in [
        ("named-backlog", false, StatusCategory::Backlog, Some(1)),
        ("queued-first", true, StatusCategory::Backlog, Some(3)),
        ("no-named-backlog", false, StatusCategory::Review, None),
    ] {
        let mut statuses = vec![
            status_input("Triage", StatusCategory::Backlog)?,
            status_input("bAcKLoG", backlog)?,
            status_input("Working", StatusCategory::Active)?,
        ];
        if queued {
            statuses.push(status_input("Ready", StatusCategory::Queued)?);
            statuses.push(status_input("Later", StatusCategory::Queued)?);
        }
        let board = store
            .create_board(&ctx, board_input(slug, Some(statuses))?)
            .await?
            .value;
        for mode in [ClaimNextOwner::Unowned(caller), ClaimNextOwner::Mine] {
            let mut candidates = Vec::new();
            for (index, status) in board.task_statuses.iter().enumerate() {
                let mut request = item_input(
                    board.board.id,
                    Some(status.id),
                    "Defaults candidate",
                    Position::Bottom,
                    None,
                    None,
                )?;
                request.owner = (mode == ClaimNextOwner::Mine).then_some(caller);
                request.priority = if index == 0 {
                    Priority::Urgent
                } else {
                    Priority::High
                };
                candidates.push(store.create_item(&ctx, request, None).await?.value.item.id);
            }
            let claim = ClaimNext {
                board: board.board.id,
                owner: mode,
                from: Vec::new(),
                to_status: None,
                project: None,
                labels: Vec::new(),
                min_priority: None,
                message: None,
                reopen: false,
            };
            let result = store.claim_next_task(&ctx, claim.clone()).await;
            if let Some(source) = source {
                assert_eq!(
                    result?.value.map(|task| task.item.id),
                    Some(candidates[source])
                );
                if queued {
                    let second = store.claim_next_task(&ctx, claim.clone()).await?;
                    assert_eq!(
                        second.value.map(|task| task.item.id),
                        Some(candidates[source + 1])
                    );
                }
            } else {
                assert!(
                    matches!(result, Err(StoreError::Invalid(message)) if message.contains("--from"))
                );
            }
            let explicit = store
                .claim_next_task(
                    &ctx,
                    ClaimNext {
                        from: vec![board.task_statuses[0].id],
                        ..claim
                    },
                )
                .await?;
            assert_eq!(explicit.value.map(|task| task.item.id), Some(candidates[0]));
        }
    }
    Ok(())
}

/// Checks claim-next priority, column-position, rank, label, and minimum-priority ordering.
#[doc(hidden)]
pub async fn claim_next_ordering_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "claim-ordering", 810).await?;
    let queued = board.task_statuses[1].id;
    let active = board.task_statuses[2].id;
    let later_queued = store
        .create_status(
            &context(store.as_ref(), 811).await?,
            board.board.id,
            board_core::ItemKind::Task,
            status_input("Queued Later", StatusCategory::Queued)?,
            Some(queued),
        )
        .await?
        .value;
    assert_ne!(later_queued.id, queued);

    let selected_label_refs = vec![
        board_core::LabelRef::parse("build")?,
        board_core::LabelRef::parse("ready")?,
    ];
    let mut urgent_later_column = item_input(
        board.board.id,
        Some(later_queued.id),
        "urgent-later-column",
        Position::default(),
        None,
        None,
    )?;
    urgent_later_column.priority = Priority::Urgent;
    urgent_later_column.labels = selected_label_refs.clone();
    let urgent_later_id = store
        .create_item(
            &context(store.as_ref(), 812).await?,
            urgent_later_column,
            None,
        )
        .await?
        .value
        .item
        .id;

    let mut high_bottom = item_input(
        board.board.id,
        Some(queued),
        "high-bottom",
        Position::Bottom,
        None,
        None,
    )?;
    high_bottom.priority = Priority::High;
    high_bottom.labels = selected_label_refs.clone();
    let high_bottom_id = store
        .create_item(&context(store.as_ref(), 813).await?, high_bottom, None)
        .await?
        .value
        .item
        .id;

    let mut high_top = item_input(
        board.board.id,
        Some(queued),
        "high-top",
        Position::Top,
        None,
        None,
    )?;
    high_top.priority = Priority::High;
    high_top.labels = selected_label_refs.clone();
    let high_top_id = store
        .create_item(&context(store.as_ref(), 814).await?, high_top, None)
        .await?
        .value
        .item
        .id;

    let mut urgent_without_labels = item_input(
        board.board.id,
        Some(queued),
        "urgent-without-labels",
        Position::Top,
        None,
        None,
    )?;
    urgent_without_labels.priority = Priority::Urgent;
    urgent_without_labels.labels = vec![board_core::LabelRef::parse("other")?];
    let missing_label_id = store
        .create_item(
            &context(store.as_ref(), 815).await?,
            urgent_without_labels,
            None,
        )
        .await?
        .value
        .item
        .id;

    let mut medium_first_column = item_input(
        board.board.id,
        Some(queued),
        "medium-first-column",
        Position::Bottom,
        None,
        None,
    )?;
    medium_first_column.priority = Priority::Medium;
    medium_first_column.labels = selected_label_refs.clone();
    let medium_first_id = store
        .create_item(
            &context(store.as_ref(), 816).await?,
            medium_first_column,
            None,
        )
        .await?
        .value
        .item
        .id;

    let mut medium_later_column = item_input(
        board.board.id,
        Some(later_queued.id),
        "medium-later-column",
        Position::Top,
        None,
        None,
    )?;
    medium_later_column.priority = Priority::Medium;
    medium_later_column.labels = selected_label_refs.clone();
    let medium_later_id = store
        .create_item(
            &context(store.as_ref(), 817).await?,
            medium_later_column,
            None,
        )
        .await?
        .value
        .item
        .id;

    let mut selected_labels = Vec::new();
    for label in &selected_label_refs {
        selected_labels.push(store.resolve_label(board.board.id, label).await?);
    }
    let claim = ClaimNext {
        project: None,
        message: None,
        board: board.board.id,
        owner: ClaimNextOwner::Unowned(owner(store.as_ref(), "agent:ordering-claimer").await?),
        from: vec![queued, later_queued.id],
        to_status: Some(active),
        labels: selected_labels,
        min_priority: Some(Priority::High),
        reopen: false,
    };
    for (now, expected) in [
        (818, urgent_later_id),
        (819, high_top_id),
        (820, high_bottom_id),
    ] {
        let result = store
            .claim_next_task(&context(store.as_ref(), now).await?, claim.clone())
            .await?;
        assert_eq!(result.value.map(|item| item.id), Some(expected));
    }
    let medium_claim = store
        .claim_next_task(
            &context(store.as_ref(), 821).await?,
            ClaimNext {
                project: None,
                message: None,
                min_priority: Some(Priority::Medium),
                ..claim.clone()
            },
        )
        .await?;
    assert_eq!(
        medium_claim.value.map(|item| item.id),
        Some(medium_first_id)
    );
    let next_medium = store
        .claim_next_task(
            &context(store.as_ref(), 822).await?,
            ClaimNext {
                project: None,
                message: None,
                min_priority: Some(Priority::Medium),
                ..claim.clone()
            },
        )
        .await?;
    assert_eq!(next_medium.value.map(|item| item.id), Some(medium_later_id));
    let no_match = store
        .claim_next_task(&context(store.as_ref(), 823).await?, claim)
        .await?;
    assert_eq!(no_match.value, None);
    assert_eq!(
        store.get_item(missing_label_id).await?.value.card.owner,
        None
    );

    let mut ctx = context_as(store.as_ref(), "agent:ordering-claimer", 824).await?;
    let owner = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let backlog = board.task_statuses[0].id;
    let done = board.task_statuses[5].id;
    let before = store.get_item(high_top_id).await?.value.card;
    assert_eq!(before.owner.as_ref().map(|agent| agent.id), Some(owner));
    assert!(before.claimed_at.is_some());
    store
        .move_item(
            &ctx,
            high_top_id,
            MoveTo {
                status: backlog,
                position: Position::Top,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let blocker = make_item(&store, board.board.id, None, "next-blocker", 825).await?;
    let mut blocked = item_input(
        board.board.id,
        Some(backlog),
        "blocked-owned",
        Position::Top,
        None,
        None,
    )?;
    blocked.priority = Priority::Urgent;
    blocked.owner = Some(owner);
    let ItemId::Task(blocker) = blocker.item.id else {
        return Err(StoreError::Internal("expected a task dependency".into()));
    };
    blocked.dependencies.push(blocker);
    store.create_item(&ctx, blocked, None).await?;
    let mut done_task = item_input(
        board.board.id,
        Some(done),
        "done-owned",
        Position::Top,
        None,
        None,
    )?;
    done_task.priority = Priority::Urgent;
    done_task.owner = Some(owner);
    let done_task = store.create_item(&ctx, done_task, None).await?.value.item;
    let mut other = item_input(
        board.board.id,
        Some(backlog),
        "other-owned",
        Position::Top,
        None,
        None,
    )?;
    other.priority = Priority::Urgent;
    other.owner = Some(self::owner(store.as_ref(), "agent:other-claimer").await?);
    store.create_item(&ctx, other, None).await?;

    let mine = ClaimNext {
        board: board.board.id,
        owner: ClaimNextOwner::Mine,
        from: vec![backlog, active, done],
        to_status: Some(active),
        project: None,
        labels: Vec::new(),
        min_priority: None,
        message: Some(board_core::StatusMessage::parse("Starting work")?),
        reopen: false,
    };
    ctx.now = Timestamp(826);
    ctx.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("next-mine")?,
        method: "claim_next_owned_task".into(),
        fingerprint: Fingerprint::from_bytes([42; 32]),
    });
    let result = store.claim_next_task(&ctx, mine.clone()).await?;
    let moved = result
        .value
        .ok_or_else(|| StoreError::Internal("expected an owned task".into()))?
        .item;
    assert_eq!(moved.id, high_top_id);
    assert_eq!(moved.status_id, active);
    assert_eq!(moved.owner, before.owner);
    assert_eq!(moved.claimed_at, before.claimed_at);
    assert_eq!(moved.owner_assigned_at, before.owner_assigned_at);
    assert_eq!(moved.owner_active_at, Some(ctx.now));
    assert_eq!(result.events.len(), 1);
    assert!(
        matches!(&result.events[0].body, EventBody::ItemMoved { item, from_status, message: Some(message), .. }
        if item == &moved && *from_status == backlog && message.as_str() == "Starting work")
    );
    let retry = store.claim_next_task(&ctx, mine.clone()).await?;
    assert!(retry.replayed);
    assert_eq!(retry.cursor, result.cursor);
    assert_eq!(retry.value.map(|transition| transition.item), Some(moved));
    assert_eq!(retry.events.len(), 0);
    assert_eq!(store.head().await?, result.cursor);
    ctx.idempotency = None;
    let no_match = store.claim_next_task(&ctx, mine.clone()).await?;
    assert_eq!(no_match.value, None);
    assert_eq!(no_match.events.len(), 0);
    ctx.now = Timestamp(827);
    let reopened = store
        .claim_next_task(
            &ctx,
            ClaimNext {
                from: vec![done],
                reopen: true,
                ..mine
            },
        )
        .await?
        .value
        .ok_or_else(|| StoreError::Internal("expected an owned done task".into()))?
        .item;
    assert_eq!(reopened.id, done_task.id);
    assert_eq!(reopened.owner_assigned_at, Some(ctx.now));
    assert_eq!(reopened.owner_active_at, Some(ctx.now));
    Ok(())
}

/// Claims 200 items across 16 concurrent claimers, returning the elapsed time.
#[doc(hidden)]
pub async fn claim_next_concurrency_contract(store: Arc<dyn Store>) -> CaseResult<Duration> {
    let board = make_board(&store, "claim-concurrency", 830).await?;
    let queued = board.task_statuses[1].id;
    for index in 0..200 {
        let request = item_input(
            board.board.id,
            Some(queued),
            &format!("queued-item-{index}"),
            Position::default(),
            None,
            None,
        )?;
        store
            .create_item(
                &context(store.as_ref(), 831 + i64::from(index)).await?,
                request,
                None,
            )
            .await?;
    }

    let started = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut jobs = tokio::task::JoinSet::new();
    let board_id = board.board.id;
    for worker in 0..16 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            let ctx = context_as(
                store.as_ref(),
                &format!("claimer-{worker}"),
                20_000 + i64::from(worker),
            )
            .await?;
            let worker_actor = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
            store.join_board(&ctx, board_id).await?;
            barrier.wait().await;
            let mut claimed = Vec::new();
            let mut unique = HashSet::with_capacity(200);
            loop {
                let result = store
                    .claim_next_task(
                        &ctx,
                        ClaimNext {
                            project: None,
                            message: None,
                            board: board_id,
                            owner: ClaimNextOwner::Unowned(worker_actor),
                            from: Vec::new(),
                            to_status: None,
                            labels: Vec::new(),
                            min_priority: None,
                            reopen: false,
                        },
                    )
                    .await?;
                match result.value {
                    Some(item) => {
                        if claimed.len() == 200 {
                            return Err(StoreError::Internal(
                                "one claimer exceeded the item-count bound".into(),
                            ));
                        }
                        if !unique.insert(item.id) {
                            return Err(StoreError::Internal(
                                "one claimer received the same item twice".into(),
                            ));
                        }
                        claimed.push(item.id);
                    }
                    None => break,
                }
            }
            Ok::<_, StoreError>(claimed)
        });
    }

    let mut claimed_ids = HashSet::with_capacity(200);
    let mut claimed_count = 0;
    while let Some(result) = jobs.join_next().await {
        for item_id in result.map_err(|error| StoreError::Internal(error.to_string()))?? {
            claimed_count += 1;
            claimed_ids.insert(item_id);
        }
    }
    let elapsed = started.elapsed();
    assert_eq!(claimed_count, 200);
    assert_eq!(claimed_ids.len(), 200);
    let remaining = store
        .list_items(
            item_query(board.board.id, Some(queued)),
            PageRequest {
                limit: 500,
                after: None,
            },
        )
        .await?;
    assert_eq!(remaining.items.len(), 0);
    Ok(elapsed)
}

/// Hosted mode on board operations: enrollment needs a grant, a hosted
/// dispatch resolves only its member's boards and statuses, and a keyed
/// replay is refused after the member lost the access its write proved.
#[doc(hidden)]
pub async fn hosted_board_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::{
        ForbiddenReason,
        write_scope::{Target, run},
    };
    let owner = context_as(store.as_ref(), "hosted-owner", 1).await?;
    let member = context_as(store.as_ref(), "hosted-member", 1).await?;
    let outsider = context_as(store.as_ref(), "hosted-outsider", 1).await?;
    let id_of = |ctx: &WriteCtx| ctx.actor.id().ok_or(StoreError::Unauthorized);
    let (member_id, outsider_id) = (id_of(&member)?, id_of(&outsider)?);
    let board = store
        .create_board(&owner, board_input("hosted", None)?)
        .await?
        .value;
    let (id, status) = (board.board.id, board.task_statuses[0].id);
    store.join_board(&member, id).await?;
    // Former slugs: one of a board the member cannot see, one of its own.
    let rename = |slug: &str| -> CaseResult<BoardPatch> {
        Ok(BoardPatch {
            slug: Some(BoardSlug::parse(slug)?),
            ..BoardPatch::default()
        })
    };
    let mut boards = Vec::new();
    for (ctx, slug) in [
        (&owner, "hosted-hidden"),
        (&member, "hosted-mine"),
        (&member, "hosted-other"),
    ] {
        let new = board_input(slug, None)?;
        boards.push(store.create_board(ctx, new).await?.value.board.id);
    }
    let (hidden, mine, other) = (boards[0], boards[1], boards[2]);
    store
        .update_board(&owner, hidden, rename("hosted-hidden-new")?)
        .await?;
    store
        .update_board(&member, other, rename("hosted-other-new")?)
        .await?;
    store.set_admin_grants_only(true);
    let slug = BoardRef::Slug(board.board.slug.clone());
    let join = run(
        outsider_id,
        "join_board",
        Target::Global,
        store.join_board(&outsider, id),
    )
    .await;
    assert!(
        matches!(
            join,
            Err(StoreError::Forbidden(
                ForbiddenReason::MembershipGrantRequired
            ))
        ),
        "{join:?}"
    );
    let target = || Target::Board(slug.clone());
    let join = run(
        outsider_id,
        "join_board",
        target(),
        store.join_board(&outsider, id),
    )
    .await;
    assert!(matches!(join, Err(StoreError::NotFound { .. })), "{join:?}");
    let seen = run(
        outsider_id,
        "get_board",
        Target::Global,
        store.resolve_board(&slug),
    )
    .await;
    assert!(matches!(seen, Err(StoreError::NotFound { .. })), "{seen:?}");
    let by_id = StatusRef::Id(status);
    let task = board_core::ItemKind::Task;
    let seen = run(
        outsider_id,
        "get_board",
        Target::Global,
        store.resolve_status(id, task, &by_id),
    )
    .await;
    assert!(matches!(seen, Err(StoreError::NotFound { .. })), "{seen:?}");
    assert_eq!(
        run(
            member_id,
            "get_board",
            Target::Global,
            store.resolve_board(&slug)
        )
        .await?,
        id
    );
    // A reserved slug names its board only to that board's members.
    let mut onto = Vec::new();
    for slug in ["hosted-hidden", "hosted-other"] {
        let write = store.update_board(&member, mine, rename(slug)?);
        let target = Target::Board(BoardRef::Id(mine));
        onto.push(run(member_id, "update_board", target, write).await);
    }
    assert!(
        matches!(
            onto[0],
            Err(StoreError::Conflict(ConflictReason::SlugTaken))
        ),
        "{:?}",
        onto[0]
    );
    assert!(
        matches!(onto[1], Err(StoreError::Conflict(ConflictReason::SlugReserved { board })) if board == other),
        "{:?}",
        onto[1]
    );
    let identity = Idempotency {
        key: IdempotencyKey::parse("hosted-replay")?,
        method: "update_board".into(),
        fingerprint: Fingerprint::from_bytes([3; 32]),
    };
    let keyed = WriteCtx {
        idempotency: Some(identity.clone()),
        ..member.clone()
    };
    let update = || store.update_board(&keyed, id, BoardPatch::default());
    run(member_id, "update_board", target(), update()).await?;
    assert!(
        run(member_id, "update_board", target(), update())
            .await?
            .replayed
    );
    let lookup = || store.lookup_scoped_idempotency(&keyed);
    let fresh = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("hosted-fresh")?,
            ..identity.clone()
        }),
        ..member.clone()
    };
    let miss = || store.lookup_scoped_idempotency(&fresh);
    assert_eq!(
        run(member_id, "update_board", target(), miss()).await?,
        None
    );
    let changed = WriteCtx {
        idempotency: Some(Idempotency {
            fingerprint: Fingerprint::from_bytes([4; 32]),
            ..identity
        }),
        ..member.clone()
    };
    let changed_lookup = || store.lookup_scoped_idempotency(&changed);
    let changed_update = || store.update_board(&changed, id, BoardPatch::default());
    assert!(matches!(
        run(member_id, "update_board", target(), changed_lookup()).await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    assert!(matches!(
        run(member_id, "update_board", target(), changed_update()).await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    assert!(
        run(member_id, "update_board", target(), lookup())
            .await?
            .is_some()
    );
    // Hosted mode has no unscoped lookup.
    let key = IdempotencyKey::parse("hosted-replay")?;
    let fingerprint = Fingerprint::from_bytes([3; 32]);
    let direct =
        store.lookup_idempotency(member_id, &key, "update_board", &fingerprint, Timestamp(1));
    assert!(direct.await.is_err());
    // Hosted members neither leave nor create boards on their own.
    let leave = run(
        member_id,
        "leave_board",
        target(),
        store.leave_board(&member, id),
    )
    .await;
    assert!(
        matches!(
            leave,
            Err(StoreError::Forbidden(
                ForbiddenReason::MembershipGrantRequired
            ))
        ),
        "{leave:?}"
    );
    let created = run(
        member_id,
        "create_board",
        Target::Global,
        store.create_board(&member, board_input("hosted-new", None)?),
    )
    .await;
    assert!(
        matches!(created, Err(StoreError::LocalAdminRequired)),
        "{created:?}"
    );
    // Access is lost: the member leaves while grants are open.
    store.set_admin_grants_only(false);
    store.leave_board(&member, id).await?;
    store.set_admin_grants_only(true);
    assert_eq!(
        run(member_id, "update_board", target(), miss()).await?,
        None
    );
    let write = store.update_board(&fresh, id, BoardPatch::default());
    assert!(matches!(
        run(member_id, "update_board", target(), write).await,
        Err(StoreError::NotFound { .. })
    ));
    let replay = run(member_id, "update_board", target(), update()).await;
    assert!(
        matches!(replay, Err(StoreError::NotFound { .. })),
        "{replay:?}"
    );
    // With no board in the request, the stored proof alone refuses it.
    assert!(matches!(
        run(member_id, "update_board", Target::Global, changed_lookup()).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        run(member_id, "update_board", Target::Global, changed_update()).await,
        Err(StoreError::NotFound { .. })
    ));
    let replay = run(member_id, "update_board", Target::Global, update()).await;
    assert!(
        matches!(replay, Err(StoreError::NotFound { .. })),
        "{replay:?}"
    );
    let lookup = run(member_id, "update_board", target(), lookup()).await;
    assert!(
        matches!(lookup, Err(StoreError::NotFound { .. })),
        "{lookup:?}"
    );
    store.set_admin_grants_only(false);
    // A plain lookup or replay refuses a hosted result: it holds the proof.
    let direct = store
        .lookup_idempotency(member_id, &key, "update_board", &fingerprint, Timestamp(1))
        .await;
    assert!(matches!(direct, Err(StoreError::Internal(_))), "{direct:?}");
    let replay = update().await;
    assert!(matches!(replay, Err(StoreError::Internal(_))), "{replay:?}");
    hosted_ended_access_writes(store.as_ref()).await
}

/// A member whose grant on a board ended writes nothing there: each owner
/// change, comment, reply, wait answer and attachment is refused as a missing
/// target and commits no event, also a take-over that names the owner that
/// the member saw before. With the grant again such writes go through.
async fn hosted_ended_access_writes(store: &dyn Store) -> CaseResult {
    use crate::write_scope::{Target, run};
    let owner = context_as(store, "ended-owner", 1).await?;
    let member = context_as(store, "ended-member", 1).await?;
    let id_of = |ctx: &WriteCtx| ctx.actor.id().ok_or(StoreError::Unauthorized);
    let (owner_id, member_id) = (id_of(&owner)?, id_of(&member)?);
    let lookup = board_core::AgentLookup::Id(member_id);
    let made = store
        .create_board(&owner, board_input("ended", None)?)
        .await?;
    let board = made.value.board.id;
    store.join_board(&member, board).await?;
    let mut new = item_input(board, None, "Owned task", Position::default(), None, None)?;
    new.owner = Some(owner_id);
    let item = store.create_item(&owner, new, None).await?.value.item.id;
    let none = Precondition::default();
    let note = CommentBody::parse("Note")?;
    let comment = CommentKind::Comment;
    let root = store
        .add_comment(&owner, item, note.clone(), comment, None, none)
        .await?
        .value
        .comment
        .id;
    let wait = board_core::SetWaiting {
        agent: member_id,
        question: board_core::WaitingQuestion::parse("Ready?")?,
        questions: None,
    };
    store.set_waiting(&owner, item, wait, none).await?;
    store
        .remove_member(&owner, board, lookup.clone(), false)
        .await?;
    store.set_admin_grants_only(true);

    // The member saw this owner while it held the grant.
    let seen = Precondition {
        if_owner: Some(Some(owner_id)),
        ..none
    };
    let at = || Target::Item(ItemRef::Id(item), None);
    let under = || Target::Item(ItemRef::Id(item), Some(root));
    let on = || Target::Board(BoardRef::Id(board));
    let assign = |owner| SetOwner {
        owner,
        steal: true,
        message: None,
    };
    let claim = ClaimItem {
        owner: member_id,
        to_status: None,
        message: None,
        steal: true,
        reopen: false,
    };
    let release = ReleaseItem {
        steal: true,
        ..ReleaseItem::default()
    };
    let next = |owner| ClaimNext {
        board,
        owner,
        from: Vec::new(),
        to_status: None,
        project: None,
        labels: Vec::new(),
        min_priority: None,
        message: None,
        reopen: false,
    };
    let answer = board_core::AnswerWait {
        wait: None,
        answers: vec![board_core::WaitAnswer {
            question_id: "q1".to_owned(),
            selected: Vec::new(),
            freeform: Some("Yes".to_owned()),
        }],
    };
    let file = |comment, label: &str| {
        attachments::attachment_input(item, comment, label, "note.bin", 1, 100, None)
    };
    let head = store.head().await?;
    let refused = [
        run(
            member_id,
            "set_owner",
            at(),
            store.set_owner(&member, item, assign(Some(member_id)), seen),
        )
        .await
        .map(drop),
        run(
            member_id,
            "set_owner",
            at(),
            store.set_owner(&member, item, assign(None), none),
        )
        .await
        .map(drop),
        run(
            member_id,
            "claim_item",
            at(),
            store.claim_item(&member, item, claim, seen),
        )
        .await
        .map(drop),
        run(
            member_id,
            "release_item",
            at(),
            store.release_item(&member, item, release, none),
        )
        .await
        .map(drop),
        run(
            member_id,
            "claim_next_task",
            on(),
            store.claim_next_task(&member, next(ClaimNextOwner::Unowned(member_id))),
        )
        .await
        .map(drop),
        run(
            member_id,
            "claim_next_owned_task",
            on(),
            store.claim_next_task(&member, next(ClaimNextOwner::Mine)),
        )
        .await
        .map(drop),
        run(
            member_id,
            "add_comment",
            at(),
            store.add_comment(&member, item, note.clone(), comment, None, none),
        )
        .await
        .map(drop),
        run(
            member_id,
            "add_comment",
            under(),
            store.add_comment(&member, item, note.clone(), comment, Some(root), none),
        )
        .await
        .map(drop),
        run(
            member_id,
            "answer_wait",
            at(),
            store.answer_wait(&member, item, answer, none),
        )
        .await
        .map(drop),
        run(
            member_id,
            "attachment.add",
            at(),
            store.add_attachment(&member, file(None, "ended-task")?),
        )
        .await
        .map(drop),
        run(
            member_id,
            "attachment.add",
            under(),
            store.add_attachment(&member, file(Some(root), "ended-note")?),
        )
        .await
        .map(drop),
    ];
    for (index, result) in refused.iter().enumerate() {
        assert!(
            matches!(result, Err(StoreError::NotFound { .. })),
            "write {index}: {result:?}"
        );
    }
    assert_eq!(store.head().await?, head, "a refused write commits nothing");

    store.set_admin_grants_only(false);
    store.add_member(&owner, board, lookup, None).await?;
    store.set_admin_grants_only(true);
    run(
        member_id,
        "set_owner",
        at(),
        store.set_owner(&member, item, assign(Some(member_id)), seen),
    )
    .await?;
    run(
        member_id,
        "add_comment",
        under(),
        store.add_comment(&member, item, note, comment, Some(root), none),
    )
    .await?;
    run(
        member_id,
        "attachment.add",
        at(),
        store.add_attachment(&member, file(None, "ended-task")?),
    )
    .await?;
    run(
        member_id,
        "attachment.add",
        under(),
        store.add_attachment(&member, file(Some(root), "ended-note")?),
    )
    .await?;
    store.set_admin_grants_only(false);
    Ok(())
}

/// A rotated token replaces the old one at once: the old digest finds no
/// agent and cannot write; the new one can.
#[doc(hidden)]
pub async fn token_rotation_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{ActorRef, TokenDigest};
    let old = context_as(store.as_ref(), "rotating", 1).await?;
    let ActorRef::Agent {
        agent,
        token_digest,
    } = old.actor.clone()
    else {
        return Err(StoreError::Unauthorized);
    };
    let digest = TokenDigest::new([0x5a; 32]);
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.rotate_agent_token(&admin, agent.id, digest).await?;
    assert!(store.agent_by_token(&token_digest).await?.is_none());
    assert_eq!(
        store.agent_by_token(&digest).await?.map(|found| found.id),
        Some(agent.id)
    );
    let refused = store
        .create_board(&old, board_input("rotated-old", None)?)
        .await;
    assert!(
        matches!(refused, Err(StoreError::Unauthorized)),
        "{refused:?}"
    );
    let new = WriteCtx {
        actor: ActorRef::Agent {
            agent,
            token_digest: digest,
        },
        ..old
    };
    store
        .create_board(&new, board_input("rotated-new", None)?)
        .await?;
    Ok(())
}

/// The sole active admin of a board cannot leave it; a member can.
#[doc(hidden)]
pub async fn sole_admin_departure_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context_as(store.as_ref(), "sole-admin", 1).await?;
    let member = context_as(store.as_ref(), "departing-member", 1).await?;
    let board = store
        .create_board(&admin, board_input("departure", None)?)
        .await?
        .value
        .board
        .id;
    store.join_board(&member, board).await?;
    let refused = store.leave_board(&admin, board).await;
    assert!(
        matches!(
            refused,
            Err(StoreError::Conflict(ConflictReason::LastAdmin { .. }))
        ),
        "{refused:?}"
    );
    store.leave_board(&member, board).await?;
    let left = store
        .list_boards(PageRequest::first(), member.actor.id())
        .await?;
    assert!(left.items.is_empty(), "{left:?}");
    Ok(())
}

/// A board write with an idempotency key replays its first value and cursor
/// with no new event; the same key with another request is refused.
#[doc(hidden)]
pub async fn idempotent_board_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    let keyed = |bytes| {
        let fingerprint = Fingerprint::from_bytes(bytes);
        context_with_idempotency(
            store.as_ref(),
            300,
            "board-replay",
            "board.create",
            fingerprint,
        )
    };
    let ctx = keyed([1; 32]).await?;
    let first = store
        .create_board(&ctx, board_input("replayed", None)?)
        .await?;
    let head = store.head().await?;
    let again = store
        .create_board(&ctx, board_input("replayed", None)?)
        .await?;
    assert!(!first.replayed && again.replayed && again.events.is_empty());
    assert_eq!((again.value, again.cursor), (first.value, first.cursor));
    assert_eq!(store.head().await?, head);
    let other = keyed([2; 32]).await?;
    let reused = store
        .create_board(&other, board_input("replayed", None)?)
        .await;
    assert!(matches!(
        reused,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    Ok(())
}

/// Concurrent writes commit with one event per `seq`, in order from the
/// head before them, and the log holds the creation of every board.
#[doc(hidden)]
pub async fn concurrent_event_order_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let start = store.head().await?;
    let mut writes = tokio::task::JoinSet::new();
    for n in 0..16 {
        let (store, ctx) = (Arc::clone(&store), ctx.clone());
        writes.spawn(async move {
            store
                .create_board(&ctx, board_input(&format!("order-{n}"), None)?)
                .await
        });
    }
    let mut created = HashSet::new();
    while let Some(write) = writes.join_next().await {
        let write = write.map_err(|error| StoreError::Internal(error.to_string()))??;
        created.insert(write.value.board.id);
    }
    assert_eq!(created.len(), 16);
    let events = store
        .events_after(&start, &EventFilter::default(), 500)
        .await?;
    let first = start.seq.0 + 1;
    let expected: Vec<u64> = (first..first + u64::try_from(events.len()).unwrap_or(0)).collect();
    assert_eq!(
        events.iter().map(|event| event.seq.0).collect::<Vec<_>>(),
        expected
    );
    // Exactly one `board_created` event for each created board.
    let mut logged = BTreeMap::<BoardId, usize>::new();
    for event in &events {
        if let EventBody::BoardCreated { board, .. } = &event.body {
            *logged.entry(board.id).or_default() += 1;
        }
    }
    assert_eq!(logged.keys().copied().collect::<HashSet<_>>(), created);
    assert!(logged.values().all(|count| *count == 1), "{logged:?}");

    let boards: Vec<_> = logged.keys().copied().take(5).collect();
    let item = make_item(&store, boards[0], None, "filtered-event", 2)
        .await?
        .item
        .id;
    // Both boards of the pair get an event after both creations, so a read
    // that returns one board after the other is out of order.
    make_item(&store, boards[1], None, "filtered-event-two", 3).await?;
    let all = store
        .events_after(&start, &EventFilter::default(), 500)
        .await?;
    for (boards, item) in [
        (vec![boards[0]], None),
        (vec![boards[1], boards[0], boards[1]], None),
        (boards.clone(), None),
        (vec![], Some(item)),
        (vec![boards[0]], Some(item)),
        (vec![boards[1], boards[2]], Some(item)),
        (vec![boards[0], boards[1]], Some(item)),
    ] {
        // A small page cuts inside a board; a large one holds every board.
        for limit_u32 in [3_u32, 500] {
            let limit = limit_u32 as usize;
            let expected: Vec<_> = all
                .iter()
                .filter(|event| {
                    (boards.is_empty() || event.board.is_some_and(|id| boards.contains(&id)))
                        && item.is_none_or(|id| event.item == Some(id))
                })
                .take(limit)
                .cloned()
                .collect();
            let filter = EventFilter {
                boards: boards.clone(),
                item,
                member: None,
            };
            assert_eq!(
                store.events_after(&start, &filter, limit_u32).await?,
                expected
            );
            assert_eq!(
                store
                    .events_after_budgeted(&start, &filter, limit_u32)
                    .await?,
                expected
            );
        }
    }
    Ok(())
}

/// Checks private continuations of hosted event scans across withheld rows.
#[doc(hidden)]
pub async fn hosted_event_scan_continuation_contract(store: Arc<dyn Store>) -> CaseResult {
    let writer = context(store.as_ref(), 1).await?;
    let writer = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: writer
                .actor
                .as_agent()
                .ok_or(StoreError::Unauthorized)?
                .clone(),
        },
        ..writer
    };
    let reader = context_as(store.as_ref(), "scan-reader", 1).await?;
    let agent = reader
        .actor
        .id()
        .ok_or_else(|| StoreError::Internal("missing reader".into()))?;
    let mut filter = EventFilter {
        member: Some(agent),
        ..EventFilter::default()
    };
    let initial = store.head().await?;
    match store.events_after_page(&initial, &filter, 1).await {
        Err(StoreError::Unsupported(_)) => return Ok(()),
        result => assert_eq!(result?.events, [] as [Arc<board_core::Event>; 0]),
    }
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..reader
    };
    let visible = make_board(&store, "scan-visible", 1).await?;
    let hidden = make_board(&store, "scan-hidden", 1).await?;
    filter.boards.push(visible.board.id);
    store
        .add_member(
            &admin,
            visible.board.id,
            board_core::AgentLookup::Id(agent),
            None,
        )
        .await?;
    let blocker = make_item(
        &store,
        hidden.board.id,
        Some(hidden.task_statuses[0].id),
        "Scan blocker",
        1,
    )
    .await?
    .item;
    let ItemId::Task(blocker_task) = blocker.id else {
        unreachable!("the fixture makes a task")
    };
    for _ in 0..32 {
        let mut input = item_input(
            visible.board.id,
            None,
            "Scan dependent",
            Position::Bottom,
            None,
            None,
        )?;
        input.dependencies.push(blocker_task);
        store.create_item(&writer, input, None).await?;
    }
    store.set_admin_grants_only(true);
    let from = store.head().await?;
    for n in 0..128 {
        let status = hidden.task_statuses[if n % 2 == 0 { 5 } else { 0 }].id;
        store
            .move_item(
                &writer,
                blocker.id,
                MoveTo {
                    status,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    let (mut filtered, mut pages) = (store.events_after_page(&from, &filter, 1).await?, 0);
    while let Some(next) = filtered.continuation {
        assert!(pages < 64 && filtered.events.is_empty());
        filtered = store.events_after_page(&next, &filter, 1).await?;
        assert_ne!(filtered.continuation, Some(next));
        pages += 1;
    }
    assert_eq!(filtered.events, [] as [Arc<board_core::Event>; 0]);

    let mut visible_events = Vec::new();
    for title in ["First visible event", "Second visible event"] {
        let visible = store
            .create_item(
                &writer,
                item_input(visible.board.id, None, title, Position::Bottom, None, None)?,
                None,
            )
            .await?;
        visible_events.push(visible.cursor.seq);
    }
    let first = store.events_after_page(&from, &filter, 1).await?;
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].seq, visible_events[0]);
    let continuation = first
        .continuation
        .ok_or_else(|| StoreError::Internal("missing event continuation".into()))?;
    assert_ne!(continuation.seq, visible_events[0]);
    let repeated = store.events_after_page(&from, &filter, 1).await?;
    assert_eq!(repeated.continuation, Some(continuation));
    let mut wrong = filter.clone();
    wrong.boards.clear();
    assert!(matches!(
        store.events_after_page(&continuation, &wrong, 10).await,
        Err(StoreError::SnapshotRequired)
    ));
    let mut wrong = filter.clone();
    wrong.member = writer.actor.id();
    assert!(matches!(
        store.events_after_page(&continuation, &wrong, 10).await,
        Err(StoreError::SnapshotRequired)
    ));
    // A caller with access to the same board has its own continuation slots.
    let mut other = wrong.clone();
    for _ in 0..40 {
        other.boards = vec![visible.board.id, BoardId::new()];
        assert!(
            store
                .events_after_page(&from, &other, 1)
                .await?
                .continuation
                .is_some()
        );
    }
    assert!(matches!(
        store.check_cursor(&continuation).await,
        Err(StoreError::SnapshotRequired)
    ));
    for _ in 0..2 {
        let next = store.events_after_page(&continuation, &filter, 10).await?;
        assert_eq!(
            next.events
                .iter()
                .map(|event| event.seq)
                .collect::<Vec<_>>(),
            vec![visible_events[1]]
        );
        assert!(next.continuation.is_none());
    }

    // A continuation that the caller's own later scans evict before its
    // delivery cursor is bound has no delivery cursor. The page's delivered
    // durable cursor still resumes the scan.
    let page = store.events_after_page(&from, &filter, 1).await?;
    let token = page
        .continuation
        .ok_or_else(|| StoreError::Internal("missing event continuation".into()))?;
    let delivered = page
        .events
        .last()
        .map_or(page.durable_after, |event| Cursor {
            store_id: store.store_id(),
            seq: event.seq,
            tag: event.tag,
        });
    let mut crowd = filter.clone();
    for _ in 0..40 {
        crowd.boards = vec![visible.board.id, BoardId::new()];
        assert!(
            store
                .events_after_page(&from, &crowd, 1)
                .await?
                .continuation
                .is_some()
        );
    }
    assert!(matches!(
        store.events_after_page(&token, &filter, 10).await,
        Err(StoreError::SnapshotRequired)
    ));
    assert!(matches!(
        store.event_delivery_cursor(token, &filter, delivered),
        Err(StoreError::SnapshotRequired)
    ));
    let next = store.events_after_page(&delivered, &filter, 10).await?;
    assert_eq!(
        next.events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![visible_events[1]]
    );
    Ok(())
}

/// Checks the event feed, cursor validation, ordered event replay, and filters.
#[doc(hidden)]
pub async fn events_feed_cursor_contract(store: Arc<dyn Store>) -> CaseResult {
    assert_eq!(EVENT_FEED_CAPACITY, 4096);
    let ctx = context(store.as_ref(), 200).await?;
    let from_start = store.head().await?;
    let mut feed = store.feed();
    let written = store
        .create_board(&ctx, board_input("event-board", None)?)
        .await?;
    assert_ne!(written.events.len(), 0);
    for expected in &written.events {
        let received = feed.recv().await.map_err(|error| {
            StoreError::Internal(format!(
                "event feed failed before all writes arrived: {error}"
            ))
        })?;
        assert_eq!(&received, expected);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), feed.recv())
            .await
            .is_err(),
        "feed contained an event outside the committed board batch"
    );
    assert!(
        written
            .events
            .windows(2)
            .all(|events| events[0].seq.0 + 1 == events[1].seq.0)
    );
    assert_eq!(store.head().await?, written.cursor);
    store.check_cursor(&written.cursor).await?;
    store.check_cursor(&Cursor::start(store.store_id())).await?;
    let all = store
        .events_after(&from_start, &EventFilter::default(), 500)
        .await?;
    assert_eq!(all.len(), written.events.len());
    assert_eq!(
        all.first().map(|event| event.seq),
        written.events.first().map(|e| e.seq)
    );
    assert!(
        all.windows(2)
            .all(|events| events[0].seq.0 + 1 == events[1].seq.0)
    );
    let board_id = written.value.board.id;
    let board_events = store
        .events_after(
            &from_start,
            &EventFilter {
                boards: vec![board_id],
                item: None,
                member: None,
            },
            500,
        )
        .await?;
    assert_eq!(board_events.len(), written.events.len());
    let no_item_events = store
        .events_after(
            &from_start,
            &EventFilter {
                boards: vec![board_id],
                item: Some(ItemId::Task(board_core::TaskId::new())),
                member: None,
            },
            500,
        )
        .await?;
    assert_eq!(no_item_events.len(), 0);

    let item = store
        .create_item(
            &context(store.as_ref(), 201).await?,
            item_input(
                board_id,
                None,
                "filtered-item",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?;
    for expected in &item.events {
        assert_eq!(feed.recv().await, Ok(Arc::clone(expected)));
    }
    let item_events = store
        .events_after(
            &from_start,
            &EventFilter {
                boards: vec![board_id],
                item: Some(item.value.item.id),
                member: None,
            },
            500,
        )
        .await?;
    assert_eq!(item_events.len(), item.events.len());
    assert!(
        item_events
            .iter()
            .all(|event| event.item == Some(item.value.item.id))
    );
    assert!(matches!(
        store
            .events_after(&written.cursor, &EventFilter::default(), 0)
            .await,
        Err(StoreError::Invalid(_))
    ));
    // The budgeted read (MCP Events polls) returns the same events, with the
    // same filters and the same cursor checks.
    for filter in [
        EventFilter::default(),
        EventFilter {
            boards: vec![board_id],
            item: Some(item.value.item.id),
            member: None,
        },
    ] {
        assert_eq!(
            store
                .events_after_budgeted(&from_start, &filter, 500)
                .await?,
            store.events_after(&from_start, &filter, 500).await?
        );
    }
    let cut = store
        .events_after_budgeted(&from_start, &EventFilter::default(), 2)
        .await?;
    assert_eq!(cut.len(), 2);

    let private = store
        .create_board(
            &context_as(store.as_ref(), "private-log-owner", 202).await?,
            board_input("private-log", None)?,
        )
        .await?;
    let member = ctx.actor.as_agent().ok_or(StoreError::Unauthorized)?.id;
    let scoped = EventFilter {
        member: Some(member),
        ..EventFilter::default()
    };
    assert_eq!(
        store.events_after(&from_start, &scoped, 500).await?.len(),
        written.events.len() + item.events.len()
    );
    assert_eq!(
        store
            .events_after_budgeted(&item.cursor, &scoped, 1)
            .await?,
        Vec::<Arc<Event>>::new()
    );
    assert_eq!(
        store.events_after(&private.cursor, &scoped, 1).await?,
        Vec::<Arc<Event>>::new()
    );

    let wrong_board = Cursor::start(StoreId::new());
    assert!(matches!(
        store.check_cursor(&wrong_board).await,
        Err(StoreError::SnapshotRequired)
    ));
    let wrong_tag = Cursor {
        store_id: written.cursor.store_id,
        seq: written.cursor.seq,
        tag: EventTag(written.cursor.tag.0.wrapping_add(1)),
    };
    assert!(matches!(
        store.check_cursor(&wrong_tag).await,
        Err(StoreError::SnapshotRequired)
    ));
    assert!(matches!(
        store
            .events_after(&wrong_tag, &EventFilter::default(), 10)
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    assert!(matches!(
        store
            .events_after_budgeted(&wrong_tag, &EventFilter::default(), 10)
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    let head = store.head().await?;
    let missing_seq = Cursor {
        store_id: head.store_id,
        seq: Seq(head.seq.0.saturating_add(100)),
        tag: EventTag(u32::MAX),
    };
    assert!(matches!(
        store.check_cursor(&missing_seq).await,
        Err(StoreError::SnapshotRequired)
    ));
    assert!(matches!(
        store
            .events_after(&missing_seq, &EventFilter::default(), 10)
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    Ok(())
}

/// Checks the lagged and closed mappings on a feed created from a broadcast receiver.
#[doc(hidden)]
pub async fn feed_error_contract(_store: Arc<dyn Store>) -> CaseResult {
    let (sender, receiver) = tokio::sync::broadcast::channel(1);
    let mut feed = EventFeed::new(receiver);
    let first = test_event(1);
    let second = test_event(2);
    sender
        .send(Arc::new(first))
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    sender
        .send(Arc::new(second))
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(feed.recv().await, Err(FeedError::Lagged(1)));

    let (sender, receiver) = tokio::sync::broadcast::channel(1);
    let mut feed = EventFeed::new(receiver);
    drop(sender);
    assert_eq!(feed.recv().await, Err(FeedError::Closed));
    message_feed_contract(test_event(1)).await?;
    message_feed_contract(board_core::InboxEvent {
        recipient: AgentId::new(),
        seq: Seq(1),
        tag: EventTag(1),
        at: Timestamp(1),
        redacted: false,
        body: board_core::InboxEventBody::FavoritesChanged {},
    })
    .await
}

async fn message_feed_contract<T: Clone + PartialEq + std::fmt::Debug>(event: T) -> CaseResult {
    use crate::{DrainStatus, FeedMessage};
    let (sender, receiver) = tokio::sync::broadcast::channel(2);
    let mut feed = crate::Feed::from_messages(receiver);
    let send = |message| {
        sender
            .send(message)
            .map_err(|_| StoreError::Internal("feed closed".into()))
    };
    let event = Arc::new(event);
    send(FeedMessage::Resync)?;
    send(FeedMessage::Event(Arc::clone(&event)))?;
    assert_eq!(feed.recv().await, Err(FeedError::Lagged(0)));
    assert_eq!(feed.recv().await, Ok(event));
    send(FeedMessage::Resync)?;
    assert_eq!(feed.drain_ready(2), DrainStatus::Changed);
    assert_eq!(feed.drain_ready(2), DrainStatus::Idle);
    for _ in 0..3 {
        send(FeedMessage::Resync)?;
    }
    assert_eq!(feed.recv().await, Err(FeedError::Lagged(1)));
    assert_eq!(feed.drain_ready(1), DrainStatus::Overflow);
    assert_eq!(feed.drain_ready(2), DrainStatus::Changed);
    drop(sender);
    assert_eq!(feed.recv().await, Err(FeedError::Closed));
    Ok(())
}

fn test_event(seq: u64) -> Event {
    Event {
        seq: Seq(seq),
        tag: EventTag(u32::try_from(seq).unwrap_or(u32::MAX)),
        at: Timestamp(i64::try_from(seq).unwrap_or(i64::MAX)),
        actor: None,
        actor_name: "local-admin".into(),
        actor_parent: None,
        via: None,
        board: None,
        item: None,
        body: EventBody::BoardDeleted {
            board_id: BoardId::new(),
        },
        surface: None,
        client_session: None,
        redacted: false,
    }
}

/// Runs the cases sequentially, creating a fresh store for each case.
pub async fn run_all<F, Fut>(factory: F) -> CaseResult
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn Store>>,
{
    favorites_contract(factory().await).await?;
    board_delete_favorites_contract(factory().await).await?;
    attachment_crud_contract(factory().await).await?;
    attachment_key_contract(factory().await).await?;
    attachment_if_board_contract(factory().await).await?;
    attachment_permissions_contract(factory().await).await?;
    attachment_quota_contract(factory().await).await?;
    attachment_comment_limit_contract(factory().await).await?;
    attachment_idempotency_contract(factory().await).await?;
    attachment_total_usage_contract(factory().await).await?;
    attachment_storage_full_contract(factory().await).await?;
    idempotency_method_contract(factory().await).await?;
    attachment_usage_contract(factory().await).await?;
    hosted_delete_replay_after_parent_delete_contract(factory().await).await?;
    attachment_owner_activity_contract(factory().await).await?;
    attachment_quota_race_and_backup_contract(factory().await).await?;
    move_board_identity_aliases_history_contract(factory().await).await?;
    Box::pin(move_board_status_associations_contract(factory().await)).await?;
    move_board_duplicate_cards_contract(factory().await).await?;
    move_board_dependencies_and_quota_contract(factory().await).await?;
    move_board_people_notifications_contract(factory().await).await?;
    move_board_permissions_contract(factory().await).await?;
    move_board_member_limit_contract(factory().await).await?;
    move_board_hosted_enrollment_contract(factory().await).await?;
    atomic_key_replay_contract(factory().await).await?;
    status_category_completion_contract(factory().await).await?;
    label_membership_counter_races_contract(factory().await).await?;
    bounds_contract(factory().await).await?;
    claim_next_filters_contract(factory().await).await?;
    membership_ownership_contract(factory().await).await?;
    expired_item_owner_release_contract(factory().await).await?;
    hosted_retained_owner_claim_contract(factory().await).await?;
    hosted_keyed_create_retry_contract(factory().await).await?;
    hosted_existing_key_replay_contract(factory().await).await?;
    hosted_keyed_board_delete_replay_contract(factory().await).await?;
    hosted_retry_of_local_write_contract(factory().await).await?;
    hosted_keyed_item_delete_replay_contract(factory().await).await?;
    unresolved_mentions_contract(factory().await).await?;
    member_item_statuses_contract(factory().await).await?;
    board_aliases_contract(factory().await).await?;
    Box::pin(board_roles_admin_operations_contract(factory().await)).await?;
    board_move_policy_contract(factory().await).await?;
    estimate_scale_contract(factory().await).await?;
    Box::pin(estimate_write_contract(factory().await)).await?;
    estimate_move_board_contract(factory().await).await?;
    estimate_scale_race_contract(factory().await).await?;
    due_write_contract(factory().await).await?;
    due_move_board_contract(factory().await).await?;
    board_roles_last_admin_contract(factory().await).await?;
    admin_on_behalf_of_event_and_self_notice_contract(factory().await).await?;
    projects_messages_instructions_contract(factory().await).await?;
    label_catalog_contract(factory().await).await?;
    labels_contract(factory().await).await?;
    stale_credential_writes_contract(factory().await).await?;
    shared_board_members_contract(factory().await).await?;
    member_board_reads_contract(factory().await).await?;
    released_alias_keyed_retry_contract(factory().await).await?;
    list_boards_member_filter_contract(factory().await).await?;
    agents_contract(factory().await).await?;
    delegate_expiry_contract(factory().await).await?;
    write_time_expiry_contract(factory().await).await?;
    identity_attribution_contract(factory().await).await?;
    move_rerank_old_rank_contract(factory().await).await?;
    item_page_status_anchor_contract(factory().await).await?;
    Box::pin(unified_column_contract(factory().await)).await?;
    Box::pin(query_items_filter_contract(factory().await)).await?;
    Box::pin(query_items_order_contract(factory().await)).await?;
    Box::pin(query_items_small_set_contract(factory().await)).await?;
    Box::pin(filter_catalog_contract(factory().await)).await?;
    Box::pin(query_groups_contract(factory().await)).await?;
    Box::pin(facet_counts_contract(factory().await)).await?;
    Box::pin(stats_contract(factory().await)).await?;
    Box::pin(stats_member_scoping_contract(factory().await)).await?;
    Box::pin(newest_first_contract(factory().await)).await?;
    Box::pin(grouped_paging_change_contract(factory().await)).await?;
    Box::pin(title_search_contract(factory().await)).await?;
    board_status_contract(factory().await).await?;
    precondition_and_retry_races_contract(factory().await).await?;
    Box::pin(wait_identity_contract(factory().await)).await?;
    snapshot_read_race_contract(factory().await).await?;
    Box::pin(query_items_paging_race_contract(factory().await)).await?;
    Box::pin(query_items_scope_snapshot_contract(factory().await)).await?;
    Box::pin(grouped_scope_snapshot_contract(factory().await)).await?;
    move_board_races_contract(factory().await).await?;
    Box::pin(open_child_count_contract(factory().await)).await?;
    open_child_count_races_contract(factory().await).await?;
    Box::pin(item_patch_and_timestamps_contract(factory().await)).await?;
    Box::pin(owner_activity_refresh_contract(factory().await)).await?;
    write_surface_contract(factory().await).await?;
    delivery_repoint_contract(factory().await).await?;
    owner_activity_queries_contract(factory().await).await?;
    inbox_board_access_local_contract(factory().await).await?;
    Box::pin(multi_wait_contract(factory().await)).await?;
    Box::pin(waiting_on_contract(factory().await)).await?;
    Box::pin(structured_wait_contract(factory().await)).await?;
    structured_wait_answer_race_contract(factory().await).await?;
    Box::pin(wait_reactivate_contract(factory().await)).await?;
    wait_reactivate_concurrency_contract(factory().await).await?;
    Box::pin(wait_reactivate_stored_text_contract(factory().await)).await?;
    Box::pin(wait_target_expired_contract(factory().await)).await?;
    Box::pin(wait_target_expired_stored_text_contract(factory().await)).await?;
    Box::pin(wait_target_expired_concurrency_contract(factory().await)).await?;
    Box::pin(wait_target_expired_delivery_contract(factory().await)).await?;
    wait_answered_comment_delete_contract(factory().await).await?;
    wait_lookup_ignores_custom_field_contract(factory().await).await?;
    wait_reactivate_duplicate_active_contract(factory().await).await?;
    wait_reactivate_attachment_context_board_contract(factory().await).await?;
    disable_agent_releases_owned_items_contract(factory().await).await?;
    heartbeat_idempotency_contract(factory().await).await?;
    heartbeat_steal_race_contract(factory().await).await?;
    item_change_values_contract(factory().await).await?;
    owner_and_subscriber_history_contract(factory().await).await?;
    activity_filters_refused_for_members(factory().await).await?;
    activity_paging_filters_and_scope_contract(factory().await).await?;
    activity_hosted_grant_first_contract(factory().await).await?;
    project_activity_history_contract(factory().await).await?;
    item_history_since_cursor_contract(factory().await).await?;
    description_revisions_contract(factory().await).await?;
    history_keyed_replay_race_contract(factory().await).await?;
    optional_history_fields_compatibility_contract(factory().await).await?;
    pull_request_mutations_contract(factory().await).await?;
    pull_request_search_contract(factory().await).await?;
    Box::pin(waiting_on_search_contract(factory().await)).await?;
    pull_request_add_race_contract(factory().await).await?;
    Box::pin(dependencies_contract(factory().await)).await?;
    Box::pin(cross_board_dependency_contract(factory().await)).await?;
    Box::pin(dependency_counter_maintenance_contract(factory().await)).await?;
    dependency_notifications_contract(factory().await).await?;
    claim_next_dependencies_contract(factory().await).await?;
    dependency_cycle_race_contract(factory().await).await?;
    Box::pin(cross_board_dependency_recount_contract(factory().await)).await?;
    member_history_dependency_counts_contract(factory().await).await?;
    duplicate_repoint_large_closure_contract(factory().await).await?;
    hosted_dependent_capacity_contract(factory().await).await?;
    Box::pin(status_delete_rank_contract(factory().await)).await?;
    pagination_board_contract(factory().await).await?;
    viewer_role_contract(factory().await).await?;
    client_session_contract(factory().await).await?;
    Box::pin(comments_counters_contract(factory().await)).await?;
    commit_generation_contract(factory().await).await?;
    Box::pin(mentions_side_effects_and_current_search_contract(
        factory().await,
    ))
    .await?;
    mentions_pair_rate_limit_and_replay_contract(factory().await).await?;
    mentions_rate_limited_comment_fallback_contract(factory().await).await?;
    mentions_notice_routing_and_hourly_cap_contract(factory().await).await?;
    mentions_resolution_bounds_contract(factory().await).await?;
    mentions_caps_changes_and_mentioners_contract(factory().await).await?;
    mentions_concurrent_subscriber_limit_contract(factory().await).await?;
    Box::pin(creator_subscription_contract(factory().await)).await?;
    Box::pin(duplicate_mark_and_reopen_contract(factory().await)).await?;
    Box::pin(duplicate_status_role_contract(factory().await)).await?;
    related_items_contract(factory().await).await?;
    resolve_items_contract(factory().await).await?;
    Box::pin(duplicate_dependency_repoint_contract(factory().await)).await?;
    Box::pin(duplicate_permission_and_races_contract(factory().await)).await?;
    Box::pin(duplicate_replacement_and_deletion_contract(factory().await)).await?;
    default_categories_contract(factory().await).await?;
    Box::pin(claim_next_ordering_contract(factory().await)).await?;
    let _elapsed = claim_next_concurrency_contract(factory().await).await?;
    events_feed_cursor_contract(factory().await).await?;
    concurrent_event_order_contract(factory().await).await?;
    idempotent_board_replay_contract(factory().await).await?;
    hosted_board_scope_contract(factory().await).await?;
    hosted_notice_scope_contract(factory().await).await?;
    hosted_delivery_retry_scope_contract(factory().await).await?;
    Box::pin(wait_delivery_source_deletion_contract(factory().await)).await?;
    Box::pin(hosted_wait_delivery_retry_contract(factory().await)).await?;
    hosted_inbox_board_filter_contract(factory().await).await?;
    hosted_delivery_scope_contract(factory().await).await?;
    hosted_delivery_notice_text_contract(factory().await).await?;
    hosted_new_comment_notice_grant_contract(factory().await).await?;
    hosted_delivery_watch_contract(factory().await).await?;
    hosted_duplicate_summary_contract(factory().await).await?;
    hosted_inbox_scope_contract(factory().await).await?;
    token_rotation_contract(factory().await).await?;
    sole_admin_departure_contract(factory().await).await?;
    feed_error_contract(factory().await).await?;
    Box::pin(item_key_precondition_contract(factory().await)).await?;
    idempotency_contract(factory().await).await?;
    idempotency_lookup_contract(factory().await).await?;
    wiki_board_delete_contract(factory().await).await?;
    Box::pin(wiki_append_contract(factory().await)).await?;
    wiki_revision_byte_limits_contract(factory().await).await?;
    Box::pin(wiki_revision_keyed_replay_contract(factory().await)).await?;
    milestone_catalog_contract(factory().await).await?;
    Box::pin(milestone_assignment_and_delete_contract(factory().await)).await?;
    Box::pin(milestone_exit_and_redaction_contract(factory().await)).await?;
    Ok(())
}

/// Checks personal order, lost access and a save from a second window.
#[doc(hidden)]
pub async fn board_order_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};

    let first = make_board(&store, "order-first", 1).await?.board.id;
    let second = make_board(&store, "order-second", 2).await?.board.id;
    let owner = context(store.as_ref(), 3).await?;
    let reader = context_as(store.as_ref(), "order-reader", 4).await?;
    let agent = reader.actor.id().ok_or(StoreError::Unauthorized)?;
    let save = |ids, revision| {
        run(
            agent,
            "set_board_order",
            Target::Global,
            store.set_board_order(&reader, ids, revision),
        )
    };
    let read = || store.get_board_order(&reader.actor);
    let a = read().await?;
    let b = read().await?;
    assert_eq!(a, board_core::board::BoardOrder::default());
    assert!(matches!(
        save(vec![first, first], 0).await,
        Err(StoreError::Invalid(_))
    ));
    let before = store.head().await?;
    let private = store.inbox_head(agent).await?;
    let (one, two) = tokio::join!(
        save(vec![second, first], a.revision),
        save(vec![first, second], b.revision),
    );
    let conflict = StoreError::Conflict(ConflictReason::BoardOrderChanged);
    let (saved, ids) = match (one, two) {
        (Ok(saved), Err(error)) if error == conflict => (saved, [second, first]),
        (Err(error), Ok(saved)) if error == conflict => (saved, [first, second]),
        results => panic!("expected one save and one revision conflict: {results:?}"),
    };
    assert_eq!(saved.cursor, before);
    assert_eq!(store.inbox_head(agent).await?, private);
    assert_eq!(saved.value, 1);
    let current = read().await?;
    assert_eq!(current.ids, ids);
    assert_eq!(save(current.ids, current.revision).await?.value, 1);
    assert_eq!(
        store.get_board_order(&owner.actor).await?,
        board_core::board::BoardOrder::default()
    );
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..reader.clone()
    };
    assert_eq!(
        store.get_board_order(&admin.actor).await,
        Err(StoreError::Unauthorized)
    );
    assert_eq!(
        store.set_board_order(&admin, vec![], 0).await,
        Err(StoreError::Unauthorized)
    );
    store
        .add_member(&owner, first, board_core::AgentLookup::Id(agent), None)
        .await?;
    store.set_admin_grants_only(true);
    assert_eq!(read().await?.ids, [first]);
    assert!(matches!(
        save(vec![first, second], 1).await,
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(save(vec![first], 1).await?.value, 2);
    assert_eq!(read().await?.ids, [first]);
    Ok(())
}

/// Expands backend-neutral contract cases into independent multi-thread Tokio tests.
///
/// The factory must be a zero-argument async expression returning a fresh
/// `Arc<dyn Store>`. The `with_guard` arm accepts `(Arc<dyn Store>, G)` and
/// keeps the guard alive for the duration of each test.
#[cfg(feature = "conformance")]
#[macro_export]
macro_rules! conformance_tests {
    ($factory:expr) => {
        $crate::__conformance_tests!($factory, store, store);
    };
    ($factory:expr, with_guard) => {
        $crate::__conformance_tests!($factory, (store, _guard), store);
    };
}

/// Implementation detail of [`conformance_tests!`].
#[cfg(feature = "conformance")]
#[doc(hidden)]
#[macro_export]
macro_rules! __conformance_tests {
    ($factory:expr, $pattern:pat, $store:ident) => {
        mod board_store_conformance {
            #[tokio::test(flavor = "multi_thread")]
            async fn board_order_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_order_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn favorites_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::favorites_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn board_delete_favorites_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_delete_favorites_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_crud_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_crud_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_key_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_key_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_if_board_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_if_board_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_permissions_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_permissions_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_quota_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_quota_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_comment_limit_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_comment_limit_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_idempotency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_idempotency_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_total_usage_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_total_usage_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_storage_full_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_storage_full_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn idempotency_method_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::idempotency_method_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_quota_race_and_backup_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_quota_race_and_backup_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_delete_replay_after_parent_delete() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_delete_replay_after_parent_delete_contract($store)
                    .await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_usage_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_usage_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn attachment_owner_activity_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::attachment_owner_activity_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn title_search_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::title_search_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn unified_column_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::unified_column_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_items_filter_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_items_filter_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_items_order_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_items_order_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_groups_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_groups_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn facet_counts_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::facet_counts_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn stats_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::stats_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn stats_member_scoping_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::stats_member_scoping_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn newest_first_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::newest_first_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn grouped_paging_change_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::grouped_paging_change_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_items_small_set_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_items_small_set_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn filter_catalog_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::filter_catalog_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_items_paging_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_items_paging_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn query_items_scope_snapshot_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::query_items_scope_snapshot_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn grouped_scope_snapshot_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::grouped_scope_snapshot_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn pull_request_mutations_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::pull_request_mutations_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn pull_request_search_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::pull_request_search_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn waiting_on_search_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::waiting_on_search_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn pull_request_add_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::pull_request_add_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn dependencies_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::dependencies_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn cross_board_dependency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::cross_board_dependency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn dependency_counter_maintenance_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::dependency_counter_maintenance_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn dependency_notifications_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::dependency_notifications_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn claim_next_dependencies_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::claim_next_dependencies_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn cross_board_dependency_recount_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::cross_board_dependency_recount_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn member_history_dependency_counts_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::member_history_dependency_counts_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_repoint_large_closure_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_repoint_large_closure_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_dependent_capacity_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_dependent_capacity_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn dependency_cycle_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::dependency_cycle_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_batch_cap_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_batch_cap_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_quiet_window_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_quiet_window_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lease_reclaim_notice_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lease_reclaim_notice_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_one_pass_reclaims_two_expired_batches() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_one_pass_reclaims_two_expired_batches($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lease_renewal_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lease_renewal_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_hook_ack_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_hook_ack_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_outbox_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_outbox_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_exclusion_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_exclusion_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_exclusion_lift_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_exclusion_lift_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_wait_accounting_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_wait_accounting_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_degrade_escalation_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_degrade_escalation_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_escalate_to_validation_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_escalate_to_validation_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_probe_schedule_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_probe_schedule_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_last_delivery_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_last_delivery_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn agents_sharing_a_board_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::agents_sharing_a_board_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_last_error_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_last_error_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_recovery_drain_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_recovery_drain_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_recovery_rearm_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_recovery_rearm_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_repoint_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_repoint_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_probe_claim_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_probe_claim_race_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_hook_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_hook_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_reclaim_disable_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_reclaim_disable_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_overflow_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_overflow_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_keyed_replay_and_settings_patch_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_keyed_replay_and_settings_patch_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_urgency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_urgency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_failure_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_failure_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_always_immediate_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_always_immediate_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_order_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_order_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delivery_lanes_quiet_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delivery_lanes_quiet_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_direct_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_direct_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn send_message_expired_recipient_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::send_message_expired_recipient_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_notifications_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_notifications_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_board_access_local_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_board_access_local_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_threads_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_threads_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_watch_levels_and_membership_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_watch_levels_and_membership_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_watch_deduplication_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_watch_deduplication_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_watch_membership_cleanup_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_watch_membership_cleanup_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_watch_create_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_watch_create_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_watch_expiry_boundary_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_watch_expiry_boundary_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn admin_on_behalf_of_event_and_self_notice_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::admin_on_behalf_of_event_and_self_notice_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn multi_wait_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::multi_wait_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn waiting_on_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::waiting_on_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn structured_wait_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::structured_wait_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn structured_wait_answer_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::structured_wait_answer_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_reactivate_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_reactivate_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_reactivate_concurrency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_reactivate_concurrency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_reactivate_stored_text_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_reactivate_stored_text_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_target_expired_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_target_expired_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_target_expired_stored_text_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_target_expired_stored_text_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_target_expired_concurrency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_target_expired_concurrency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_target_expired_delivery_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_target_expired_delivery_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_answered_comment_delete_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_answered_comment_delete_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_lookup_ignores_custom_field_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_lookup_ignores_custom_field_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_reactivate_duplicate_active_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_reactivate_duplicate_active_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_reactivate_attachment_context_board_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_reactivate_attachment_context_board_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn inbox_retention_horizon_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::inbox_retention_horizon_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn atomic_key_replay() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::atomic_key_replay_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn status_category_completion() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::status_category_completion_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn label_membership_counter_races() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::label_membership_counter_races_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn bounds() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::bounds_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn claim_next_filters() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::claim_next_filters_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn membership_ownership() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::membership_ownership_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn expired_item_owner_release() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::expired_item_owner_release_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_keyed_board_delete_replay() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_keyed_board_delete_replay_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_retry_of_local_write_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_retry_of_local_write_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_keyed_item_delete_replay() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_keyed_item_delete_replay_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_retained_owner_claim() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_retained_owner_claim_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_keyed_create_retry() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_keyed_create_retry_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_existing_key_replay() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_existing_key_replay_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn unresolved_mentions() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::unresolved_mentions_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn member_item_statuses() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::member_item_statuses_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn board_aliases() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_aliases_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn board_roles_admin_operations() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::board_roles_admin_operations_contract($store)).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn board_move_policy() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_move_policy_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn estimate_scale() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::estimate_scale_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn estimate_write() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::estimate_write_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn estimate_move_board() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::estimate_move_board_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn estimate_scale_race() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::estimate_scale_race_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn due_write() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::due_write_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn due_move_board() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::due_move_board_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn board_roles_last_admin() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_roles_last_admin_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn projects_messages_instructions() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::projects_messages_instructions_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn label_catalog() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::label_catalog_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn labels() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::labels_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn stale_credential_writes() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::stale_credential_writes_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn list_boards_member_filter_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::list_boards_member_filter_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn agents() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::agents_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn delegate_expiry() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delegate_expiry_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn write_time_expiry() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::write_time_expiry_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn shared_board_members() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::shared_board_members_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn member_board_reads() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::member_board_reads_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn released_alias_keyed_retry() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::released_alias_keyed_retry_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn identity_attribution() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::identity_attribution_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn move_rerank_old_rank_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_rerank_old_rank_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_page_status_anchor_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_page_status_anchor_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_status_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_status_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn events_feed_cursor_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::events_feed_cursor_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_event_scan_continuation_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_event_scan_continuation_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn concurrent_event_order_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::concurrent_event_order_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn idempotent_board_replay_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::idempotent_board_replay_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_board_scope_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_board_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_notice_scope_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_notice_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_delivery_retry_scope_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_delivery_retry_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_delivery_source_deletion_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_delivery_source_deletion_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_wait_delivery_retry_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_wait_delivery_retry_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_inbox_board_filter_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_inbox_board_filter_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_delivery_scope_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_delivery_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_delivery_notice_text_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_delivery_notice_text_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_new_comment_notice_grant_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_new_comment_notice_grant_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_delivery_watch_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_delivery_watch_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_duplicate_summary_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_duplicate_summary_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hosted_inbox_scope_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::hosted_inbox_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn token_rotation_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::token_rotation_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn sole_admin_departure_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::sole_admin_departure_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn feed_error_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::feed_error_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_key_precondition_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_key_precondition_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn idempotency_lookup_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::idempotency_lookup_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn idempotency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::idempotency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn precondition_and_retry_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::precondition_and_retry_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wait_identity_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wait_identity_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn snapshot_read_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::snapshot_read_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn open_child_count_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::open_child_count_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn open_child_count_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::open_child_count_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_thread_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_thread_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_edit_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_edit_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_edit_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_edit_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_delete_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_delete_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn commit_generation_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::commit_generation_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_delete_redaction_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_delete_redaction_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn board_delete_redaction_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::board_delete_redaction_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_delete_quote_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_delete_quote_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_delete_quote_subject_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_delete_quote_subject_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_delete_former_canonical_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_delete_former_canonical_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_delete_purged_summary_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_delete_purged_summary_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn delete_blob_erasure_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::delete_blob_erasure_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_edit_participants_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_edit_participants_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comment_reactions_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comment_reactions_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_patch_and_timestamps_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_patch_and_timestamps_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn owner_activity_refresh_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::owner_activity_refresh_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn write_surface_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::write_surface_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn owner_activity_queries_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::owner_activity_queries_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn disable_agent_releases_owned_items_contract() -> Result<(), $crate::StoreError>
            {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::disable_agent_releases_owned_items_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn heartbeat_idempotency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::heartbeat_idempotency_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn heartbeat_steal_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::heartbeat_steal_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn owner_transitions_and_release_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::owner_transitions_and_release_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn owner_preconditions_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::owner_preconditions_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn done_claim_reopen_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::done_claim_reopen_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn set_owner_to_self_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::set_owner_to_self_race_contract($store).await
            }
            #[tokio::test(flavor = "multi_thread")]
            async fn if_owner_handoff_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::if_owner_handoff_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_change_values_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_change_values_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn owner_and_subscriber_history_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::owner_and_subscriber_history_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn activity_filters_refused_for_members() -> Result<(), $crate::StoreError>
            {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::activity_filters_refused_for_members($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn activity_paging_filters_and_scope_contract() -> Result<(), $crate::StoreError>
            {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::activity_paging_filters_and_scope_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn activity_hosted_grant_first_contract()
                -> Result<(), $crate::StoreError>
            {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::activity_hosted_grant_first_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn project_activity_history_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::project_activity_history_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn item_history_since_cursor_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::item_history_since_cursor_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn description_revisions_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::description_revisions_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn history_keyed_replay_race_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::history_keyed_replay_race_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn optional_history_fields_compatibility_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::optional_history_fields_compatibility_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn status_delete_rank_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::status_delete_rank_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn pagination_board_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::pagination_board_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn client_session_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::client_session_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn comments_counters_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::comments_counters_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_side_effects_and_current_search_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_side_effects_and_current_search_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_caps_changes_and_mentioners_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_caps_changes_and_mentioners_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_resolution_bounds_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_resolution_bounds_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_notice_routing_and_hourly_cap_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_notice_routing_and_hourly_cap_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_pair_rate_limit_and_replay_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_pair_rate_limit_and_replay_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_rate_limited_comment_fallback_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_rate_limited_comment_fallback_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn mentions_concurrent_subscriber_limit_contract()
            -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::mentions_concurrent_subscriber_limit_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_mark_and_reopen_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_mark_and_reopen_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn creator_subscription_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::creator_subscription_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_status_role_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_status_role_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn related_items_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::related_items_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn resolve_items_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::resolve_items_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_dependency_repoint_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_dependency_repoint_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_permission_and_races_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_permission_and_races_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn duplicate_replacement_and_deletion_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::duplicate_replacement_and_deletion_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn default_categories_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::default_categories_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn claim_next_ordering_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::claim_next_ordering_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn claim_next_concurrency_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                let elapsed = $crate::conformance::claim_next_concurrency_contract($store).await?;
                eprintln!(
                    "board-store conformance: 200 items / 16 claimers completed in {elapsed:?}"
                );
                Ok(())
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_identity_aliases_history_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_identity_aliases_history_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_status_associations_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::move_board_status_associations_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_duplicate_cards_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_duplicate_cards_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_dependencies_and_quota_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_dependencies_and_quota_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_people_notifications_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_people_notifications_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_permissions_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_permissions_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_member_limit_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_member_limit_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_hosted_enrollment_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_hosted_enrollment_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn move_board_wait_context_attachment_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::move_board_wait_context_attachment_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn viewer_role_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::viewer_role_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wiki_board_delete_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wiki_board_delete_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wiki_append_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::wiki_append_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wiki_revision_byte_limits_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::wiki_revision_byte_limits_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn wiki_revision_keyed_replay_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::wiki_revision_keyed_replay_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn milestone_catalog_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                $crate::conformance::milestone_catalog_contract($store).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn milestone_assignment_and_delete_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::milestone_assignment_and_delete_contract($store)).await
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn milestone_exit_and_redaction_contract() -> Result<(), $crate::StoreError> {
                let factory = $factory;
                let $pattern = factory().await;
                Box::pin($crate::conformance::milestone_exit_and_redaction_contract($store)).await
            }
        }
    };
}
