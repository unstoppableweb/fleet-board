use std::sync::Arc;

use board_core::{ActorRef, MilestoneId, Timestamp};
use board_daemon::{Board, DaemonMeta};
use board_protocol::{ErrorCode, Request, feature};
use board_store::Store;
use board_store_sqlite::SqliteStore;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn meta() -> DaemonMeta {
    DaemonMeta {
        version: "test".into(),
        build: "test".into(),
        pid: 1,
        started_at: Timestamp(1),
        http_url: None,
        fleet_bin: None,
    }
}

fn req(value: Value) -> TestResult<Request> {
    Ok(serde_json::from_value(value)?)
}

fn keyed(method: &str, params: &Value, key: &str) -> TestResult<Request> {
    req(json!({
        "method": method,
        "params": params,
        "meta": {"idempotency_key": key}
    }))
}

async fn open_board() -> TestResult<(tempfile::TempDir, Arc<SqliteStore>, Board)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Board::new(store, meta());
    Ok((dir, concrete, board))
}

async fn register(board: &Board, name: &str) -> TestResult<(ActorRef, String)> {
    let reply = board
        .dispatch(
            req(json!({"method": "register_agent", "params": {"name": name}}))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    let token = reply["token"]
        .as_str()
        .ok_or("missing agent token")?
        .to_owned();
    let actor = board.authenticate(&token).await?.actor();
    Ok((actor, token))
}

#[tokio::test(flavor = "multi_thread")]
async fn milestone_catalog_operations_and_hosted_scope() -> TestResult {
    let (_dir, _store, board) = open_board().await?;
    let (owner, _) = register(&board, "ms-owner").await?;
    let (outsider, _) = register(&board, "ms-outsider").await?;

    board
        .dispatch(
            req(json!({"method": "create_board", "params": {"slug": "alpha"}}))?,
            &owner,
        )
        .await?;
    board
        .dispatch(
            req(json!({"method": "create_board", "params": {"slug": "secret"}}))?,
            &outsider,
        )
        .await?;
    let board = board.with_hosted_read_scope(true);

    let manifest = board.manifest();
    assert!(manifest.has_feature(feature::PROJECT_MILESTONES));
    for method in [
        "list_project_milestones",
        "create_project_milestone",
        "rename_project_milestone",
        "reorder_project_milestones",
        "delete_project_milestone",
        "set_task_milestone",
    ] {
        assert!(manifest.has_method(method), "missing method {method}");
    }
    for kind in [
        "project_milestone_created",
        "project_milestone_renamed",
        "project_milestones_reordered",
        "project_milestone_deleted",
    ] {
        assert!(
            manifest.events.iter().any(|entry| entry == kind),
            "missing event {kind}"
        );
    }
    for reason in [
        "milestone_in_use",
        "milestone_limit",
        "milestone_order_changed",
        "task_project_changed",
    ] {
        assert!(
            manifest
                .conflict_reasons
                .iter()
                .any(|entry| entry == reason),
            "missing conflict {reason}"
        );
    }

    let project = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "alpha", "kind": "project", "title": "Project A", "key": "proj-a"}
            }))?,
            &owner,
        )
        .await?["item"]
        .clone();
    let project_id = project["id"].as_str().ok_or("project id")?.to_owned();
    let project_num = format!("alpha#{}", project["number"].as_u64().ok_or("number")?);
    let project_key = "alpha/proj-a";

    let other_project = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "alpha", "kind": "project", "title": "Project B"}
            }))?,
            &owner,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("other project id")?
        .to_owned();

    let task = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "alpha", "kind": "task", "title": "Task A", "project": project_id}
            }))?,
            &owner,
        )
        .await?["item"]
        .clone();
    let task_id = task["id"].as_str().ok_or("task id")?.to_owned();

    let hidden_task = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "secret", "kind": "task", "title": "Hidden Task"}
            }))?,
            &outsider,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("hidden task id")?
        .to_owned();

    let m1 = board
        .dispatch(
            req(json!({
                "method": "create_project_milestone",
                "params": {"project": project_num, "name": "MVP"}
            }))?,
            &owner,
        )
        .await?["milestone"]
        .clone();
    let m1_id = m1["id"].as_str().ok_or("m1 id")?.to_owned();
    assert_eq!(m1["name"], "MVP");
    assert_eq!(m1["position"], 0);

    let m2 = board
        .dispatch(
            req(json!({
                "method": "create_project_milestone",
                "params": {"project": project_key, "name": "Fast Follow"}
            }))?,
            &owner,
        )
        .await?["milestone"]
        .clone();
    let m2_id = m2["id"].as_str().ok_or("m2 id")?.to_owned();

    let renamed = board
        .dispatch(
            req(json!({
                "method": "rename_project_milestone",
                "params": {"project": project_id, "milestone": m2_id, "name": "Release"}
            }))?,
            &owner,
        )
        .await?["milestone"]
        .clone();
    assert_eq!(renamed["name"], "Release");

    let stale_order = board
        .dispatch(
            req(json!({
                "method": "reorder_project_milestones",
                "params": {
                    "project": project_id,
                    "order": [m2_id, m1_id],
                    "if_order": [m2_id, m1_id]
                }
            }))?,
            &owner,
        )
        .await
        .expect_err("stale if_order");
    assert_eq!(stale_order.code, ErrorCode::Conflict);
    assert_eq!(
        stale_order.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("milestone_order_changed"))
    );

    let reordered = board
        .dispatch(
            req(json!({
                "method": "reorder_project_milestones",
                "params": {
                    "project": project_id,
                    "order": [m2_id, m1_id],
                    "if_order": [m1_id, m2_id]
                }
            }))?,
            &owner,
        )
        .await?;
    assert_eq!(reordered["milestones"][0]["id"], m2_id);
    assert_eq!(reordered["milestones"][1]["id"], m1_id);

    let assigned = board
        .dispatch(
            req(json!({
                "method": "set_task_milestone",
                "params": {
                    "task": task_id,
                    "project": project_id,
                    "milestone": m1_id,
                    "if_version": task["version"]
                }
            }))?,
            &owner,
        )
        .await?;
    assert_eq!(assigned["item"]["milestone"]["id"], m1_id);
    assert_eq!(assigned["item"]["milestone"]["name"], "MVP");

    let wrong_project = board
        .dispatch(
            req(json!({
                "method": "set_task_milestone",
                "params": {
                    "task": task_id,
                    "project": other_project,
                    "milestone": null
                }
            }))?,
            &owner,
        )
        .await
        .expect_err("task in different project");
    assert_eq!(wrong_project.code, ErrorCode::Conflict);
    assert_eq!(
        wrong_project.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("task_project_changed"))
    );

    let listed = board
        .dispatch(
            req(json!({
                "method": "list_project_milestones",
                "params": {"project": project_key}
            }))?,
            &owner,
        )
        .await?;
    assert_eq!(listed["milestones"].as_array().map(Vec::len), Some(2));
    assert_eq!(listed["milestones"][0]["milestone"]["id"], m2_id);
    assert_eq!(listed["milestones"][0]["counts"]["scope"], 0);
    assert_eq!(listed["milestones"][1]["milestone"]["id"], m1_id);
    assert_eq!(listed["milestones"][1]["counts"]["scope"], 1);
    assert_eq!(listed["unassigned"]["scope"], 0);

    for target in [project_id.as_str(), project_num.as_str(), project_key] {
        for call in [
            json!({"method": "list_project_milestones", "params": {"project": target}}),
            json!({"method": "create_project_milestone", "params": {"project": target, "name": "Probe"}}),
            json!({"method": "rename_project_milestone", "params": {"project": target, "milestone": m1_id, "name": "Probe"}}),
            json!({"method": "reorder_project_milestones", "params": {"project": target, "order": [m2_id, m1_id]}}),
            json!({"method": "delete_project_milestone", "params": {"project": target, "milestone": m1_id}}),
            json!({"method": "set_task_milestone", "params": {"task": task_id, "project": target, "milestone": null}}),
            json!({"method": "set_task_milestone", "params": {"task": hidden_task, "project": target, "milestone": null}}),
        ] {
            let err = board
                .dispatch(req(call.clone())?, &outsider)
                .await
                .expect_err("hidden project must return not_found");
            assert_eq!(err.code, ErrorCode::NotFound, "{call}: {}", err.message);
            assert!(err.message.contains("item"), "{call}: {}", err.message);
        }
    }

    let hidden_task_err = board
        .dispatch(
            req(json!({
                "method": "set_task_milestone",
                "params": {"task": hidden_task, "project": project_id, "milestone": m1_id}
            }))?,
            &owner,
        )
        .await
        .expect_err("hidden task must return not_found");
    assert_eq!(hidden_task_err.code, ErrorCode::NotFound);
    assert!(hidden_task_err.message.contains("item"));

    let in_use = board
        .dispatch(
            req(json!({
                "method": "delete_project_milestone",
                "params": {"project": project_id, "milestone": m1_id}
            }))?,
            &owner,
        )
        .await
        .expect_err("delete in use without detach");
    assert_eq!(in_use.code, ErrorCode::Conflict);
    assert_eq!(
        in_use.details,
        Some(json!({"reason": "milestone_in_use", "count": 1}))
    );

    let deleted = board
        .dispatch(
            req(json!({
                "method": "delete_project_milestone",
                "params": {"project": project_id, "milestone": m1_id, "detach": true}
            }))?,
            &owner,
        )
        .await?;
    assert_eq!(deleted["milestone_id"], m1_id);
    assert_eq!(deleted["replayed"], false);

    let after = board
        .dispatch(
            req(json!({
                "method": "list_project_milestones",
                "params": {"project": project_id}
            }))?,
            &owner,
        )
        .await?;
    assert_eq!(after["milestones"].as_array().map(Vec::len), Some(1));
    assert_eq!(after["unassigned"]["scope"], 1);

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn milestone_token_guard_and_hosted_keyed_replays() -> TestResult {
    let (_dir, _store, board) = open_board().await?;
    let (owner, token) = register(&board, "ms-replay-owner").await?;
    let (member, _) = register(&board, "ms-replay-member").await?;

    board
        .dispatch(
            req(json!({"method": "create_board", "params": {"slug": "rep"}}))?,
            &owner,
        )
        .await?;
    board
        .dispatch(
            req(json!({"method": "create_board", "params": {"slug": "secret-rep"}}))?,
            &owner,
        )
        .await?;
    board
        .dispatch(
            req(json!({
                "method": "add_member",
                "params": {"board": "rep", "agent": "ms-replay-member", "role": "member"}
            }))?,
            &owner,
        )
        .await?;
    let board = board.with_hosted_read_scope(true);

    let hidden_project_id = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "secret-rep", "kind": "project", "title": "Hidden Project"}
            }))?,
            &owner,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("hidden project id")?
        .to_owned();

    let project_id = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "rep", "kind": "project", "title": "Project R"}
            }))?,
            &owner,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("project id")?
        .to_owned();
    let task_id = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "rep", "kind": "task", "title": "Task R", "project": project_id}
            }))?,
            &owner,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("task id")?
        .to_owned();

    let token_create = board
        .dispatch(
            req(json!({
                "method": "create_project_milestone",
                "params": {"project": project_id, "name": token}
            }))?,
            &member,
        )
        .await
        .expect_err("token in create name");
    assert_eq!(token_create.code, ErrorCode::InvalidRequest);
    assert_eq!(
        token_create.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("token_in_text"))
    );
    assert_eq!(
        token_create.details.as_ref().and_then(|d| d.get("field")),
        Some(&json!("name"))
    );

    let create_req = keyed(
        "create_project_milestone",
        &json!({"project": project_id, "name": "Alpha"}),
        "k-create",
    )?;
    let created_1 = board.dispatch(create_req.clone(), &member).await?;
    let created_2 = board.dispatch(create_req, &member).await?;
    let m1_id = created_1["milestone"]["id"]
        .as_str()
        .ok_or("m1 id")?
        .to_owned();
    assert_eq!(created_1["replayed"], false);
    assert_eq!(created_2["replayed"], true);
    assert_eq!(created_2["milestone"]["id"], m1_id);

    let token_rename = board
        .dispatch(
            req(json!({
                "method": "rename_project_milestone",
                "params": {"project": project_id, "milestone": m1_id, "name": token}
            }))?,
            &member,
        )
        .await
        .expect_err("token in rename name");
    assert_eq!(token_rename.code, ErrorCode::InvalidRequest);
    assert_eq!(
        token_rename.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("token_in_text"))
    );
    assert_eq!(
        token_rename.details.as_ref().and_then(|d| d.get("field")),
        Some(&json!("name"))
    );

    let m2_id = board
        .dispatch(
            req(json!({
                "method": "create_project_milestone",
                "params": {"project": project_id, "name": "Beta"}
            }))?,
            &member,
        )
        .await?["milestone"]["id"]
        .as_str()
        .ok_or("m2 id")?
        .to_owned();

    let rename_req = keyed(
        "rename_project_milestone",
        &json!({"project": project_id, "milestone": m1_id, "name": "Alpha One"}),
        "k-rename",
    )?;
    let renamed_1 = board.dispatch(rename_req.clone(), &member).await?;
    let renamed_2 = board.dispatch(rename_req, &member).await?;
    assert_eq!(renamed_1["replayed"], false);
    assert_eq!(renamed_2["replayed"], true);
    assert_eq!(renamed_2["milestone"]["name"], "Alpha One");

    let reorder_req = keyed(
        "reorder_project_milestones",
        &json!({"project": project_id, "order": [m2_id, m1_id]}),
        "k-reorder",
    )?;
    let reordered_1 = board.dispatch(reorder_req.clone(), &member).await?;
    let reordered_2 = board.dispatch(reorder_req, &member).await?;
    assert_eq!(reordered_1["replayed"], false);
    assert_eq!(reordered_2["replayed"], true);
    assert_eq!(reordered_2["milestones"][0]["id"], m2_id);

    let delete_req = keyed(
        "delete_project_milestone",
        &json!({"project": project_id, "milestone": m2_id, "detach": true}),
        "k-delete",
    )?;
    let deleted_1 = board.dispatch(delete_req.clone(), &member).await?;
    let deleted_2 = board.dispatch(delete_req.clone(), &member).await?;
    assert_eq!(deleted_1["replayed"], false);
    assert_eq!(deleted_2["replayed"], true);
    assert_eq!(deleted_2["milestone_id"], m2_id);

    let assign_req = keyed(
        "set_task_milestone",
        &json!({"task": task_id, "project": project_id, "milestone": m1_id}),
        "k-assign",
    )?;
    let assigned_1 = board.dispatch(assign_req.clone(), &member).await?;
    assert_eq!(assigned_1["replayed"], false);
    assert_eq!(assigned_1["item"]["milestone"]["name"], "Alpha One");

    let hidden_reuse = board
        .dispatch(
            keyed(
                "set_task_milestone",
                &json!({"task": task_id, "project": hidden_project_id, "milestone": null}),
                "k-assign",
            )?,
            &member,
        )
        .await
        .expect_err("key reuse against hidden project must return not_found");
    assert_eq!(hidden_reuse.code, ErrorCode::NotFound);

    board
        .dispatch(
            req(json!({
                "method": "rename_project_milestone",
                "params": {"project": project_id, "milestone": m1_id, "name": "Alpha Two"}
            }))?,
            &owner,
        )
        .await?;
    let assigned_live = board.dispatch(assign_req.clone(), &member).await?;
    assert_eq!(assigned_live["replayed"], true);
    assert_eq!(assigned_live["item"]["milestone"]["id"], m1_id);
    assert_eq!(assigned_live["item"]["milestone"]["name"], "Alpha Two");

    board
        .dispatch(
            req(json!({
                "method": "delete_item",
                "params": {"item": project_id, "detach": true}
            }))?,
            &owner,
        )
        .await?;
    let assigned_after_delete = board.dispatch(assign_req.clone(), &member).await?;
    assert_eq!(assigned_after_delete["replayed"], true);
    assert!(assigned_after_delete["item"]["project_id"].is_null());
    assert_eq!(assigned_after_delete["item"]["milestone"]["id"], m1_id);
    assert_eq!(
        assigned_after_delete["item"]["milestone"]["name"],
        "(deleted milestone)"
    );

    board
        .dispatch(
            req(json!({
                "method": "remove_member",
                "params": {"board": "rep", "agent": "ms-replay-member"}
            }))?,
            &owner,
        )
        .await?;
    for call in [assign_req, delete_req] {
        let err = board
            .dispatch(call, &member)
            .await
            .expect_err("removed member replay must be refused");
        assert_eq!(err.code, ErrorCode::NotFound);
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn milestone_manifest_and_dispatch_when_store_lacks_support() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let inner: Arc<dyn Store> = concrete;
    let store: Arc<dyn Store> = Arc::new(crate::retry::GateStore::around(inner));
    let board = Board::new(store, meta());
    let manifest = board.manifest();
    assert!(!manifest.has_feature(feature::PROJECT_MILESTONES));
    for method in [
        "list_project_milestones",
        "create_project_milestone",
        "rename_project_milestone",
        "reorder_project_milestones",
        "delete_project_milestone",
        "set_task_milestone",
    ] {
        assert!(!manifest.has_method(method), "unexpected method {method}");
    }
    for kind in [
        "project_milestone_created",
        "project_milestone_renamed",
        "project_milestones_reordered",
        "project_milestone_deleted",
    ] {
        assert!(
            !manifest.events.iter().any(|entry| entry == kind),
            "unexpected event {kind}"
        );
    }
    for reason in [
        "milestone_in_use",
        "milestone_limit",
        "milestone_order_changed",
        "task_project_changed",
    ] {
        assert!(
            !manifest
                .conflict_reasons
                .iter()
                .any(|entry| entry == reason),
            "unexpected conflict {reason}"
        );
    }

    let (agent, _) = register(&board, "ms-unsupported").await?;
    let mid: MilestoneId = "mil_00000000000000000000000000".parse()?;
    for call in [
        json!({"method": "list_project_milestones", "params": {"project": "alpha#1"}}),
        json!({"method": "create_project_milestone", "params": {"project": "alpha#1", "name": "MVP"}}),
        json!({"method": "rename_project_milestone", "params": {"project": "alpha#1", "milestone": mid, "name": "Next"}}),
        json!({"method": "reorder_project_milestones", "params": {"project": "alpha#1", "order": [mid]}}),
        json!({"method": "delete_project_milestone", "params": {"project": "alpha#1", "milestone": mid}}),
        json!({"method": "set_task_milestone", "params": {"task": "alpha#2", "project": "alpha#1", "milestone": null}}),
    ] {
        let err = board
            .dispatch(req(call.clone())?, &agent)
            .await
            .expect_err("unsupported store must fail");
        assert_eq!(err.code, ErrorCode::Unsupported, "{call}: {}", err.message);
        assert_eq!(
            err.details,
            Some(json!({"reason": "store_unsupported"})),
            "{call}: {:?}",
            err.details
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn list_project_milestones_uses_query_budget_and_permits() -> TestResult {
    use board_store_sqlite::test_support::{
        QueryDeadline, Step, hold_query_permits, set_query_budget, set_query_deadline,
    };
    let (_dir, concrete, board) = open_board().await?;
    let (owner, _) = register(&board, "ms-budget-owner").await?;
    board
        .dispatch(
            req(json!({"method": "create_board", "params": {"slug": "bgt"}}))?,
            &owner,
        )
        .await?;
    let project_id = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "bgt", "kind": "project", "title": "Project B"}
            }))?,
            &owner,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("project id")?
        .to_owned();
    let board = board.with_hosted_read_scope(true);
    let call = req(json!({
        "method": "list_project_milestones",
        "params": {"project": project_id}
    }))?;
    board.dispatch(call.clone(), &owner).await?;

    set_query_deadline(&concrete, QueryDeadline::AtCheck(Step::Keyed, 1));
    let spent = board
        .dispatch(call.clone(), &owner)
        .await
        .expect_err("budget stop");
    set_query_deadline(&concrete, QueryDeadline::RealTime);
    assert_eq!(spent.code, ErrorCode::Unavailable);
    assert!(spent.retryable);
    assert_eq!(spent.details, Some(json!({"reason": "query_budget"})));

    set_query_budget(&concrete, std::time::Duration::from_millis(50));
    let held = hold_query_permits(&concrete).await?;
    let busy = board.dispatch(call, &owner).await.expect_err("permit stop");
    drop(held);
    assert_eq!(busy.code, ErrorCode::Unavailable);
    assert!(busy.retryable);
    assert_eq!(busy.details, Some(json!({"reason": "query_busy"})));
    Ok(())
}
