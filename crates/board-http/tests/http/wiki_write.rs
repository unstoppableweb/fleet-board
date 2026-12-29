use std::convert::Infallible;

use axum::body::Body;
use board_core::{EventBody, WikiLimits, WikiPath, limits::MAX_WIKI_PAGE_BYTES};
use futures::StreamExt;
use http::request::Builder;
use tower::ServiceExt;

use super::*;

const PATH: &str = "/api/v1/wiki/write";
const OPERATION: &str = "X-Board-Wiki-Operation";
const BOARD: &str = "X-Board-Wiki-Board";
const PAGE_PATH: &str = "X-Board-Wiki-Path";
const PAGE: &str = "X-Board-Wiki-Page";
const REVISION: &str = "X-Board-Wiki-Expected-Revision";
const KEY: &str = "X-Board-Idempotency-Key";

pub(super) fn read(board: &str, path: &str) -> Builder {
    Request::builder()
        .method("POST")
        .uri("/api/v1/wiki/read")
        .header("Host", "localhost")
        .header(BOARD, board)
        .header(PAGE_PATH, path)
}

fn write(board: &str, operation: &str) -> Builder {
    Request::builder()
        .method("POST")
        .uri(PATH)
        .header("Host", "localhost")
        .header("Content-Type", "text/markdown")
        .header(OPERATION, operation)
        .header(BOARD, board)
}

pub(super) fn create(board: &str, path: &str) -> Builder {
    write(board, "create").header(PAGE_PATH, path)
}

fn edit(board: &str, operation: &str, page: &str, revision: u64) -> Builder {
    write(board, operation)
        .header(PAGE, page)
        .header(REVISION, revision.to_string())
}

async fn create_board(harness: &Harness, slug: &str) -> TestResult<String> {
    let (status, reply) = harness
        .rpc(json!({"method":"create_board","params":{"slug":slug}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(reply["result"]["board"]["id"]
        .as_str()
        .ok_or("missing board id")?
        .to_owned())
}

async fn reply(response: Response<Incoming>, expected: StatusCode) -> TestResult<Value> {
    assert_eq!(response.status(), expected);
    Ok(serde_json::from_slice(
        &response.into_body().collect().await?.to_bytes(),
    )?)
}

async fn send_write(
    harness: &Harness,
    request: Builder,
    markdown: &'static [u8],
) -> TestResult<Value> {
    reply(
        harness
            .uds(request.body(Full::new(Bytes::from_static(markdown)))?)
            .await?,
        StatusCode::OK,
    )
    .await
}

async fn refuse(
    harness: &Harness,
    request: Builder,
    markdown: &'static [u8],
    status: StatusCode,
) -> TestResult<Value> {
    let head = harness.board.store().head().await?;
    let response = harness
        .uds(request.body(Full::new(Bytes::from_static(markdown)))?)
        .await?;
    let error = reply(response, status).await?;
    assert_eq!(error["ok"], false);
    assert_eq!(harness.board.store().head().await?, head);
    Ok(error)
}

#[tokio::test]
async fn wiki_reads_use_registered_agent_access_and_isolate_vaults() -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-read").await?;
    let other = create_board(&harness, "wiki-read-other").await?;
    let path = "caf%C3%A9%252Fnotes.md";
    let created = send_write(&harness, create(&board, path), b"wiki note").await?;
    send_write(&harness, create(&board, "z.md"), b"other note").await?;
    let (status, registered) = harness
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"wiki-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    let bearer = format!("Bearer {token}");
    let request = |board, path| read(board, path).header("Authorization", &bearer);
    let empty = || Full::new(Bytes::new());
    let list = |board: &str| format!("/api/v1/wiki/pages?board={board}&limit=1");
    for unauthenticated in [read(&board, path).body(empty())?, get(&list(&board))?] {
        reply(
            harness.uds_raw(unauthenticated).await?,
            StatusCode::UNAUTHORIZED,
        )
        .await?;
    }
    let read = reply(
        harness.uds(request(&board, path).body(empty())?).await?,
        StatusCode::OK,
    )
    .await?;
    let id = &created["result"]["id"];
    let metadata = json!({"id": id, "path": "café%2Fnotes.md", "revision": 1});
    assert_eq!(
        read["result"],
        json!({"id": id, "path": "café%2Fnotes.md", "revision": 1, "markdown": "wiki note"})
    );
    let mut list_request = get(&list(&board))?;
    list_request
        .headers_mut()
        .insert("Authorization", bearer.parse()?);
    let listed = reply(harness.uds(list_request).await?, StatusCode::OK).await?;
    assert_eq!(listed["result"]["items"], json!([metadata]));
    let next = listed["result"]["next"]
        .as_str()
        .ok_or("missing next page")?;
    let mut next_request = get(&format!(
        "{}&after={}",
        list(&board),
        next.replace('"', "%22")
    ))?;
    next_request
        .headers_mut()
        .insert("Authorization", bearer.parse()?);
    let last = reply(harness.uds(next_request).await?, StatusCode::OK).await?;
    assert_eq!(last["result"]["items"][0]["path"], "z.md");
    assert!(last["result"].get("next").is_none());
    let absent = reply(
        harness
            .uds(request(&board, "missing.md").body(empty())?)
            .await?,
        StatusCode::NOT_FOUND,
    )
    .await?;
    let elsewhere = reply(
        harness.uds(request(&other, path).body(empty())?).await?,
        StatusCode::NOT_FOUND,
    )
    .await?;
    assert_eq!(absent, elsewhere);
    assert_eq!(absent["error"]["message"], "wiki page not found");
    harness.finish().await
}

#[tokio::test]
async fn hosted_wiki_reads_require_board_membership() -> TestResult {
    let harness = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let board = fixture_id(
        &harness.create_fixture_board("hosted-wiki-reads").await?,
        "board",
    )?;
    let (agent, token) = harness.fixture_agent("wiki-reader").await?;
    let bearer = format!("Bearer {token}");
    harness
        .fixture_membership("add_member", &board, &agent)
        .await?;
    send_write(
        &harness,
        create(&board, "page.md").header("Authorization", &bearer),
        b"page body",
    )
    .await?;
    let missing_board = board_core::BoardId::new().to_string();
    for (target, status) in [
        (&board, StatusCode::OK),
        (&missing_board, StatusCode::NOT_FOUND),
        (&board, StatusCode::NOT_FOUND),
    ] {
        if target == &missing_board {
            harness
                .fixture_membership("remove_member", &board, &agent)
                .await?;
        }
        let read_request = read(target, "page.md")
            .header("Authorization", &bearer)
            .body(Full::new(Bytes::new()))?;
        let mut list_request = get(&format!("/api/v1/wiki/pages?board={target}"))?;
        list_request
            .headers_mut()
            .insert("Authorization", bearer.parse()?);
        let read_result = reply(harness.uds(read_request).await?, status).await?;
        let list_result = reply(harness.uds(list_request).await?, status).await?;
        if status == StatusCode::NOT_FOUND {
            assert_eq!(
                read_result,
                json!({"ok":false,"error":{"code":"not_found","message":"wiki page not found","retryable":false}})
            );
            assert_eq!(
                list_result,
                json!({"ok":false,"error":{"code":"not_found","message":"board not found","retryable":false}})
            );
        } else {
            assert_eq!(read_result["result"]["markdown"], "page body");
            assert_eq!(list_result["result"]["items"][0]["path"], "page.md");
        }
    }
    harness.finish().await
}

#[tokio::test]
async fn wiki_read_checks_the_credential_before_sending_markdown() -> TestResult {
    let (harness, gate) = start_reply_gated(1024).await?;
    let board = create_board(&harness, "wiki-read-revoked").await?;
    send_write(&harness, create(&board, "note.md"), b"wiki note").await?;
    let request = read(&board, "note.md").body(Full::new(Bytes::new()))?;
    let (held, release) = gate.hold_next_guard();
    let rotate = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = harness
            .rpc(json!({"method":"rotate_agent_token","params":{}}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (response, rotated) = tokio::join!(harness.uds(request), rotate);
    rotated?;
    let denied = reply(response?, StatusCode::UNAUTHORIZED).await?;
    assert!(denied.get("result").is_none());
    harness.finish().await
}

#[tokio::test]
async fn raw_limit_with_and_without_content_length() -> TestResult {
    let defaults = WikiLimits::default();
    let limits = WikiLimits::new(
        MAX_WIKI_PAGE_BYTES,
        defaults.max_prior_revisions(),
        defaults.max_vault_bytes(),
        defaults.max_import_pages(),
    )?;
    let harness =
        Harness::start_configured(None, None, "127.0.0.1:0", McpMode::Off, None, limits, false)
            .await?;
    let welcome = harness.uds(get("/api/v1/hello")?).await?;
    assert_eq!(welcome.status(), StatusCode::OK);
    let welcome: Welcome =
        serde_json::from_slice(&welcome.into_body().collect().await?.to_bytes())?;
    assert!(welcome.manifest.has_feature("wiki.write"));
    assert_eq!(
        welcome
            .manifest
            .limits
            .and_then(|limits| limits.wiki_max_page_bytes),
        Some(MAX_WIKI_PAGE_BYTES)
    );
    let board = create_board(&harness, "wiki-limit").await?;
    let limit = usize::try_from(MAX_WIKI_PAGE_BYTES)?;
    for chunked in [false, true] {
        for extra in [0, 1] {
            let head = harness.board.store().head().await?;
            let mut bytes = "é".repeat(limit / 2).into_bytes();
            bytes.extend(std::iter::repeat_n(b'x', extra));
            let bytes = Bytes::from(bytes);
            let builder = create(&board, &format!("limit-{chunked}-{extra}.md"));
            let response = if chunked {
                let split = limit / 2 + 1;
                let frames = [
                    Ok::<_, Infallible>(Frame::data(bytes.slice(..split))),
                    Ok(Frame::data(bytes.slice(split..))),
                ];
                harness
                    .uds_raw(
                        builder
                            .header("Authorization", &harness.bearer)
                            .body(StreamBody::new(stream::iter(frames)))?,
                    )
                    .await?
            } else {
                harness
                    .uds(
                        builder
                            .header("Content-Length", bytes.len().to_string())
                            .body(Full::new(bytes))?,
                    )
                    .await?
            };
            if extra == 0 {
                assert_eq!(
                    reply(response, StatusCode::OK).await?["result"]["revision"],
                    1
                );
            } else {
                assert_eq!(
                    reply(response, StatusCode::PAYLOAD_TOO_LARGE).await?["error"]["code"],
                    "invalid_request"
                );
                assert_eq!(harness.board.store().head().await?, head);
            }
        }
    }
    harness.finish().await
}

#[tokio::test]
async fn hosted_wiki_writes_require_board_membership() -> TestResult {
    let harness = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let board = fixture_id(&harness.create_fixture_board("hosted-wiki").await?, "board")?;
    let (agent, token) = harness.fixture_agent("wiki-editor").await?;
    let bearer = format!("Bearer {token}");
    let new_page = |board: &str| create(board, "page.md").header("Authorization", &bearer);
    let missing_board = board_core::BoardId::new().to_string();
    let missing = refuse(
        &harness,
        new_page(&missing_board),
        b"one",
        StatusCode::NOT_FOUND,
    )
    .await?;
    assert_eq!(
        missing["error"],
        json!({"code":"not_found","message":"board not found","retryable":false})
    );
    assert_eq!(
        refuse(&harness, new_page(&board), b"one", StatusCode::NOT_FOUND).await?,
        missing
    );

    harness
        .fixture_membership("add_member", &board, &agent)
        .await?;
    let created = send_write(&harness, new_page(&board), b"one").await?;
    assert_eq!(created["result"]["revision"], 1);
    let page = created["result"]["id"].as_str().ok_or("missing page id")?;
    let change = |operation, revision| {
        edit(&board, operation, page, revision).header("Authorization", &bearer)
    };
    let replaced = send_write(&harness, change("replace", 1), b"two").await?;
    assert_eq!(replaced["result"]["revision"], 2);
    let append = || change("append", 2).header(KEY, "hosted-append");
    let appended = send_write(&harness, append(), b" three").await?;
    assert_eq!(appended["result"]["revision"], 3);
    let replay = send_write(&harness, append(), b" three").await?;
    assert_eq!(replay["result"]["replayed"], true);
    for field in ["id", "revision", "cursor"] {
        assert_eq!(replay["result"][field], appended["result"][field]);
    }
    harness
        .fixture_membership("remove_member", &board, &agent)
        .await?;
    for suffix in [b" three".as_slice(), b" changed"] {
        assert_eq!(
            refuse(&harness, append(), suffix, StatusCode::NOT_FOUND).await?,
            missing
        );
    }
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_wiki_board_deletion_checks_the_callers_grant() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let bearer = format!("Bearer {token}");
    let send = |request: Builder| async {
        h.uds(
            request
                .header("Authorization", &bearer)
                .body(Full::new(Bytes::from_static(b"note")))?,
        )
        .await
    };
    let missing = board_core::BoardId::new().to_string();
    let expected = reply(
        send(create(&missing, "page.md")).await?,
        StatusCode::NOT_FOUND,
    )
    .await?;
    assert_eq!(
        expected["error"],
        json!({"code":"not_found","message":"board not found","retryable":false})
    );

    let board = fixture_id(&h.create_fixture_board("wiki-delete").await?, "board")?;
    let delete = json!({"method":"delete_board","params":{"board":&board}});
    let send_create = || send(create(&board, "page.md"));
    assert_eq!(
        reply(send_create().await?, StatusCode::NOT_FOUND).await?,
        expected
    );
    let (response, status) = at_guard(&h, &gate, send_create(), delete.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply(response, StatusCode::NOT_FOUND).await?, expected);
    assert_eq!(
        reply(send_create().await?, StatusCode::NOT_FOUND).await?,
        expected
    );

    let board = fixture_id(
        &h.create_fixture_board("wiki-delete-member").await?,
        "board",
    )?;
    h.fixture_membership("add_member", &board, "event-reader")
        .await?;
    let page = board_core::id::WikiPageId::new().to_string();
    let send_edit = || send(edit(&board, "replace", &page, 1));
    reply(send_edit().await?, StatusCode::NOT_FOUND).await?;
    let delete = json!({"method":"delete_board","params":{"board":&board}});
    let (response, status) = at_guard(&h, &gate, send_edit(), delete).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reply(response, StatusCode::GONE).await?["error"]["code"],
        "snapshot_required"
    );
    h.finish().await
}

async fn refuse_unfinished_upload(chunked: bool) -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-early-limit").await?;
    let limit = usize::try_from(harness.board.wiki_limits().max_page_bytes())?;
    let head = harness.board.store().head().await?;
    let mut request = create(&board, "unfinished.md").header("Authorization", &harness.bearer);
    let frames = if chunked {
        vec![
            Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'x'; limit]))),
            Ok(Frame::data(Bytes::from_static(b"x"))),
        ]
    } else {
        request = request.header("Content-Length", (limit + 1).to_string());
        Vec::new()
    };
    let body = StreamBody::new(stream::iter(frames).chain(stream::pending()));
    let response =
        tokio::time::timeout(Duration::from_secs(5), harness.uds_raw(request.body(body)?))
            .await
            .map_err(|_| "the route waited for the rest of the oversized body")??;
    let error = reply(response, StatusCode::PAYLOAD_TOO_LARGE).await?;
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(harness.board.store().head().await?, head);
    harness.finish().await
}

#[tokio::test]
async fn oversized_content_length_is_refused_before_reading_body() -> TestResult {
    refuse_unfinished_upload(false).await
}

#[tokio::test]
async fn oversized_chunked_body_is_refused_before_end_of_stream() -> TestResult {
    refuse_unfinished_upload(true).await
}

async fn stalled_wiki_body(shutdown: bool) -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-stalled").await?;
    let head = harness.board.store().head().await?;
    let (started, reading) = tokio::sync::oneshot::channel();
    let mut started = Some(started);
    let body = Body::from_stream(stream::poll_fn(move |_| {
        if let Some(started) = started.take() {
            let _ = started.send(());
        }
        std::task::Poll::<Option<Result<Bytes, Infallible>>>::Pending
    }));
    let request = create(&board, "stalled.md")
        .header("Authorization", &harness.bearer)
        .body(body)?;
    let router = board_http::router(Arc::clone(&harness.board), board_http::Transport::Unix);
    let trigger = async {
        tokio::time::timeout(Duration::from_secs(5), reading).await??;
        if shutdown {
            harness.board.request_shutdown();
        }
        TestResult::Ok(())
    };
    let started_at = std::time::Instant::now();
    let deadline = Duration::from_secs(if shutdown { 5 } else { 15 });
    let (received, triggered) = tokio::join!(
        tokio::time::timeout(deadline, router.oneshot(request)),
        trigger
    );
    triggered?;
    let response = received.map_err(|_| "the stalled wiki upload did not end")??;
    let (status, code) = if shutdown {
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    } else {
        assert!(started_at.elapsed() >= Duration::from_secs(10));
        (StatusCode::REQUEST_TIMEOUT, "timeout")
    };
    assert_eq!(response.status(), status);
    let error: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(error["error"]["code"], code);
    assert_eq!(harness.board.store().head().await?, head);
    harness.finish().await
}

#[tokio::test]
async fn shutdown_cancels_stalled_wiki_body() -> TestResult {
    stalled_wiki_body(true).await
}

#[tokio::test]
async fn wiki_body_read_has_a_deadline() -> TestResult {
    stalled_wiki_body(false).await
}

async fn metadata_reply_survives_unrelated_delete(replay: bool) -> TestResult {
    let (harness, gate) = start_reply_gated(1024).await?;
    let item = create_item(&harness, "wiki-unrelated-delete").await?;
    let comment = add_comment(&harness, &item, "unrelated text").await?;
    let board = create_board(&harness, "wiki-metadata-reply").await?;
    let retry = || create(&board, "safe.md").header(KEY, "wiki-response");
    let store = harness.board.store();
    let before_create = store.head().await?;
    if replay {
        send_write(&harness, retry(), b"wiki text").await?;
    }
    let before_request = store.head().await?;
    let (held, release) = gate.hold_next_guard();
    let delete = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let events = store
            .events_after(&before_create, &EventFilter::default(), 10)
            .await?;
        let [event] = events.as_slice() else {
            return Err("expected one wiki creation event".into());
        };
        let EventBody::WikiPageCreated { page_id, revision } = event.body else {
            return Err("expected a wiki creation event".into());
        };
        assert_eq!(revision, 1);
        let wiki_head = store.head().await?;
        if replay {
            assert_eq!(wiki_head, before_request, "a replay added an event");
        }
        assert_eq!((wiki_head.seq, wiki_head.tag), (event.seq, event.tag));
        let (status, _) = harness
            .rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let after_delete = store.head().await?;
        assert_ne!(after_delete, wiki_head);
        release
            .send(())
            .map_err(|()| "the response stopped waiting")?;
        TestResult::Ok((
            json!({"id":page_id,"revision":revision,"cursor":wiki_head,"replayed":replay}),
            after_delete,
        ))
    };
    let (written, deleted) = tokio::join!(send_write(&harness, retry(), b"wiki text"), delete);
    let (metadata, after_delete) = deleted?;
    assert_eq!(written?["result"], metadata);
    assert_eq!(store.head().await?, after_delete);
    harness.finish().await
}

#[tokio::test]
async fn wiki_commit_reply_survives_unrelated_delete() -> TestResult {
    metadata_reply_survives_unrelated_delete(false).await
}

#[tokio::test]
async fn wiki_replay_reply_survives_unrelated_delete() -> TestResult {
    metadata_reply_survives_unrelated_delete(true).await
}

#[tokio::test]
async fn credential_shaped_wiki_inputs_are_refused_without_a_write() -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-token-guard").await?;
    let token = guard_token("plain");
    let encoded_path = format!("b%2561t%255F{GUARD_BODY}.md");
    let created = send_write(&harness, create(&board, "safe.md"), b"bat_").await?;
    let page = created["result"]["id"].as_str().ok_or("missing page id")?;
    for (request, markdown, field) in [
        (create(&board, &encoded_path), "safe", "wiki.path"),
        (create(&board, "new.md"), token.as_str(), "wiki.markdown"),
        (
            edit(&board, "replace", page, 1),
            token.as_str(),
            "wiki.markdown",
        ),
        (
            edit(&board, "append", page, 1),
            token.as_str(),
            "wiki.markdown",
        ),
        (
            create(&board, "key.md").header(KEY, &token),
            "safe",
            "idempotency_key",
        ),
        (
            edit(&board, "append", page, 1).header(KEY, "guarded-append"),
            GUARD_BODY,
            "wiki.markdown",
        ),
    ] {
        let head = harness.board.store().head().await?;
        let response = harness
            .uds(request.body(Full::new(Bytes::copy_from_slice(markdown.as_bytes())))?)
            .await?;
        let status = response.status();
        let error: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_token_refused(status, &error, field, "wiki write");
        assert_eq!(harness.board.store().head().await?, head);
    }
    let accepted = send_write(
        &harness,
        edit(&board, "append", page, 1).header(KEY, "guarded-append"),
        b"example",
    )
    .await?;
    assert_eq!(accepted["result"]["revision"], 2);
    harness.finish().await
}

#[tokio::test]
async fn shared_rpc_limit_is_unchanged() -> TestResult {
    let harness = Harness::start().await?;
    let head = harness.board.store().head().await?;
    for (length, status) in [
        (2_097_152, StatusCode::OK),
        (2_097_153, StatusCode::BAD_REQUEST),
    ] {
        let mut bytes = br#"{"method":"whoami","params":{}}"#.to_vec();
        bytes.resize(length, b' ');
        let response = harness
            .uds(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("Host", "localhost")
                    .header("Content-Type", "application/json")
                    .body(Full::new(Bytes::from(bytes)))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(harness.board.store().head().await?, head);
    }
    harness.finish().await
}

#[tokio::test]
async fn metadata_and_access_refusals_do_not_write() -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-metadata").await?;
    let head = harness.board.store().head().await?;
    let body = StreamBody::new(stream::pending::<Result<Frame<Bytes>, Infallible>>());
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        harness.uds_raw(create(&board, "auth.md").body(body)?),
    )
    .await??;
    reply(response, StatusCode::UNAUTHORIZED).await?;
    assert_eq!(harness.board.store().head().await?, head);

    for request in [
        create(&board, "duplicate.md").header(PAGE_PATH, "different.md"),
        create(&board, "mixed.md").header(REVISION, "1"),
        create(&board, "malformed%GG.md"),
        create(&board, &"m".repeat(8 * 1024)),
    ] {
        refuse(&harness, request, b"valid text", StatusCode::BAD_REQUEST).await?;
    }
    refuse(
        &harness,
        create(&board, "invalid.md"),
        b"\xff",
        StatusCode::BAD_REQUEST,
    )
    .await?;

    let (_, registered) = harness
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"wiki-outsider"}}),
        )
        .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    let denied = refuse(
        &harness,
        create(&board, "outside.md").header("Authorization", format!("Bearer {token}")),
        b"valid text",
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(denied["error"]["details"]["reason"], "not_a_member");
    harness.finish().await
}

#[tokio::test]
async fn create_replace_and_append_use_guarded_keyed_writes() -> TestResult {
    let harness = Harness::start().await?;
    let board = create_board(&harness, "wiki-writing").await?;
    let other = create_board(&harness, "wiki-other").await?;
    let before = harness.board.store().head().await?;
    let created = send_write(&harness, create(&board, "caf%C3%A9%252Fnotes.md"), b"first").await?;
    let page = created["result"]["id"].as_str().ok_or("missing page id")?;
    assert_eq!(created["result"]["revision"], 1);
    assert!(created["result"].get("path").is_none());
    let replaced = send_write(&harness, edit(&board, "replace", page, 1), b"second\n").await?;
    assert_eq!(replaced["result"]["revision"], 2);

    let append = || edit(&board, "append", page, 2).header(KEY, "wiki-append");
    let appended = send_write(&harness, append(), b"third\n").await?;
    assert_eq!(appended["result"]["revision"], 3);
    assert_eq!(appended["result"]["replayed"], false);
    assert!(appended["result"].get("markdown").is_none());
    let head = harness.board.store().head().await?;
    let replay = send_write(&harness, append(), b"third\n").await?;
    assert_eq!(replay["result"]["revision"], 3);
    assert_eq!(replay["result"]["cursor"], appended["result"]["cursor"]);
    assert_eq!(replay["result"]["replayed"], true);
    assert_eq!(harness.board.store().head().await?, head);

    let changed = refuse(&harness, append(), b"different\n", StatusCode::CONFLICT).await?;
    assert_eq!(
        changed["error"]["details"]["reason"],
        "idempotency_key_reused"
    );
    let changed_operation = refuse(
        &harness,
        edit(&board, "replace", page, 2).header(KEY, "wiki-append"),
        b"third\n",
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(
        changed_operation["error"]["details"]["reason"],
        "idempotency_key_reused"
    );
    let stale = refuse(
        &harness,
        edit(&board, "replace", page, 1),
        b"stale",
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(
        stale["error"]["details"]["reason"],
        "wiki_revision_mismatch"
    );
    assert_eq!(stale["error"]["details"]["current_revision"], 3);
    let wrong_board = refuse(
        &harness,
        edit(&other, "append", page, 3),
        b"wrong",
        StatusCode::NOT_FOUND,
    )
    .await?;
    assert!(wrong_board["error"]["details"]["current_revision"].is_null());

    let actor = harness.board.authenticate(&harness.token).await?.actor();
    let path = WikiPath::parse("café%2Fnotes.md")?;
    let snapshot = harness
        .board
        .store()
        .read_wiki_page(&actor, board.parse()?, &path, Timestamp::now())
        .await?;
    assert_eq!(snapshot.value.markdown, "second\nthird\n");
    let events = harness
        .board
        .store()
        .events_after(&before, &EventFilter::default(), 10)
        .await?;
    assert_eq!(events.len(), 3);
    assert!(matches!(
        events[0].body,
        EventBody::WikiPageCreated { revision: 1, .. }
    ));
    assert!(matches!(
        events[1].body,
        EventBody::WikiPageUpdated { revision: 2, .. }
    ));
    assert!(matches!(
        events[2].body,
        EventBody::WikiPageUpdated { revision: 3, .. }
    ));

    let (status, _) = harness.rpc_as(false, None, rotate_test_agent()).await?;
    assert_eq!(status, StatusCode::OK);
    let revoked = refuse(&harness, append(), b"third\n", StatusCode::UNAUTHORIZED).await?;
    assert!(revoked.get("result").is_none());
    harness.finish().await
}

/// A hosted wiki read or list whose board grant ends in the request guard
/// answers a retryable 503, and a keyed write replay 410
/// `snapshot_required`. A delete of other
/// text leaves a write replay, which holds no stored text, as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_wiki_replies_check_the_grant_at_release() -> TestResult {
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let gated = Some(Arc::clone(&gate));
    let harness =
        Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, gated, true).await?;
    let board = fixture_id(&harness.create_fixture_board("wiki-guard").await?, "board")?;
    let (agent, token) = harness.fixture_agent("wiki-guarded").await?;
    let bearer = format!("Bearer {token}");
    let membership = |method| harness.fixture_membership(method, &board, &agent);
    membership("add_member").await?;
    let keyed = || create(&board, "page.md").header(KEY, "guarded-create");
    let created = send_write(&harness, keyed().header("Authorization", &bearer), b"one").await?;
    let page = created["result"]["id"]
        .as_str()
        .ok_or("missing page id")?
        .to_owned();
    let list = format!("/api/v1/wiki/pages?board={board}");
    for case in ["read", "list", "replay", "kept"] {
        let (request, body) = match case {
            "read" => (read(&board, "page.md"), ""),
            "list" => (Request::get(&list).header("Host", "localhost"), ""),
            _ => (keyed(), "one"),
        };
        let request = request.header("Authorization", &bearer);
        let request = request.body(Full::new(Bytes::from_static(body.as_bytes())))?;
        let (held, release) = gate.hold_next_guard();
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(10), held).await??;
            if case == "kept" {
                board_store_sqlite::test_support::advance_redaction_generation(&harness.sqlite);
            } else {
                membership("remove_member").await?;
            }
            let _ = release.send(());
            TestResult::Ok(())
        };
        let (response, revoked) = tokio::join!(harness.uds(request), revoke);
        revoked?;
        if case == "kept" {
            let kept = reply(response?, StatusCode::OK).await?;
            assert_eq!(kept["result"]["replayed"], true);
            continue;
        }
        // A read answers a changed access with a retryable 503, a replay
        // with 410.
        let (status, code) = match case {
            "replay" => (StatusCode::GONE, "snapshot_required"),
            _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        };
        let error = reply(response?, status).await?;
        assert_eq!(error["error"]["code"], code, "{case}");
        membership("add_member").await?;
    }
    let remove = json!({"method":"remove_member","params":{"board":&board,"agent":&agent}});
    // A revision conflict names the stored revision: after a grant end it
    // is a data-free refusal.
    let outdated = || {
        let request = edit(&board, "replace", &page, 9).header("Authorization", &bearer);
        request.body(Full::new(Bytes::from_static(b"outdated")))
    };
    let conflict = reply(harness.uds(outdated()?).await?, StatusCode::CONFLICT).await?;
    assert!(conflict["error"]["details"]["current_revision"].is_number());
    let gone = super::at_guard(&harness, &gate, harness.uds(outdated()?), remove.clone());
    let refused = reply(gone.await?.0, StatusCode::GONE).await?;
    assert!(
        refused["error"]["details"].is_null(),
        "a data-free refusal: {refused}"
    );
    membership("add_member").await?;
    // A keyed replay whose decision passes its deadline reads first.
    let hold = board_store_sqlite::test_support::hold_next_revoking_commit(&harness.sqlite);
    let late = Some((hold, Duration::from_secs(6)));
    let replay = keyed().header("Authorization", &bearer);
    let replay = harness.uds(replay.body(Full::new(Bytes::from_static(b"one")))?);
    let late_reply = super::at_hold(&harness, gate.hold_next_guard(), replay, remove, late);
    let late_reply = reply(late_reply.await?.0, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(
        late_reply["error"]["details"]["read_first"], true,
        "{late_reply}"
    );
    harness.finish().await
}

/// A local wiki read notes `started`: a read that starts while a delete is
/// in progress goes out when that delete rolls back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_wiki_read_goes_out_through_a_delete_in_progress() -> TestResult {
    let harness =
        Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, false).await?;
    let board = create_board(&harness, "wiki-local").await?;
    send_write(&harness, create(&board, "local.md"), b"local").await?;
    let task =
        json!({"method":"create_item","params":{"kind":"task","board":&board,"title":"Gone"}});
    let item = harness.rpc(task).await?.1["result"]["item"]["id"].clone();
    let moves = board_store::ItemVisibility::AllItemMoves;
    let scope = board_store::VisibilityScope::hosted(board_core::AgentId::new(), vec![], moves);
    let _moves = harness.board.store().watch_visibility(scope).await?;
    board_store_sqlite::test_support::fail_next_revoking_commit(&harness.sqlite);
    let (at_read, writer) =
        board_store_sqlite::test_support::hold_next_member_read(&harness.sqlite);
    let read_during = async {
        let wait = Duration::from_secs(10);
        tokio::task::spawn_blocking(move || at_read.recv_timeout(wait)).await??;
        let response = harness.uds(read(&board, "local.md").body(Full::new(Bytes::new()))?);
        let response = tokio::time::timeout(Duration::from_secs(3), response).await;
        writer.send(())?;
        TestResult::Ok(response?)
    };
    let delete = json!({"method":"delete_item","params":{"item":item}});
    let (deleted, response) = tokio::join!(harness.rpc(delete), read_during);
    assert_eq!(
        deleted?.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "the delete rolls back"
    );
    reply(response??, StatusCode::OK).await?;
    harness.finish().await
}
