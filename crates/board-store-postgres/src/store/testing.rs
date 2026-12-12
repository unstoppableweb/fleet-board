//! The `PgStore` cases. The `it` binary runs them through these entry points
//! (feature `pg-tests`), so no public type implements `Store`.

use std::{
    any::Any,
    error::Error,
    future::Future,
    sync::{Arc, Mutex},
};

use board_core::{
    ActorRef, AgentKind, AgentName, BoardRef, BoardSlug, ConflictReason, EventBody, Fingerprint,
    IdempotencyKey, ItemKind, NewAgent, PageRequest, Seq, StatusName, StatusRef, StoreId,
    Timestamp, TokenDigest,
    input::{BoardPatch, NewBoard},
};
use board_store::{EventFilter, Idempotency, Store, StoreError, WriteCtx, conformance};
use postgres::{Config, NoTls};

use super::PgStore;
use crate::RuntimeOpenError;

type TestResult = Result<(), Box<dyn Error>>;

/// Asserts that `$value` matches the pattern, and shows it when not.
macro_rules! expect {
    ($value:ident, $($pattern:tt)+) => {
        assert!(matches!(&$value, $($pattern)+), "{:?}", $value)
    };
}

/// One migrated workspace from the `it` binary's fixture, with store
/// grants. Dropping `guard` removes the workspace.
pub struct Fixture {
    pub schema: String,
    pub runtime: Config,
    pub migrator: Config,
    pub admin: Config,
    pub guard: Box<dyn Any>,
}

impl std::fmt::Debug for Fixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fixture")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

/// Makes a new [`Fixture`].
pub type NewFixture<'a> = &'a dyn Fn() -> Result<Fixture, Box<dyn Error>>;

/// A migrated workspace and a store on it, opened as the runtime role.
fn workspace(new: NewFixture<'_>) -> Result<(Fixture, PgStore), Box<dyn Error>> {
    let workspace = new()?;
    let store = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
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

fn conformance_case<F, Fut>(new: NewFixture<'_>, case: F) -> TestResult
where
    F: FnOnce(Arc<dyn Store>) -> Fut,
    Fut: Future<Output = Result<(), StoreError>>,
{
    let (_workspace, store) = workspace(new)?;
    run(async move { Ok(case(Arc::new(store)).await?) })
}

pub fn board_status_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::board_status_contract)
}

pub fn estimate_scale_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::estimate_scale_contract)
}

pub fn list_boards_member_filter_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::list_boards_member_filter_contract)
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

pub fn slug_guard_conflicts_and_idempotent_replay(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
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
        expect!(reserved, Err(StoreError::Conflict(ConflictReason::SlugReserved { board })) if *board == first.board.id);
        let taken = store.create_board(&ctx, board("beta")?).await;
        expect!(taken, Err(StoreError::Conflict(ConflictReason::SlugTaken)));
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
        expect!(
            reused,
            Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
        );
        // A taken token digest (same name length, same test digest) is
        // refused before any insert, so no refused row reaches the server log.
        let taken = agent(&store, "same-len-x").await.err();
        let taken = taken.as_ref().and_then(|e| e.downcast_ref::<StoreError>());
        expect!(taken, Some(StoreError::Conflict(ConflictReason::NameTaken)));
        let other = agent(&store, "rotator").await?.actor.id().ok_or("no id")?;
        let rotated = store
            .rotate_agent_token(&admin(3), other, TokenDigest::new([10; 32]))
            .await;
        expect!(rotated, Err(StoreError::Internal(text)) if text.contains("digest already"));

        let backlog = &first.task_statuses[0];
        let name = StatusName::parse(&backlog.name.as_str().to_uppercase())?;
        let (by_name, by_id) = (StatusRef::Name(name), StatusRef::Id(backlog.id));
        let resolve = |kind, status| store.resolve_status(first.board.id, kind, status);
        assert_eq!(resolve(ItemKind::Task, &by_name).await?, backlog.id);
        assert_eq!(resolve(ItemKind::Task, &by_id).await?, backlog.id);
        let other_kind = resolve(ItemKind::Project, &by_id).await;
        expect!(other_kind, Err(StoreError::NotFound { .. }));
        let missing = store.delete_board(&ctx, first.board.id).await;
        expect!(missing, Err(StoreError::Internal(text)) if text.contains("not yet implemented"));
        Ok(())
    })
}

pub fn workspaces_are_isolated(new: NewFixture<'_>) -> TestResult {
    let (first_workspace, first) = workspace(new)?;
    let (second_workspace, second) = workspace(new)?;
    let role = &second_workspace.runtime;
    let mismatch = PgStore::open(
        role,
        NoTls,
        &second_workspace.schema,
        Some(first.store_id()),
    );
    expect!(mismatch, Err(RuntimeOpenError::StoreIdMismatch));
    // The second runtime role cannot use the first workspace at all.
    let other = PgStore::open(role, NoTls, &first_workspace.schema, None);
    expect!(other, Err(RuntimeOpenError::PermissionDenied));
    run(async move {
        let ctx = agent(&first, "isolated").await?;
        let created = store_board(&first, &ctx, "shared-slug").await?;
        let slug = BoardRef::Slug(BoardSlug::parse("shared-slug")?);
        assert_eq!(first.resolve_board(&slug).await?, created);
        let unknown = second.resolve_board(&slug).await;
        expect!(unknown, Err(StoreError::NotFound { .. }));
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

pub fn concurrent_event_order_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::concurrent_event_order_contract)
}

/// Two handles on one workspace stand for two processes. A test trigger
/// stops each writer at its board's first event, before its commit, on its
/// own advisory lock (key 4242, or 4243 for `race-two`). While writer 1 is
/// stopped and writer 2 waits for the write lock, a reader sees no event.
/// After writer 1 commits, the reader sees its board and not writer 2's;
/// after writer 2 commits, one event per number, writer 1's board first.
pub fn two_writers_keep_one_event_order(new: NewFixture<'_>) -> TestResult {
    let (workspace, first) = workspace(new)?;
    let second = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    let admin = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    workspace.migrator.connect(NoTls)?.batch_execute(&format!(
        "CREATE FUNCTION {s}.pause() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM pg_catalog.pg_advisory_xact_lock(CASE WHEN NEW.data LIKE '%race-two%' \
         THEN 4243 ELSE 4242 END); RETURN NEW; END $$; \
         CREATE TRIGGER pause AFTER INSERT ON {s}.events FOR EACH ROW EXECUTE FUNCTION {s}.pause()",
        s = workspace.schema
    ))?;
    let (first, second) = (Arc::new(first), Arc::new(second));
    let filter = EventFilter::default();
    run(async {
        let ctx = agent(first.as_ref(), "writer").await?;
        let start = first.head().await?;
        // The boards that the reader sees, in log order, and the numbers.
        let seen = || async {
            let events = second.events_after(&start, &filter, 500).await?;
            let boards: Vec<_> = events
                .iter()
                .filter_map(|event| match &event.body {
                    EventBody::BoardCreated { board, .. } => Some(board.id),
                    _ => None,
                })
                .collect();
            let seqs: Vec<u64> = events.iter().map(|event| event.seq.0).collect();
            Ok::<_, StoreError>((boards, seqs))
        };
        as_admin(
            &admin,
            "SELECT pg_advisory_lock(4242), pg_advisory_lock(4243)".into(),
        )
        .await?;
        let write = |store: &Arc<PgStore>, slug: &'static str| {
            let (store, ctx) = (Arc::clone(store), ctx.clone());
            tokio::spawn(async move { store.create_board(&ctx, board(slug)?).await })
        };
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(200));
        let one = write(&first, "race-one");
        pause().await;
        let two = write(&second, "race-two");
        pause().await;
        assert_eq!(
            seen().await?,
            (Vec::new(), Vec::new()),
            "an event showed before its commit"
        );
        as_admin(&admin, "SELECT pg_advisory_unlock(4242)".into()).await?;
        let one = one.await??.value.board.id;
        pause().await;
        assert_eq!(
            seen().await?.0,
            vec![one],
            "writer 2 showed before its commit"
        );
        as_admin(&admin, "SELECT pg_advisory_unlock(4243)".into()).await?;
        let two = two.await??.value.board.id;
        let (boards, seqs) = seen().await?;
        assert_eq!(boards, vec![one, two]);
        let from = start.seq.0 + 1;
        assert_eq!(
            seqs,
            (from..from + u64::try_from(seqs.len())?).collect::<Vec<_>>()
        );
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
pub fn lost_sessions_reconnect_and_revalidate(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let admin = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let mut migrator = workspace.migrator.connect(NoTls)?;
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
        let newest = end("ORDER BY backend_start DESC LIMIT 1");
        as_admin(&admin, format!("ALTER ROLE {role} NOLOGIN; {newest}")).await?;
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
    let id = StoreId::new();
    migrator.batch_execute(&format!(
        "UPDATE {}.meta SET value = '{id}' WHERE key = 'store_id'",
        workspace.schema
    ))?;
    run(async {
        as_admin(&admin, end("")).await?;
        let write = until_ok(2, || async {
            store.create_board(&ctx, board("refused")?).await
        })
        .await;
        expect!(write, Err(StoreError::Unavailable(text)) if text.contains("store_id"));
        let read = until_ok(7, || store.head()).await;
        expect!(read, Err(StoreError::Unavailable(text)) if text.contains("store_id"));
        Ok(())
    })
}

/// A budgeted event read never waits past its budget: `QueryBudget` when
/// a reconnect or a statement waits for a lock, `QueryBusy` before a start.
pub fn budgeted_event_reads_stop_at_the_budget(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    store.forget_readers()?;
    let admin = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let (start, filter) = (
        board_core::Cursor::start(store.store_id()),
        EventFilter::default(),
    );
    let lock = |table| {
        format!(
            "BEGIN; LOCK TABLE ONLY {}.{table} IN ACCESS EXCLUSIVE MODE",
            workspace.schema
        )
    };
    run(async {
        for table in ["meta", "events"] {
            // `meta` stops the reconnect (every reader slot is empty), `events` the read.
            as_admin(&admin, lock(table)).await?;
            let begun = std::time::Instant::now();
            let spent = store.events_after_budgeted(&start, &filter, 10).await;
            let waited = begun.elapsed();
            as_admin(&admin, "ROLLBACK".into()).await?;
            expect!(spent, Err(StoreError::QueryBudget(_)));
            assert!(
                waited < std::time::Duration::from_secs(2),
                "{table}: waited {waited:?}"
            );
        }
        let _held = store.hold_query_permits().await?;
        let busy = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(busy, Err(StoreError::QueryBusy(_)));
        Ok(())
    })
}

/// A session where the server can log bind values is refused. Only a role,
/// database, session or start-up setting pins the log off, not a reloadable
/// configuration file or a default.
pub fn sessions_refuse_parameter_logging(new: NewFixture<'_>) -> TestResult {
    let settings = |max: &str, source: &str| {
        [
            ("log_parameter_max_length", max, source),
            ("log_parameter_max_length_on_error", "0", "session"),
        ]
        .map(|(name, setting, source)| (name.to_owned(), setting.to_owned(), source.to_owned()))
    };
    for (max, source, quiet) in [
        ("0", "user", true),
        ("0", "database", true),
        ("0", "configuration file", false),
        ("0", "default", false),
    ] {
        assert_eq!(
            super::logs_no_bind_values(&settings(max, source)),
            quiet,
            "{max} {source}"
        );
    }
    let workspace = new()?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let sql = format!("ALTER ROLE {role} SET log_parameter_max_length = -1");
    workspace.admin.connect(NoTls)?.batch_execute(&sql)?;
    let open = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None);
    expect!(open, Err(RuntimeOpenError::ParameterLogging));
    Ok(())
}

/// The driver logs statements and bind values at debug level. The bind
/// values show as hidden, so no name, digest or text reaches the log.
pub fn driver_debug_logs_hold_no_bind_values(new: NewFixture<'_>) -> TestResult {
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
    let (_workspace, store) = workspace(new)?;
    run(async {
        let ctx = agent(&store, "logged-agent-5c1e").await?;
        let mut new = board("logged-board-5c1e")?;
        new.name = "logged-name-5c1e".into();
        store.create_board(&ctx, new).await?;
        Ok(())
    })?;
    let text = CAPTURE.0.lock().map_err(|e| e.to_string())?.clone();
    assert!(text.contains("executing statement"), "no statement");
    assert!(text.contains("<hidden>"), "no hidden value");
    assert!(!text.contains("5c1e"), "a bind value reached the log");
    Ok(())
}
