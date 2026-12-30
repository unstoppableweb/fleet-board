use super::{
    BodyExt, Bytes, Full, Harness, StatusCode, TestResult, Value, at_guard, create_item,
    download_request, fixture_id, json, mcp_call, reader_grant, start_hosted_guard, upload_request,
    wiki_write, within,
};
use board_core::{EventBody, ItemId, Seq, Timestamp};
use board_protocol::ErrorCode;
use board_store::{
    DrainStatus, EventFeed, EventFilter, FeedError, InboxFeed, ItemVisibility, Store, StoreError,
    VisibilityScope,
};
use board_store_sqlite::test_support::{self, CommitFault, Connection};
use std::{sync::Arc, time::Duration};

async fn assert_replay_requests(feed: &mut EventFeed, inbox: &mut InboxFeed) {
    assert!(
        matches!(
            tokio::time::timeout(Duration::ZERO, feed.recv()).await,
            Ok(Err(FeedError::Lagged(0)))
        ),
        "The event feed must request replay"
    );
    assert!(
        matches!(
            tokio::time::timeout(Duration::ZERO, inbox.recv()).await,
            Ok(Err(FeedError::Lagged(0)))
        ),
        "The inbox feed must request replay"
    );
}

fn error_fields(
    reply: &(StatusCode, Value),
) -> (StatusCode, Option<&str>, Option<&str>, Option<bool>) {
    let (status, value) = reply;
    let error = &value["error"];
    (
        *status,
        error["code"].as_str(),
        error["details"]["outcome"].as_str(),
        error["retryable"].as_bool(),
    )
}

async fn reopen(h: Harness) -> TestResult<(tempfile::TempDir, Connection)> {
    let Harness {
        temp,
        board,
        sqlite,
        server,
        ..
    } = h;
    board.request_shutdown();
    server.await??;
    drop(board);
    Arc::try_unwrap(sqlite)
        .map_err(|_| "store has another owner")?
        .close()
        .await?;
    let db = Connection::open(temp.path().join("board.db"))?;
    Ok((temp, db))
}

#[tokio::test]
async fn authenticated_lists_and_claims_continue_without_a_last_seen_stamp() -> TestResult {
    within(async {
        let h = Harness::start().await?;
        let board = "stamp-check";
        let item = create_item(&h, board).await?;
        // Use new agents so each request tries to write a stamp.
        let (reader_id, reader) = h.fixture_agent("reader").await?;
        let (_, claimant) = h.fixture_agent("claimant").await?;
        h.fixture_membership("add_member", board, "reader").await?;
        h.fixture_membership("add_member", board, "claimant")
            .await?;

        let db = Connection::open(h.temp.path().join("board.db"))?;
        db.busy_timeout(Duration::from_secs(1))?;
        db.execute_batch(
            "CREATE TABLE stamp_check (
                agent TEXT REFERENCES agents(id) DEFERRABLE INITIALLY DEFERRED
            );
            CREATE TRIGGER check_stamp AFTER UPDATE OF last_seen_at ON agents
            WHEN NEW.last_seen_at IS NOT OLD.last_seen_at
            BEGIN
                INSERT INTO stamp_check VALUES ('');
            END;",
        )?;
        drop(db);
        assert!(matches!(
            h.sqlite
                .touch_agent(reader_id.parse()?, Timestamp::now())
                .await,
            Err(StoreError::Unavailable(_))
        ));

        let (list_status, list) = h
            .rpc_as(
                true,
                Some(&reader),
                json!({"method": "list_items", "params": {"board": board, "kind": "task"}}),
            )
            .await?;
        let (claim_status, claim) = h
            .rpc_as(
                true,
                Some(&claimant),
                json!({
                    "method": "claim_item",
                    "params": {"item": item},
                    "meta": {"idempotency_key": "claim-key"}
                }),
            )
            .await?;
        assert_eq!(
            (list_status, claim_status),
            (StatusCode::OK, StatusCode::OK),
            "The list and keyed claim must succeed"
        );
        assert!(
            list["result"]["items"][0]["id"].as_str() == Some(item.as_str()),
            "The list must include the task"
        );
        assert!(
            claim["result"]["item"]["owner"]["name"] == "claimant",
            "The claim must assign the task"
        );
        for name in ["reader", "claimant"] {
            assert!(
                h.sqlite
                    .get_agent(&name.parse()?)
                    .await?
                    .last_seen_at
                    .is_none(),
                "The request must leave the stamp empty for {name}"
            );
        }
        h.finish().await
    })
    .await
}

#[tokio::test]
async fn sqlite_commit_closes_a_writer_with_an_open_transaction() -> TestResult {
    within(async {
        let h = Harness::start().await?;
        h.create_fixture_board("commit-check").await?;
        h.fixture_membership("add_member", "commit-check", "test-agent")
            .await?;
        // Apply the commit test hook to the request writes.
        h.board.authenticate(&h.token).await?;
        let mut feed = h.sqlite.feed();
        let mut inbox = h.sqlite.inbox_feed();
        let before = h.sqlite.head().await?;
        let create = json!({
            "method": "create_item",
            "params": {"board": "commit-check", "kind": "task", "title": "Task"}
        });
        let mut keyed_create = create.clone();
        keyed_create["meta"] = json!({"idempotency_key": "write-key"});
        test_support::set_commit_fault(&h.sqlite, CommitFault::OpenTransaction);
        let (release, reached) = test_support::hold_next_batch(&h.sqlite);
        let (unkeyed, keyed, queued) = tokio::join!(
            h.tcp_rpc(create.clone()),
            h.tcp_rpc(keyed_create.clone()),
            async {
                tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(3)))
                    .await??;
                while test_support::queued_jobs(&h.sqlite) == 0 {
                    tokio::task::yield_now().await;
                }
                release.send(())?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            }
        );
        queued?;
        let unkeyed = unkeyed?;
        let keyed = keyed?;
        let followup_unkeyed = h.tcp_rpc(create).await?;
        let followup_keyed = h.tcp_rpc(keyed_create).await?;
        for reply in [&unkeyed, &keyed, &followup_unkeyed, &followup_keyed] {
            let reports_restart =
                reply.1["error"]["message"] == "the board store stopped, the board restarts";
            assert!(reports_restart, "the write reports a restart");
        }
        let db = Connection::open(h.temp.path().join("board.db"))?;
        db.busy_timeout(Duration::from_millis(200))?;
        let lock = db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_ok();
        drop(db);
        assert_replay_requests(&mut feed, &mut inbox).await;
        assert_eq!(feed.drain_ready(1), DrainStatus::Idle);
        assert_eq!(inbox.drain_ready(1), DrainStatus::Idle);
        let (_temp, db) = reopen(h).await?;
        let (items, seq, keys): (i64, i64, i64) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM items), (SELECT MAX(seq) FROM events),
                    (SELECT COUNT(*) FROM idempotency)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((items, seq, keys), (0, i64::try_from(before.seq.0)?, 0));
        assert_eq!(
            (
                error_fields(&unkeyed),
                error_fields(&keyed),
                error_fields(&followup_unkeyed),
                error_fields(&followup_keyed),
                lock
            ),
            (
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("unavailable"),
                    Some("unknown"),
                    Some(false)
                ),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("unavailable"),
                    Some("unknown"),
                    Some(true)
                ),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("unavailable"),
                    None,
                    Some(false)
                ),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("unavailable"),
                    None,
                    Some(true)
                ),
                true,
            ),
        );
        Ok(())
    })
    .await
}

async fn check_delete(fault: Option<CommitFault>, stored: bool) -> TestResult {
    let h = Harness::start().await?;
    let id = create_item(&h, "commit-check").await?;
    let agent = h.sqlite.get_agent(&"test-agent".parse()?).await?.id;
    let item_id = id.parse::<ItemId>()?;
    let scope = VisibilityScope::hosted(agent, vec![], ItemVisibility::Items(vec![item_id]));
    let watch = h.sqlite.watch_visibility(scope).await?;
    assert!(watch.is_open());
    let noted = h.sqlite.redaction_generation().finished;
    let before = h.sqlite.head().await?;
    let mut feed = h.sqlite.feed();
    let mut inbox = h.sqlite.inbox_feed();
    if let Some(fault) = fault {
        test_support::set_commit_fault(&h.sqlite, fault);
    } else {
        test_support::fail_next_revoking_commit(&h.sqlite);
    }
    let reply = h
        .rpc(json!({"method": "delete_item", "params": {"item": id}}))
        .await?;
    let unknown = fault.is_some();
    if unknown {
        assert_replay_requests(&mut feed, &mut inbox).await;
    }
    assert_eq!(feed.drain_ready(1), DrainStatus::Idle);
    assert_eq!(inbox.drain_ready(1), DrainStatus::Idle);
    if stored {
        let replay = h
            .sqlite
            .events_after(&before, &EventFilter::default(), 2)
            .await?;
        let [event] = replay.as_slice() else {
            panic!("The replay must contain one event");
        };
        assert_eq!(event.seq, Seq(before.seq.0 + 1));
        assert!(
            matches!(&event.body, EventBody::ItemDeleted { item_id: deleted, .. } if *deleted == item_id),
            "The replay must contain the item deletion"
        );
    }
    let watch_open = watch.is_open();
    let open_for_event = watch.is_open_for(Some(Seq(before.seq.0 + 1)));
    let redacted = h.sqlite.redaction_generation().committed_since(noted);
    let (_temp, db) = reopen(h).await?;
    let (items, events): (i64, i64) = db.query_row(
        "SELECT (SELECT COUNT(*) FROM items), (SELECT COUNT(*) FROM events WHERE seq > ?)",
        [i64::try_from(before.seq.0)?],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(
        (
            error_fields(&reply),
            watch_open,
            open_for_event,
            redacted,
            items,
            events,
        ),
        (
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("unavailable"),
                unknown.then_some("unknown"),
                Some(!unknown)
            ),
            !unknown,
            !unknown,
            unknown,
            i64::from(!stored),
            i64::from(stored),
        ),
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_commit_reports_io_as_unknown_even_with_a_durable_event() -> TestResult {
    within(check_delete(Some(CommitFault::IoAfterCommit), true)).await
}

#[tokio::test]
async fn sqlite_commit_reports_full_as_unknown() -> TestResult {
    within(check_delete(Some(CommitFault::Full), false)).await
}

#[tokio::test]
async fn sqlite_commit_keeps_watches_open_after_a_confirmed_rollback() -> TestResult {
    within(check_delete(None, false)).await
}

fn hosted_unknown_write_key(request: &mut Value, keyed: bool) {
    if keyed {
        request["meta"] = json!({"idempotency_key":"hosted-write"});
    }
}

fn assert_hosted_unknown_writes(replies: &[(StatusCode, Value)]) {
    let fields: Vec<_> = replies
        .iter()
        .map(|reply| {
            let (status, code, outcome, retryable) = error_fields(reply);
            let data_free = reply.1["error"]["details"] == json!({"outcome":"unknown"})
                && reply.1.get("result").is_none();
            (status, code, outcome, retryable, data_free)
        })
        .collect();
    assert_eq!(
        fields,
        [false, true].map(|keyed| (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("unavailable"),
            Some("unknown"),
            Some(keyed),
            true,
        ))
    );
}

fn report_hosted_unknown_commit(h: &Harness) {
    test_support::set_commit_fault(&h.sqlite, CommitFault::IoAfterCommit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_wiki_write_reports_outcome_after_grant_removal() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let board = fixture_id(
        &h.fixture_rpc("get_board", json!({"board":"granted"}))
            .await?,
        "board",
    )?;
    h.board.authenticate(&token).await?;
    let mut replies = Vec::new();
    for (keyed, path) in [(false, "first.md"), (true, "second.md")] {
        let mut request =
            wiki_write::create(&board, path).header("Authorization", format!("Bearer {token}"));
        if keyed {
            request = request.header("X-Board-Idempotency-Key", "wiki-key");
        }
        let request = request.body(Full::new(Bytes::from_static(b"Page")))?;
        report_hosted_unknown_commit(&h);
        let (reply, changed) =
            at_guard(&h, &gate, h.uds(request), reader_grant("remove_member")).await?;
        assert_eq!(changed, StatusCode::OK);
        let status = reply.status();
        let body = reply.into_body().collect().await?.to_bytes();
        replies.push((status, serde_json::from_slice(&body)?));
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    h.finish().await?;
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_mcp_write_reports_outcome_after_redaction() -> TestResult {
    let (h, _, token) = start_hosted_guard().await?;
    let mut replies = Vec::new();
    for (keyed, id) in [(false, 1), (true, 2)] {
        let add = json!({"method":"add_comment","params":{"item":"granted#1","body":"Note"}});
        let comment = fixture_id(&h.fixture_ok(Some(&token), add).await?, "comment")?;
        let mut arguments = json!({"comment":comment});
        if keyed {
            arguments["idempotency_key"] = json!("mcp-key");
        }
        let call = mcp_call(id, "board_comment_delete", &arguments);
        let before = h.sqlite.redaction_generation().finished;
        report_hosted_unknown_commit(&h);
        let reply = h.mcp(true, Some(&token), &call).await?;
        assert!(!reply.headers.contains_key("www-authenticate"));
        replies.push((reply.status, reply.body));
        assert!(h.sqlite.redaction_generation().committed_since(before));
    }
    h.finish().await?;
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

#[tokio::test]
async fn hosted_unknown_rpc_write_reports_outcome_without_visibility_watch() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.board.authenticate(&token).await?;
    let mark = json!({"method":"mark_read","params":{"all":true}});
    // Remove the release check to test the error kind of this unscoped write.
    gate.drop_next_check();
    report_hosted_unknown_commit(&h);
    let reply = h.rpc_as(true, Some(&token), mark).await?;
    h.finish().await?;
    assert_eq!(
        error_fields(&reply),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("unavailable"),
            Some("unknown"),
            Some(false)
        )
    );
    assert_eq!(reply.1["error"]["details"], json!({"outcome":"unknown"}));
    assert!(reply.1.get("result").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_comment_delete_reports_outcome_after_redaction() -> TestResult {
    let (h, _, token) = start_hosted_guard().await?;
    let mut replies = Vec::new();
    for keyed in [false, true] {
        let add = json!({"method":"add_comment","params":{"item":"granted#1","body":"Note"}});
        let comment = fixture_id(&h.fixture_ok(Some(&token), add).await?, "comment")?;
        let mut delete = json!({"method":"delete_comment","params":{"comment":comment}});
        hosted_unknown_write_key(&mut delete, keyed);
        let before = h.sqlite.redaction_generation().finished;
        report_hosted_unknown_commit(&h);
        replies.push(h.rpc_as(true, Some(&token), delete).await?);
        assert!(h.sqlite.redaction_generation().committed_since(before));
    }
    h.finish().await?;
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_write_reports_outcome_without_release_check() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.board.authenticate(&token).await?;
    let mut replies = Vec::new();
    for keyed in [false, true] {
        let mut create = json!({"method":"create_item","params":{"kind":"task","board":"granted","title":"Task"}});
        hosted_unknown_write_key(&mut create, keyed);
        gate.drop_next_check();
        report_hosted_unknown_commit(&h);
        replies.push(h.rpc_as(true, Some(&token), create).await?);
    }
    h.finish().await?;
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_write_reports_outcome_at_release_deadline() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let auth = h.board.authenticate(&token).await?;
    let wait = Duration::from_secs(10);
    let mut replies = Vec::new();
    for keyed in [false, true] {
        let title = if keyed {
            "Second update"
        } else {
            "First update"
        };
        let mut update =
            json!({"method":"update_item","params":{"item":"granted#1","title":title}});
        hosted_unknown_write_key(&mut update, keyed);
        let (checking, release) = gate.hold_next_credential_read();
        report_hosted_unknown_commit(&h);
        let call = h.rpc_as(true, Some(&token), update);
        tokio::pin!(call);
        tokio::select! {
            reached = tokio::time::timeout(wait, checking) => reached??,
            _ = &mut call => return Err("expected a release check".into()),
        }
        let lock = auth.credential.try_decide().ok_or("credential lock")?;
        release.send(()).map_err(|()| "release check")?;
        replies.push(tokio::time::timeout(wait, call).await??);
        drop(lock);
    }
    h.finish().await?;
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

async fn hosted_unknown_write_during_rotation(
    keyed: bool,
    confirmed: bool,
) -> TestResult<(StatusCode, Value)> {
    let (h, gate, token) = start_hosted_guard().await?;
    let auth = h.board.authenticate(&token).await?;
    let wait = Duration::from_secs(10);
    let mut update = json!({"method":"update_item","params":{"item":"granted#1","title":"Saved"}});
    hosted_unknown_write_key(&mut update, keyed);
    let (at_check, release_check) = gate.hold_next_credential_read();
    report_hosted_unknown_commit(&h);
    let mut call = Box::pin(h.rpc_as(true, Some(&token), update));
    tokio::select! {
        reached = tokio::time::timeout(wait, at_check) => reached??,
        _ = &mut call => return Err("expected a release check".into()),
    }
    if !confirmed {
        board_daemon::test_support::fail_next_revocation_read(&h.board);
    }
    let (pending, release_change) =
        board_daemon::test_support::hold_next_credential_change(&h.board);
    let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
    let mut rotation = Box::pin(h.rpc_as(false, None, rotate));
    tokio::select! {
        reached = tokio::time::timeout(wait, pending) => reached??,
        _ = &mut rotation => return Err("expected a pending credential change".into()),
    }
    assert_eq!(
        auth.refusal().map(|error| error.code),
        Some(ErrorCode::Unavailable)
    );
    let before = board_daemon::test_support::refusal_reads(&auth);
    release_check.send(()).map_err(|()| "release check")?;
    assert!(futures::poll!(&mut call).is_pending());
    release_change.send(()).map_err(|()| "credential change")?;
    let (rotated, reply) =
        tokio::time::timeout(wait, async { tokio::join!(rotation, call) }).await?;
    assert!(board_daemon::test_support::refusal_reads(&auth) > before);
    let expected = if confirmed {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    assert_eq!(rotated?.0, expected);
    h.finish().await?;
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_write_reports_outcome_during_credential_change() -> TestResult {
    let replies = [
        hosted_unknown_write_during_rotation(false, false).await?,
        hosted_unknown_write_during_rotation(true, false).await?,
    ];
    assert_hosted_unknown_writes(&replies);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_write_reports_confirmed_revocation() -> TestResult {
    for keyed in [false, true] {
        let (status, reply) = hosted_unknown_write_during_rotation(keyed, true).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(reply["error"]["code"] == "unauthorized", "error code");
        assert!(
            reply["error"]["message"] == "credential revoked",
            "confirmed revocation reply"
        );
        assert!(reply.get("result").is_none());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unknown_upload_reports_outcome_and_keeps_the_stored_file() -> TestResult {
    let mut replies = Vec::new();
    for keyed in [false, true] {
        let (h, gate, token) = start_hosted_guard().await?;
        let body = Bytes::from_static(b"upload");
        let mut upload = upload_request(
            "granted#1",
            "note.txt",
            "text/plain",
            Some(6),
            Full::new(body.clone()),
        )?;
        upload
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        if keyed {
            upload
                .headers_mut()
                .insert("X-Board-Idempotency-Key", "hosted-upload".parse()?);
        }
        h.board.authenticate(&token).await?;
        report_hosted_unknown_commit(&h);
        let remove = reader_grant("remove_member");
        let (response, changed) = at_guard(&h, &gate, h.uds(upload), remove).await?;
        assert_eq!(changed, StatusCode::OK);
        let status = response.status();
        assert!(!response.headers().contains_key("x-board-unread"));
        let reply: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;

        h.fixture_admin(reader_grant("add_member")).await?;
        let list = json!({"method":"list_attachments","params":{"item":"granted#1"}});
        let attachments = h.fixture_ok(Some(&token), list).await?;
        let rows = attachments["result"]["items"]
            .as_array()
            .ok_or("attachment list")?;
        assert_eq!(rows.len(), 1);
        let id = rows[0]["id"].as_str().ok_or("attachment id")?;
        let mut download = download_request(id)?;
        download
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let response = h.uds(download).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.into_body().collect().await?.to_bytes() == body,
            "download bytes"
        );
        replies.push((status, reply));
        h.finish().await?;
    }
    assert_hosted_unknown_writes(&replies);
    Ok(())
}
