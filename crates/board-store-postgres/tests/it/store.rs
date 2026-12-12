//! `PgStore` on a disposable workspace: the backend-neutral conformance
//! cases that this backend implements so far, slug conflicts from the slug
//! guard, idempotent replay, workspace isolation, the event order of two
//! handles that write at the same time, session recovery, read budgets and
//! driver logs.

use std::{
    collections::HashSet,
    error::Error,
    future::Future,
    sync::{
        Arc, Mutex,
        mpsc::{self, Sender},
    },
    thread,
};

use board_core::{
    ActorRef, AgentKind, AgentName, BoardRef, BoardSlug, ConflictReason, EventBody, Fingerprint,
    IdempotencyKey, ItemKind, NewAgent, PageRequest, Seq, StatusName, StatusRef, StoreId,
    Timestamp, TokenDigest,
    input::{BoardPatch, NewBoard},
};
use board_store::{EventFilter, Idempotency, Store, StoreError, WriteCtx, conformance};
use board_store_postgres::{PgStore, RuntimeOpenError, migrate};
use postgres::NoTls;

use crate::{fixture::Workspace, harness::TestResult};

/// A migrated workspace and a store on it, opened as the runtime role.
fn workspace() -> Result<(Workspace, PgStore), Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    workspace.grant_store_access()?;
    let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
    Ok((workspace, store))
}

/// Runs `case` on a Tokio runtime. The sync clients connect and close on
/// this thread, outside the runtime.
fn run<T, F: Future<Output = Result<T, Box<dyn Error>>>>(case: F) -> Result<T, Box<dyn Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(case)
}

fn conformance_case<F, Fut>(case: F) -> TestResult
where
    F: FnOnce(Arc<dyn Store>) -> Fut,
    Fut: Future<Output = Result<(), StoreError>>,
{
    let (_workspace, store) = workspace()?;
    run(async move { Ok(case(Arc::new(store)).await?) })
}

#[test]
fn board_status_contract() -> TestResult {
    conformance_case(conformance::board_status_contract)
}

#[test]
fn estimate_scale_contract() -> TestResult {
    conformance_case(conformance::estimate_scale_contract)
}

#[test]
fn list_boards_member_filter_contract() -> TestResult {
    conformance_case(conformance::list_boards_member_filter_contract)
}

fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
    }
}

/// Registers `name` and returns its write context.
async fn agent(store: &dyn Store, name: &str) -> Result<WriteCtx, Box<dyn Error>> {
    let digest = TokenDigest::new([name.len().try_into()?; 32]);
    let new = NewAgent {
        name: AgentName::parse(name)?,
        parent: None,
        ttl_secs: None,
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let agent = store.register_agent(&admin(1), new, digest).await?.value;
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: (&agent).into(),
            token_digest: digest,
        },
        now: Timestamp(2),
        idempotency: None,
        surface: None,
    })
}

fn board(slug: &str) -> Result<NewBoard, StoreError> {
    Ok(NewBoard {
        slug: BoardSlug::parse(slug)?,
        name: slug.into(),
        description: String::new(),
        instructions: board_core::Instructions::empty(),
        task_statuses: None,
        project_statuses: None,
    })
}

#[test]
fn slug_guard_conflicts_and_idempotent_replay() -> TestResult {
    let (_workspace, store) = workspace()?;
    run(async move {
        let ctx = agent(&store, "slug-owner").await?;
        let first = store.create_board(&ctx, board("alpha")?).await?.value;
        let rename = BoardPatch {
            slug: Some(BoardSlug::parse("beta")?),
            ..BoardPatch::default()
        };
        store.update_board(&ctx, first.board.id, rename).await?;
        // `alpha` is now an alias of the first board: the slug guard refuses
        // it as another board's slug.
        let reserved = store.create_board(&ctx, board("alpha")?).await;
        assert!(
            matches!(&reserved, Err(StoreError::Conflict(ConflictReason::SlugReserved { board })) if *board == first.board.id),
            "{reserved:?}"
        );
        let taken = store.create_board(&ctx, board("beta")?).await;
        assert!(
            matches!(taken, Err(StoreError::Conflict(ConflictReason::SlugTaken))),
            "{taken:?}"
        );
        let slug = BoardRef::Slug(BoardSlug::parse("alpha")?);
        assert_eq!(store.resolve_board(&slug).await?, first.board.id);

        let mut keyed = ctx.clone();
        keyed.idempotency = Some(Idempotency {
            key: IdempotencyKey::parse("create-gamma")?,
            method: "board.create".into(),
            fingerprint: Fingerprint::from_bytes([7; 32]),
        });
        let created = store.create_board(&keyed, board("gamma")?).await?;
        let replayed = store.create_board(&keyed, board("gamma")?).await?;
        assert!(!created.replayed && replayed.replayed);
        assert_eq!(replayed.events, Vec::new());
        assert_eq!(replayed.value, created.value);
        assert_eq!(replayed.cursor, created.cursor);
        if let Some(idempotency) = &mut keyed.idempotency {
            idempotency.fingerprint = Fingerprint::from_bytes([8; 32]);
        }
        let reused = store.create_board(&keyed, board("gamma")?).await;
        assert!(
            matches!(
                reused,
                Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
            ),
            "{reused:?}"
        );
        // A taken token digest (same name length, same test digest) is
        // refused before any insert, so no refused row reaches the server log.
        let taken = agent(&store, "same-len-x").await.err();
        let taken = taken.as_ref().and_then(|e| e.downcast_ref::<StoreError>());
        assert!(
            matches!(taken, Some(StoreError::Conflict(ConflictReason::NameTaken))),
            "{taken:?}"
        );
        let other = agent(&store, "rotator").await?.actor.id().ok_or("no id")?;
        let rotated = store
            .rotate_agent_token(&admin(3), other, TokenDigest::new([10; 32]))
            .await;
        assert!(
            matches!(&rotated, Err(StoreError::Internal(text)) if text.contains("digest already")),
            "{rotated:?}"
        );

        let backlog = &first.task_statuses[0];
        let name = StatusName::parse(&backlog.name.as_str().to_uppercase())?;
        let (task, project) = (ItemKind::Task, ItemKind::Project);
        assert_eq!(
            store
                .resolve_status(first.board.id, task, &StatusRef::Name(name))
                .await?,
            backlog.id
        );
        assert_eq!(
            store
                .resolve_status(first.board.id, task, &StatusRef::Id(backlog.id))
                .await?,
            backlog.id
        );
        let other_kind = store
            .resolve_status(first.board.id, project, &StatusRef::Id(backlog.id))
            .await;
        assert!(
            matches!(other_kind, Err(StoreError::NotFound { .. })),
            "{other_kind:?}"
        );
        let missing = store.delete_board(&ctx, first.board.id).await;
        assert!(
            matches!(&missing, Err(StoreError::Internal(text)) if text.contains("not yet implemented")),
            "{missing:?}"
        );
        Ok(())
    })
}

#[test]
fn workspaces_are_isolated() -> TestResult {
    let (first_workspace, first) = workspace()?;
    let (second_workspace, second) = workspace()?;
    let first_id = first.store_id();
    let mismatch = PgStore::open(
        &second_workspace.runtime_config(),
        NoTls,
        &second_workspace.schema,
        Some(first_id),
    );
    assert!(matches!(mismatch, Err(RuntimeOpenError::StoreIdMismatch)));
    // The second runtime role cannot use the first workspace at all.
    let other = PgStore::open(
        &second_workspace.runtime_config(),
        NoTls,
        &first_workspace.schema,
        None,
    );
    assert!(matches!(other, Err(RuntimeOpenError::PermissionDenied)));
    run(async move {
        let ctx = agent(&first, "isolated").await?;
        let created = store_board(&first, &ctx, "shared-slug").await?;
        let slug = BoardRef::Slug(BoardSlug::parse("shared-slug")?);
        assert_eq!(first.resolve_board(&slug).await?, created);
        assert!(matches!(
            second.resolve_board(&slug).await,
            Err(StoreError::NotFound { .. })
        ));
        assert_eq!(
            second.list_agents(PageRequest::first()).await?.items,
            Vec::new()
        );
        assert_eq!(second.head().await?.seq, Seq::ZERO);
        Ok(())
    })
}

async fn store_board(
    store: &dyn Store,
    ctx: &WriteCtx,
    slug: &str,
) -> Result<board_core::BoardId, Box<dyn Error>> {
    Ok(store.create_board(ctx, board(slug)?).await?.value.board.id)
}

/// Runs `sql` (`{s}` is the schema) in a transaction of another session as
/// the runtime role, and holds it open until the returned sender drops.
fn hold(workspace: &Workspace, sql: &str) -> Result<Sender<()>, Box<dyn Error>> {
    let (config, sql) = (
        workspace.runtime_config(),
        sql.replace("{s}", &workspace.schema),
    );
    let (ready, held) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    thread::spawn(move || {
        let result = config.connect(NoTls).and_then(|mut client| {
            let mut tx = client.transaction()?;
            tx.batch_execute(&sql)?;
            let _ = ready.send(Ok(()));
            let _ = released.recv();
            tx.rollback()
        });
        if let Err(error) = result {
            let _ = ready.send(Err(error.code().map(|code| code.code().to_owned())));
        }
    });
    held.recv()?
        .map_err(|code| format!("hold refused ({code:?})"))?;
    Ok(release)
}

#[test]
fn concurrent_event_order_contract() -> TestResult {
    conformance_case(conformance::concurrent_event_order_contract)
}

/// Two handles on one workspace stand for two processes. Another session
/// takes the write lock and adds an event that it never commits, while 16
/// writes from both handles wait. A reader sees no event and no gap during
/// the overlap. After the rollback every board commits, with one event per
/// number from the head before, so the rolled-back number left no gap.
#[test]
fn two_writers_keep_one_event_order() -> TestResult {
    let (workspace, first) = workspace()?;
    let second = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
    // Borrowed: the fixture connects when it drops, so it drops outside the runtime.
    let workspace = &workspace;
    run(async move {
        let first: Arc<dyn Store> = Arc::new(first);
        let second: Arc<dyn Store> = Arc::new(second);
        let ctx = agent(first.as_ref(), "writer").await?;
        let start = first.head().await?;
        let release = hold(
            workspace,
            "SELECT 1 FROM {s}.settings WHERE key = 'postgres_write_lock' FOR UPDATE; \
             INSERT INTO {s}.events (seq, tag, at, actor_name, kind, data) \
             SELECT max(seq) + 1, 0, 0, 'other', 'board_created', '{}' FROM {s}.events",
        )?;
        let mut writes = tokio::task::JoinSet::new();
        for n in 0..16 {
            let store = Arc::clone(if n % 2 == 0 { &first } else { &second });
            let ctx = ctx.clone();
            writes
                .spawn(async move { store.create_board(&ctx, board(&format!("race-{n}"))?).await });
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            second.head().await?,
            start,
            "an event showed under the lock"
        );
        let filter = EventFilter::default();
        assert_eq!(first.events_after(&start, &filter, 500).await?, Vec::new());
        drop(release);
        let mut created = HashSet::new();
        while let Some(write) = writes.join_next().await {
            created.insert(write??.value.board.id);
        }
        assert_eq!(created.len(), 16);
        let events = first.events_after(&start, &filter, 500).await?;
        let seqs: Vec<u64> = events.iter().map(|event| event.seq.0).collect();
        let from = start.seq.0 + 1;
        assert_eq!(
            seqs,
            (from..from + u64::try_from(seqs.len())?).collect::<Vec<_>>()
        );
        let logged: HashSet<_> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::BoardCreated { board, .. } => Some(board.id),
                _ => None,
            })
            .collect();
        assert_eq!(logged, created);
        Ok(())
    })
}

/// Runs `sql` as the server administrator, off the runtime threads.
async fn as_admin(admin: &Arc<Mutex<postgres::Client>>, sql: String) -> TestResult {
    let admin = Arc::clone(admin);
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut admin = admin.lock().map_err(|e| e.to_string())?;
        admin
            .batch_execute(&sql)
            .map_err(|e| format!("admin statement ({:?})", e.code()))
    })
    .await??;
    Ok(())
}

/// Calls `op` until it succeeds, at most `tries` times. Every failure must
/// be `Unavailable`; the last one is returned when none succeeds.
async fn until_ok<T, F: Future<Output = Result<T, StoreError>>>(
    tries: usize,
    mut op: impl FnMut() -> F,
) -> Result<T, StoreError> {
    let mut last = None;
    for _ in 0..tries {
        match op().await {
            Ok(value) => return Ok(value),
            Err(StoreError::Unavailable(text)) => last = Some(StoreError::Unavailable(text)),
            Err(other) => return Err(other),
        }
    }
    Err(last.unwrap_or(StoreError::Internal("no try".into())))
}

/// A lost writer or reader session opens again and is validated again
/// before its next use, a reader slot that cannot open again never holds
/// up the live readers, and a workspace whose `store_id` changed is never
/// served.
#[test]
fn lost_sessions_reconnect_and_revalidate() -> TestResult {
    let (workspace, store) = workspace()?;
    let admin = Arc::new(Mutex::new(workspace.admin()?));
    let mut migrator = workspace.migrator()?;
    let role = format!("{}_rt", workspace.schema);
    let end = |filter: &str| {
        format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}' {filter}"
        )
    };
    let ctx = run(async {
        let ctx = agent(&store, "recover").await?;
        store_board(&store, &ctx, "before").await?;
        // The newest session is a reader (the writer opens first), and no
        // session can open again: one read can fail, the next ones use the
        // live readers.
        as_admin(
            &admin,
            format!(
                "ALTER ROLE {role} NOLOGIN; {}",
                end("ORDER BY backend_start DESC LIMIT 1")
            ),
        )
        .await?;
        let mut failed = 0;
        for _ in 0..10 {
            match store.head().await {
                Ok(_) => {}
                Err(StoreError::Unavailable(_)) => failed += 1,
                Err(other) => return Err(other.into()),
            }
        }
        assert!(failed <= 1, "{failed} reads failed with live readers idle");
        as_admin(&admin, format!("ALTER ROLE {role} LOGIN; {}", end(""))).await?;
        // The first write after the loss can fail (its outcome is unknown);
        // the next one reconnects.
        until_ok(2, || async {
            store.create_board(&ctx, board("after")?).await
        })
        .await?;
        // Each idle reader still looks open and fails once: at most five.
        until_ok(6, || store.head()).await?;
        Ok::<_, Box<dyn Error>>(ctx)
    })?;
    migrator.execute(
        &format!(
            "UPDATE {}.meta SET value = $1 WHERE key = 'store_id'",
            workspace.schema
        ),
        &[&StoreId::new().to_string()],
    )?;
    run(async {
        as_admin(&admin, end("")).await?;
        let write = until_ok(2, || async {
            store.create_board(&ctx, board("refused")?).await
        })
        .await;
        assert!(
            matches!(&write, Err(StoreError::Unavailable(text)) if text.contains("store_id")),
            "{write:?}"
        );
        let read = until_ok(7, || store.head()).await;
        assert!(
            matches!(&read, Err(StoreError::Unavailable(text)) if text.contains("store_id")),
            "{read:?}"
        );
        Ok(())
    })
}

/// A budgeted event read waits for a read share and runs only within its
/// budget: `QueryBusy` before it starts, `QueryBudget` after.
#[test]
fn budgeted_event_reads_stop_at_the_budget() -> TestResult {
    let (workspace, store) = workspace()?;
    let start = board_core::Cursor::start(store.store_id());
    let filter = EventFilter::default();
    run(async {
        let held = store.hold_query_permits().await?;
        let busy = store.events_after_budgeted(&start, &filter, 10).await;
        assert!(matches!(busy, Err(StoreError::QueryBusy(_))), "{busy:?}");
        drop(held);
        assert_eq!(
            store.events_after_budgeted(&start, &filter, 10).await?,
            Vec::new()
        );
        Ok(())
    })?;
    let release = hold(
        &workspace,
        "LOCK TABLE ONLY {s}.events IN ACCESS EXCLUSIVE MODE",
    )?;
    let spent = run(async {
        let spent = store.events_after_budgeted(&start, &filter, 10).await;
        assert!(
            matches!(spent, Err(StoreError::QueryBudget(_))),
            "{spent:?}"
        );
        Ok(())
    });
    drop(release);
    spent
}

/// The driver logs statements and bind values at debug level. The bind
/// values show as hidden, so no name, digest or text reaches the log.
#[test]
fn driver_debug_logs_hold_no_bind_values() -> TestResult {
    use std::fmt::Write as _;
    struct Capture(Mutex<String>);
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            if let Ok(mut text) = self.0.lock() {
                let _ = writeln!(text, "{}", record.args());
            }
        }
        fn flush(&self) {}
    }
    static CAPTURE: Capture = Capture(Mutex::new(String::new()));
    log::set_logger(&CAPTURE).map_err(|e| e.to_string())?;
    log::set_max_level(log::LevelFilter::Debug);
    let (_workspace, store) = workspace()?;
    run(async {
        let ctx = agent(&store, "logged-agent-5c1e").await?;
        let mut new = board("logged-board-5c1e")?;
        new.name = "logged-name-5c1e".into();
        store.create_board(&ctx, new).await?;
        Ok(())
    })?;
    let text = CAPTURE.0.lock().map_err(|e| e.to_string())?.clone();
    assert!(
        text.contains("executing statement"),
        "the driver logged no statement"
    );
    assert!(
        text.contains("<hidden>"),
        "the driver logged no bind values"
    );
    assert!(!text.contains("5c1e"), "a bind value reached the log");
    Ok(())
}
