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
async fn activity_filters_require_identity_and_bounded_lists() -> TestResult {
    let (_directory, board, actor) = Box::pin(setup()).await?;
    let agent = actor.as_agent().ok_or("registered agent")?.clone();
    assert_eq!(
        board_core::ActivityFilters::source_ref("me", None),
        Err(board_core::event::ActivitySourceError::IdentityRequired)
    );
    for admin in [
        ActorRef::LocalAdmin,
        ActorRef::LocalAdminOnBehalfOf { agent },
    ] {
        for params in [
            json!({"all_boards":true}),
            json!({"all_boards":true,"boards":["history"]}),
            json!({"all_boards":true,"projects":["history#1"]}),
            json!({"all_boards":true,"source":"me"}),
        ] {
            let result = call(&board, &admin, json!({"method":"activity","params":params})).await;
            assert_eq!(
                result.err().map(|error| error.code),
                Some(ErrorCode::Unauthorized)
            );
        }
    }
    for params in [
        json!({"all_boards":true,"boards":[]}),
        json!({"all_boards":true,"boards":vec!["history"; 201]}),
        json!({"all_boards":true,"projects":[]}),
        json!({"all_boards":true,"projects":vec!["history#1"; 51]}),
        json!({"board":"missing","limit":501}),
        json!({"board":"missing","boards":vec!["history"; 201]}),
        json!({"board":"missing","projects":vec!["history#1"; 51]}),
        json!({"all_boards":true,"source":"missing","limit":0}),
        json!({"all_boards":true,"board":"history"}),
        json!({"all_boards":false}),
    ] {
        let result = call(&board, &actor, json!({"method":"activity","params":params})).await;
        assert_eq!(
            result.err().map(|error| error.code),
            Some(ErrorCode::InvalidRequest),
            "activity validates filter bounds and scope"
        );
    }
    Ok(())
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
