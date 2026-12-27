//! Security boundary: a buffered copy of a stored payload (an SSE
//! replay page, a live feed event that waits in its queue, a private inbox
//! replay page) is reloaded after a comment delete, so the bytes that a
//! stream hands off after the delete commit hold no removed text.

use std::sync::Arc;

use board_core::{
    ActorRef, AgentKind, AgentName, AgentRef, BoardSlug, CommentBody, CommentKind, Cursor,
    Description, ItemKind, ItemTitle, MessageBody, NewAgent, Priority, Timestamp, TokenDigest,
    input::{NewBoard, NewItem, Position, Precondition},
};
use board_daemon::{Board, DaemonMeta, EventHub, HubItem, InboxHubItem};
use board_store::{EventFilter, SendMessage, Store, WriteCtx};
use board_store_sqlite::SqliteStore;
use futures::StreamExt;
use tokio::time::{Duration, timeout};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SECRET: &str = "ghp_LVP08BufferedSecret0123456789";

async fn agent(store: &dyn Store, name: &str, digest: u8) -> TestResult<WriteCtx> {
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(1),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse(name)?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([digest; 32]),
        )
        .await?
        .value;
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&agent),
            token_digest: TokenDigest::new([digest; 32]),
        },
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
    })
}

async fn fixture() -> TestResult<(
    tempfile::TempDir,
    Arc<dyn Store>,
    WriteCtx,
    board_core::ItemId,
)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let store: Arc<dyn Store> =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let author = agent(store.as_ref(), "redaction-author", 41).await?;
    let board = store
        .create_board(
            &author,
            NewBoard {
                slug: BoardSlug::parse("redaction")?,
                name: "redaction".to_owned(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
                instructions: board_core::Instructions::empty(),
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &author,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(board_core::CreatorLevel::None),
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("buffered copies")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    Ok((dir, store, author, item.id))
}

async fn add(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: board_core::ItemId,
    body: &str,
) -> TestResult<board_core::CommentId> {
    Ok(store
        .add_comment(
            ctx,
            item,
            CommentBody::parse(body)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment
        .id)
}

/// An SSE replay page loaded before the delete, and a live event that waits
/// in the feed queue across it, hand off no removed text after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_streams_reload_payloads_buffered_across_a_delete() -> TestResult {
    let (_dir, store, author, item) = fixture().await?;
    let hub = EventHub::new(Arc::clone(&store));
    let start = Cursor::start(store.store_id());
    let filter = EventFilter {
        boards: Vec::new(),
        item: None,
        member: None,
    };

    // Replay: the page holds the secret behind an earlier event.
    let secret = add(store.as_ref(), &author, item, &format!("replayed {SECRET}")).await?;
    let mut replay = Box::pin(hub.subscribe(filter.clone(), Some(start)));
    let first = timeout(Duration::from_secs(5), replay.next()).await?;
    assert!(matches!(first, Some(HubItem::Event(_))));
    // Live: the first poll reads the head and then waits on the feed. The
    // stream keeps that wait across the timeout, so the next write waits in
    // its feed queue while nobody polls, as for a slow subscriber.
    let mut live = Box::pin(hub.subscribe(filter, None));
    assert!(
        timeout(Duration::from_millis(200), live.next())
            .await
            .is_err()
    );
    let live_secret = add(store.as_ref(), &author, item, &format!("live {SECRET}")).await?;
    store.delete_comment(&author, secret).await?;
    store.delete_comment(&author, live_secret).await?;

    let mut leaks = Vec::new();
    for (name, stream) in [("replay", &mut replay), ("live", &mut live)] {
        let mut deletes = 0;
        while deletes < 2 {
            let Some(HubItem::Event(event)) =
                timeout(Duration::from_secs(5), stream.next()).await?
            else {
                return Err("the stream ended or reset".into());
            };
            if serde_json::to_string(event.as_ref())?.contains(SECRET) {
                leaks.push(format!("{name}: seq {}", event.seq.0));
            }
            if event.body.kind() == board_core::EventKind::CommentDeleted {
                deletes += 1;
            }
        }
    }
    assert_eq!(leaks, Vec::<String>::new(), "a stream sent removed text");
    Ok(())
}

/// A private inbox replay page loaded before a delete of a structured answer
/// hands off no removed answer after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_inbox_stream_reloads_a_page_buffered_across_a_delete() -> TestResult {
    let (_dir, store, asker, item) = fixture().await?;
    let target = agent(store.as_ref(), "redaction-target", 42).await?;
    let board_id = store.get_item(item).await?.value.card.board_id;
    store.join_board(&target, board_id).await?;
    let asker_id = asker.actor.id().ok_or("asker id")?;
    let cursor = store.inbox_head(asker_id).await?;
    // An earlier event in the page, then the wait-clear notice that copies
    // the structured answers.
    store
        .send_message(
            &target,
            SendMessage {
                recipients: vec![asker_id],
                subject: None,
                body: MessageBody::parse("an earlier direct message")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    let (questions, rendered) =
        board_core::render_wait_questions(vec![board_core::WaitQuestion {
            id: "q".to_owned(),
            header: "Q".to_owned(),
            question: "Choose one".to_owned(),
            options: vec![
                board_core::WaitOption {
                    label: "A".to_owned(),
                    description: None,
                },
                board_core::WaitOption {
                    label: "B".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let wait = store
        .set_waiting(
            &asker,
            item,
            board_core::SetWaiting {
                agent: target.actor.id().ok_or("target id")?,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let answer = store
        .answer_wait(
            &target,
            item,
            board_core::AnswerWait {
                wait,
                answers: vec![board_core::WaitAnswer {
                    question_id: "q".to_owned(),
                    selected: vec![0],
                    freeform: Some(SECRET.to_owned()),
                }],
            },
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let board = Board::new(
        Arc::clone(&store),
        DaemonMeta {
            version: "test".to_owned(),
            build: "redaction-test".to_owned(),
            pid: 1,
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        },
    );
    let mut stream = Box::pin(board.inbox_stream(asker_id, Some(cursor)));
    let first = timeout(Duration::from_secs(5), stream.next()).await?;
    assert!(matches!(first, Some(InboxHubItem::Event(_))));
    store.delete_comment(&target, answer.id).await?;
    let mut sent = Vec::new();
    while let Ok(Some(InboxHubItem::Event(event))) =
        timeout(Duration::from_millis(500), stream.next()).await
    {
        sent.push(serde_json::to_string(event.as_ref())?);
    }
    assert!(
        sent.iter().any(|bytes| bytes.contains("message_received")),
        "the stream handed off the wait-clear notice"
    );
    assert!(
        sent.iter().all(|bytes| !bytes.contains(SECRET)),
        "the inbox stream sent a removed answer"
    );
    Ok(())
}

/// G1: a live event that waits in the feed queue while a
/// replay is still going on, across a delete that commits before the next
/// replay read, is reloaded from the store. The replay read after the delete
/// must not make the queued copy pass the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_live_queue_reloads_events_queued_before_a_delete() -> TestResult {
    let (_dir, store, author, item) = fixture().await?;
    let board_id = store.get_item(item).await?.value.card.board_id;
    let filter = EventFilter {
        boards: vec![board_id],
        item: None,
        member: None,
    };
    let start = Cursor::start(store.store_id());
    let matching = store.events_after(&start, &filter, 500).await?.len();
    // An event on no board ends the replay range, so the stream reads one
    // more replay page after it hands off the last matching event.
    agent(store.as_ref(), "redaction-bystander", 43).await?;
    let hub = EventHub::new(Arc::clone(&store));
    let mut stream = Box::pin(hub.subscribe(filter, Some(start)));
    for _ in 0..matching {
        let next = timeout(Duration::from_secs(5), stream.next()).await?;
        assert!(matches!(next, Some(HubItem::Event(_))));
    }
    // Nobody polls: the comment's event waits in the feed queue, and the
    // delete commits before the stream reads its next replay page.
    let secret = add(store.as_ref(), &author, item, &format!("queued {SECRET}")).await?;
    store.delete_comment(&author, secret).await?;

    let mut leaks = Vec::new();
    loop {
        let Some(HubItem::Event(event)) = timeout(Duration::from_secs(5), stream.next()).await?
        else {
            return Err("the stream ended or reset".into());
        };
        if serde_json::to_string(event.as_ref())?.contains(SECRET) {
            leaks.push(event.seq.0);
        }
        if event.body.kind() == board_core::EventKind::CommentDeleted {
            break;
        }
    }
    assert_eq!(
        leaks,
        Vec::<u64>::new(),
        "the stream sent the deleted text from its feed queue"
    );
    Ok(())
}
