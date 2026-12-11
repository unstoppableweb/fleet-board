//! The backend-neutral cases each run against an independent temporary database.
//!
//! Each store has a long `query_items` time budget (60 s). Some cases make
//! store writes inside a scoped read, between the catalog read and the work
//! (`query_items_scope_snapshot_contract`, `grouped_scope_snapshot_contract`).
//! On a loaded machine, those writes can use more than the production
//! budget (500 ms). The budget tests in `backend.rs` set their own budgets.

use std::{
    error::Error,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};

use board_store::{
    StoreError,
    conformance::{
        wiki_board_delete_contract, wiki_revision_byte_limits_contract,
        wiki_revision_expiry_contract, wiki_revision_keyed_replay_contract,
        wiki_revision_rollback_contract,
    },
};
use board_store_sqlite::SqliteStore;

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

#[tokio::test(flavor = "multi_thread")]
async fn wiki_revision_keyed_replay() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&directory.path().join("board.db"))?);
    wiki_revision_keyed_replay_contract(store).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_revision_expiry() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&directory.path().join("board.db"))?);
    let now = Arc::new(AtomicI64::new(0));
    let clock = Arc::clone(&now);
    board_store_sqlite::test_support::set_writer_clock(
        &store,
        Arc::new(move || board_core::Timestamp(clock.load(Ordering::SeqCst))),
    );
    wiki_revision_expiry_contract(store, |at| now.store(at.0, Ordering::SeqCst)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_revision_byte_limits() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&directory.path().join("board.db"))?);
    wiki_revision_byte_limits_contract(store).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_revision_board_delete_guard() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&directory.path().join("board.db"))?);
    wiki_board_delete_contract(store).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_revision_rollback() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("board.db");
    let store = Arc::new(SqliteStore::open(&database)?);
    wiki_revision_rollback_contract(
        store,
        |armed| set_wiki_event_fault(&database, armed),
        |error| matches!(error, StoreError::Internal(reason) if reason.contains("injected wiki event append failure")),
    )
    .await?;
    Ok(())
}

fn set_wiki_event_fault(path: &Path, armed: bool) -> Result<(), StoreError> {
    let connection = rusqlite::Connection::open(path)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let statement = if armed {
        "CREATE TRIGGER wiki_event_fault BEFORE INSERT ON events
         BEGIN SELECT RAISE(ABORT, 'injected wiki event append failure'); END;"
    } else {
        "DROP TRIGGER wiki_event_fault;"
    };
    connection
        .execute_batch(statement)
        .map_err(|error| StoreError::Internal(error.to_string()))
}
