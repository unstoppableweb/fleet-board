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
