//! Daemon dispatch for item history, activity, and description revisions.

use std::sync::Arc;

use board_core::{ActorRef, Timestamp};
use board_daemon::{Board, DaemonMeta};
use board_protocol::{ErrorCode, Request};
use board_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn setup() -> TestResult<(TempDir, Board, ActorRef)> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("board.db");
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??;
    let board = Board::new(
        Arc::new(store),
        DaemonMeta {
            version: "test".to_owned(),
            build: "history-test".to_owned(),
            pid: 1,
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        },
    );
    let registration = call(
        &board,
        &ActorRef::LocalAdmin,
        json!({"method":"register_agent","params":{"name":"history-agent"}}),
    )
    .await?;
    let token = registration["token"]
        .as_str()
        .ok_or("registration omitted token")?;
    let actor = board.authenticate(token).await?.actor();
    Ok((directory, board, actor))
}

async fn call(
    board: &Board,
    actor: &ActorRef,
    request: Value,
) -> Result<Value, board_protocol::ApiError> {
    let request = serde_json::from_value::<Request>(request)
        .map_err(|error| board_protocol::ApiError::invalid_request(error.to_string()))?;
    board.dispatch(request, actor).await
}

#[tokio::test]
async fn activity_validates_scope_and_project_kind_before_querying() -> TestResult {
    let (_directory, board, actor) = Box::pin(setup()).await?;
    call(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"history"}}),
    )
    .await?;
    let project = call(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"history","kind":"project","title":"Project"}}),
    )
    .await?;
    let task = call(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"history","kind":"task","title":"Task","project":project["item"]["id"]}}),
    )
    .await?;
    // `dispatch` (no transport surface) records `api`.
    let history = call(
        &board,
        &actor,
        json!({"method":"item_history","params":{"item":task["item"]["id"]}}),
    )
    .await?;
    let events = history["items"].as_array().ok_or("history items")?;
    assert_ne!(events.len(), 0);
    assert!(
        events.iter().all(|event| event["surface"] == "api"),
        "{history}"
    );

    let missing_scope = call(&board, &actor, json!({"method":"activity","params":{}}))
        .await
        .expect_err("activity without a scope must be rejected");
    assert_eq!(missing_scope.code, ErrorCode::InvalidRequest);

    let duplicate_scope = call(
        &board,
        &actor,
        json!({"method":"activity","params":{"board":"history","project":project["item"]["id"]}}),
    )
    .await
    .expect_err("activity with two scopes must be rejected");
    assert_eq!(duplicate_scope.code, ErrorCode::InvalidRequest);

    let task_as_project = call(
        &board,
        &actor,
        json!({"method":"activity","params":{"project":task["item"]["id"]}}),
    )
    .await
    .expect_err("a task reference cannot be used as a project scope");
    assert_eq!(task_as_project.code, ErrorCode::InvalidRequest);
    Ok(())
}
