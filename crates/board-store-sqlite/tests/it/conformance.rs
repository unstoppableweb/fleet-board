//! The backend-neutral cases each run against an independent temporary database.
//!
//! Each store has a long `query_items` time budget (60 s). Some cases make
//! store writes inside a scoped read, between the catalog read and the work
//! (`query_items_scope_snapshot_contract`, `grouped_scope_snapshot_contract`).
//! On a loaded machine, those writes can use more than the production
//! budget (500 ms). The budget tests in `backend.rs` set their own budgets.

board_store::conformance_tests!(
    || async {
        tokio::task::spawn_blocking(|| {
            let directory = tempfile::tempdir().expect("temporary store directory");
            let store = board_store_sqlite::SqliteStore::open(&directory.path().join("board.db"))
                .expect("open temporary SQLite store");
            board_store_sqlite::test_support::set_query_budget(
                &store,
                std::time::Duration::from_secs(60),
            );
            let store: std::sync::Arc<dyn board_store::Store> = std::sync::Arc::new(store);
            (store, directory)
        })
        .await
        .expect("fixture initialization item")
    },
    with_guard
);
