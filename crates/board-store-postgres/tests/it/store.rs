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

cases!(
    board_status_contract,
    estimate_scale_contract,
    list_boards_member_filter_contract,
    concurrent_event_order_contract,
    slug_guard_conflicts_and_idempotent_replay,
    workspaces_are_isolated,
    two_writers_keep_one_event_order,
    lost_sessions_reconnect_and_revalidate,
    budgeted_event_reads_stop_at_the_budget,
    driver_debug_logs_hold_no_bind_values,
    sessions_refuse_parameter_logging,
);
