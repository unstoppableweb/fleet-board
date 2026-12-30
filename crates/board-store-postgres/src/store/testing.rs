//! The `PgStore` cases. The `it` binary runs them through these entry points
//! (feature `pg-tests`), so no public type implements `Store`.

use std::{
    any::Any,
    collections::BTreeMap,
    error::Error,
    future::Future,
    io::{self, Read as _, Write as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use board_core::{
    ActorRef, AgentKind, AgentName, BoardRef, BoardSlug, ConflictReason, EventBody, Fingerprint,
    IdempotencyKey, ItemKind, NewAgent, PageRequest, Seq, StatusName, StatusRef, StoreId,
    Timestamp, TokenDigest,
    input::{BoardPatch, NewBoard},
};
use board_store::{EventFilter, Idempotency, Store, StoreError, WriteCtx, conformance};
use postgres::{Config, NoTls};

use super::{CLOSE_TIMEOUT, FENCED, PgStore, READERS, Reconnect, Slot, check_in, pool};
use crate::{MigrateError, RuntimeOpenError};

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
        f.write_str(&self.schema)
    }
}

/// Makes a new [`Fixture`].
pub type NewFixture<'a> = &'a dyn Fn() -> Result<Fixture, Box<dyn Error>>;

pub use super::db::{Capture, Recording};

/// A store on `schema` with its own statement capture. The capture sees the
/// statements of this store only, also when another store uses the same schema.
///
/// # Errors
///
/// A redacted [`RuntimeOpenError`], as the store's own open.
pub fn capturing_store(
    runtime: &Config,
    schema: &str,
) -> Result<(Arc<dyn Store>, Arc<Capture>), RuntimeOpenError> {
    let mut store = PgStore::open(runtime, NoTls, schema, None)?;
    let capture = Arc::new(Capture::default());
    store.capture = Some(Arc::clone(&capture));
    Ok((Arc::new(store), capture))
}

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
    run(async move { Ok(case(Arc::new(store.with_conformance_page_budget())).await?) })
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

pub fn wiki_append_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::wiki_append_contract)
}

pub fn wiki_revision_keyed_replay_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::wiki_revision_keyed_replay_contract)
}

pub fn wiki_revision_byte_limits_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::wiki_revision_byte_limits_contract)
}

pub fn wiki_revision_expiry_contract(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    let store = Arc::new(store);
    let clock = Arc::clone(&store);
    run(async move {
        Ok(
            conformance::wiki_revision_expiry_contract(store, move |time| {
                clock.test_clock.store(time.0, Ordering::Relaxed);
            })
            .await?,
        )
    })
}

pub fn wiki_board_delete_expiry_contract(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    let store = Arc::new(store);
    let clock = Arc::clone(&store);
    run(async move {
        Ok(
            conformance::wiki_board_delete_expiry_contract(store, move |time| {
                clock.test_clock.store(time.0, Ordering::Relaxed);
            })
            .await?,
        )
    })
}

pub fn wiki_revision_rollback_contract(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let schema = workspace.schema.clone();
    let mut setup = workspace.migrator.connect(NoTls)?;
    setup.batch_execute(&format!(
        "CREATE TABLE {schema}.wiki_fault(enabled bool NOT NULL); \
         INSERT INTO {schema}.wiki_fault VALUES(false); \
         CREATE FUNCTION {schema}.wiki_event_fault() RETURNS trigger LANGUAGE plpgsql \
         SECURITY DEFINER SET search_path = '' AS \
         $$ BEGIN IF (SELECT enabled FROM {schema}.wiki_fault LIMIT 1) THEN \
         RAISE EXCEPTION 'fb-wiki-event-inject'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER wiki_event_fault BEFORE INSERT ON {schema}.events \
         FOR EACH ROW EXECUTE FUNCTION {schema}.wiki_event_fault()"
    ))?;
    // Keep the synchronous postgres::Client on a non-Tokio thread so neither
    // batch_execute nor its Drop runs inside the Tokio runtime.
    let (tx, rx) =
        std::sync::mpsc::channel::<(bool, std::sync::mpsc::Sender<Result<(), StoreError>>)>();
    let schema_bg = schema.clone();
    let helper = std::thread::spawn(move || {
        while let Ok((enable, reply)) = rx.recv() {
            let val = if enable { "true" } else { "false" };
            let res = setup
                .batch_execute(&format!(
                    "UPDATE {schema_bg}.wiki_fault SET enabled = {val}"
                ))
                .map_err(|e| StoreError::Internal(format!("fault toggle: {e}")));
            let _ = reply.send(res);
        }
        drop(setup);
    });
    let tx = Arc::new(Mutex::new(tx));
    let tx_in = Arc::clone(&tx);
    let store: Arc<dyn Store> = Arc::new(store);
    let outcome = run(async move {
        Ok(conformance::wiki_revision_rollback_contract(
            store,
            move |enable| {
                let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                tx_in
                    .lock()
                    .map_err(|e| StoreError::Internal(e.to_string()))?
                    .send((enable, reply_tx))
                    .map_err(|e| StoreError::Internal(e.to_string()))?;
                reply_rx
                    .recv()
                    .map_err(|e| StoreError::Internal(e.to_string()))?
            },
            |e| matches!(e, StoreError::Internal(msg) if msg.contains("P0001")),
        )
        .await?)
    });
    drop(tx);
    let _ = helper.join();
    outcome
}

fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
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
        client_session: None,
    })
}

fn board(slug: &str) -> Result<NewBoard, StoreError> {
    Ok(NewBoard {
        slug: BoardSlug::parse(slug)?,
        name: slug.into(),
        description: String::new(),
        instructions: board_core::Instructions::empty(),
        icon: None,
        color: None,
        task_statuses: None,
        project_statuses: None,
    })
}

pub fn slug_conflicts_digests_and_statuses(new: NewFixture<'_>) -> TestResult {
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
        store.delete_board(&ctx, first.board.id).await?;
        let removed = store.resolve_board(&slug).await;
        expect!(removed, Err(StoreError::NotFound { .. }));
        let missing = store.backup(std::path::Path::new("unused")).await;
        expect!(missing, Err(StoreError::Unsupported(_)));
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
        let identity = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
        let label = first
            .create_label(
                &ctx,
                created,
                board_core::NewLabel {
                    name: board_core::LabelName::parse("Isolated")?,
                    color: None,
                    description: None,
                    group: None,
                    applies_to: board_core::LabelAppliesTo::Any,
                },
            )
            .await?
            .value;
        first
            .watch_board(&ctx, created, board_core::BoardWatchLevel::All)
            .await?;
        first
            .set_settings(
                &admin(3),
                board_core::SettingsPatch {
                    inbox: board_core::InboxSettingsPatch {
                        notify_self: Some(true),
                        read_retention: None,
                    },
                    ..Default::default()
                },
            )
            .await?;
        let denied = second.list_members(created, PageRequest::first()).await;
        expect!(denied, Err(StoreError::NotFound { what: "board" }));
        let denied = second
            .resolve_label(created, &board_core::LabelRef::Id(label.id))
            .await;
        expect!(denied, Err(StoreError::NotFound { .. }));
        assert_eq!(
            second
                .list_board_watches(identity, PageRequest::first())
                .await?
                .items,
            Vec::new()
        );
        assert!(
            second
                .agents_sharing_a_board(identity, &[identity])
                .await?
                .is_empty()
        );
        assert_eq!(
            second.get_settings().await?.value,
            board_core::Settings::default()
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

pub fn idempotent_board_replay_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::idempotent_board_replay_contract)
}

pub fn hosted_board_scope_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::hosted_board_scope_contract)
}

pub fn hosted_refusal_returns_membership_query_error(new: NewFixture<'_>) -> TestResult {
    use board_store::write_scope::{self, Target};

    let (workspace, store) = workspace(new)?;
    let locker = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let observer = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let schema = &workspace.schema;
    let role = workspace.runtime.get_user().ok_or("no runtime role")?;
    run(async {
        let owner = agent(&store, "owner").await?;
        let outsider = agent(&store, "outsider").await?;
        let board = store_board(&store, &owner, "reserved").await?;
        let member = outsider.actor.id().ok_or("no agent ID")?;
        store.set_admin_grants_only(true);
        let refuse = |abort| {
            write_scope::run(
                member,
                "update_board",
                Target::Global,
                store.write(&outsider, abort, move |m, abort| -> super::Result<()> {
                    if abort {
                        let failed = m.c.row("SELECT 1/0", &[]);
                        expect!(failed, Err(StoreError::Internal(_)));
                    }
                    Err(StoreError::Conflict(ConflictReason::SlugReserved { board }))
                }),
            )
        };

        for abort in [false, true] {
            let refused = refuse(abort).await;
            expect!(
                refused,
                Err(StoreError::Conflict(ConflictReason::SlugTaken))
            );
        }

        as_admin(
            &locker,
            format!("BEGIN; LOCK TABLE {schema}.board_members IN ACCESS EXCLUSIVE MODE"),
        )
        .await?;
        let cancel_blocked_check = format!(
            "SELECT pg_cancel_backend(l.pid) FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
             WHERE a.usename = '{role}' AND NOT l.granted \
             AND l.relation = '{schema}.board_members'::regclass"
        );
        let (refused, canceled) = tokio::join!(
            refuse(false),
            tokio::time::timeout(Duration::from_secs(3), async {
                while !as_admin(&observer, cancel_blocked_check.clone()).await? {}
                Ok::<_, Box<dyn Error>>(())
            }),
        );
        as_admin(&locker, "ROLLBACK".into()).await?;
        canceled??;
        expect!(refused, Err(StoreError::Unavailable(text)) if text == super::CANCELED);
        Ok(())
    })
}

/// The rows of `event_scope_boards`, for each event that has any.
fn event_scope_rows(
    migrator: &Config,
    schema: &str,
) -> Result<BTreeMap<i64, Vec<String>>, Box<dyn Error>> {
    let mut client = migrator.connect(NoTls)?;
    let rows = client.query(
        &format!("SELECT seq, board_id FROM {schema}.event_scope_boards ORDER BY seq, board_id"),
        &[],
    )?;
    let mut found = BTreeMap::<i64, Vec<String>>::new();
    for row in &rows {
        found
            .entry(row.try_get(0)?)
            .or_default()
            .push(row.try_get(1)?);
    }
    Ok(found)
}

/// Rows that `Event::board_scope` names. An empty scope has none.
fn expected_event_scope_rows(
    events: &[Arc<board_core::Event>],
) -> Result<BTreeMap<i64, Vec<String>>, Box<dyn Error>> {
    let mut expected = BTreeMap::new();
    for event in events {
        let mut boards: Vec<String> = event
            .board_scope()
            .iter()
            .map(ToString::to_string)
            .collect();
        boards.sort();
        boards.dedup();
        if !boards.is_empty() {
            expected.insert(i64::try_from(event.seq.0)?, boards);
        }
    }
    Ok(expected)
}

/// Each event of the shared scenario has the index rows of its scope. A
/// workspace at version 9 gets the same rows from the migration.
pub fn event_scope_index_contract(new: NewFixture<'_>) -> TestResult {
    let fixture = new()?;
    let schema = fixture.schema.as_str();
    let store: Arc<dyn Store> = Arc::new(PgStore::open(&fixture.runtime, NoTls, schema, None)?);
    let events = run(async move { Ok(conformance::event_scope_scenario(store).await?) })?;
    let expected = expected_event_scope_rows(&events)?;
    assert!(events.iter().any(|event| event.board_scope().is_empty()));
    assert!(events.iter().any(|event| event.board_scope().len() > 2));
    assert_eq!(event_scope_rows(&fixture.migrator, schema)?, expected);

    let role = fixture.runtime.get_user().ok_or("no runtime role")?;
    let mut migrator = fixture.migrator.connect(NoTls)?;
    migrator.batch_execute(&format!(
        "DROP TRIGGER items_milestone_guard_insert ON {schema}.items; \
         DROP TRIGGER items_milestone_guard_update ON {schema}.items; \
         DROP TRIGGER project_milestones_project_insert ON {schema}.project_milestones; \
         DROP TRIGGER project_milestones_project_update ON {schema}.project_milestones; \
         DROP FUNCTION {schema}.guard_milestone(); \
         DROP INDEX {schema}.items_milestone; \
         DROP INDEX {schema}.items_project_milestone_status; \
         ALTER TABLE {schema}.items DROP COLUMN milestone_id; \
         DROP TABLE {schema}.project_milestones; \
         DROP INDEX {schema}.items_title_trgm; \
         ALTER TABLE {schema}.items DROP COLUMN title_fold; \
         DROP TABLE {schema}.event_scope_boards; \
         DROP TABLE {schema}.agent_board_order; \
         UPDATE {schema}.items SET card=(card::jsonb-'owner_assigned_at')::text, \
             data=(data::jsonb-'owner_assigned_at')::text; \
         ALTER TABLE {schema}.items DROP COLUMN owner_assigned_at; \
         UPDATE {schema}.meta SET value = '9' WHERE key = 'postgres_schema'; \
         UPDATE {schema}.meta SET value = '48' WHERE key = 'sqlite_schema'"
    ))?;
    let refused = PgStore::open(&fixture.runtime, NoTls, schema, None).err();
    assert_eq!(refused, Some(RuntimeOpenError::Older { found: 9 }));
    let outcome = crate::migrate::migrate(&fixture.migrator, NoTls, schema)?;
    assert_eq!(outcome.from_version, 9);
    migrator.batch_execute(&crate::runtime_grants_sql(schema, role)?)?;
    assert_eq!(event_scope_rows(&fixture.migrator, schema)?, expected);
    drop(PgStore::open(&fixture.runtime, NoTls, schema, None)?);
    Ok(())
}

pub fn hosted_inbox_board_filter_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::hosted_inbox_board_filter_contract)
}

pub fn hosted_inbox_scope_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::hosted_inbox_scope_contract)
}

pub fn rolled_back_board_deletion_preserves_grants_and_private_cursors(
    new: NewFixture<'_>,
) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    run(async {
        conformance::rolled_back_board_deletion_preserves_grants_and_private_cursors(
            &store,
            || {
                store.fail_next_commit_as_rollback();
            },
        )
        .await?;
        Ok(())
    })
}

/// The write clock decides whether a recipient is expired: a recipient whose
/// `expires_at` is the write time is refused, one tick before it is not.
/// The shared contract runs against the wall clock; this pins the store's
/// clock to the two sides of the boundary.
pub fn send_message_refuses_expired_recipient_atomically(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    run(async move {
        let mut sender = agent(&store, "exp-send").await?;
        let sender_id = sender.actor.id().ok_or("no sender id")?;
        let active = agent(&store, "exp-active").await?;
        let active_id = active.actor.id().ok_or("no active id")?;
        let expiring = register_queued_delegate(
            &store,
            sender_id,
            "exp-delegate",
            TokenDigest::new([77; 32]),
            Timestamp(1),
        )
        .await?;
        let expiry = expiring.expires_at.ok_or("delegate must have expires_at")?;
        let both = |subject: &str| -> Result<board_store::SendMessage, Box<dyn Error>> {
            Ok(board_store::SendMessage {
                recipients: vec![active_id, expiring.id],
                subject: Some(board_core::MessageSubject::parse(subject)?),
                body: board_core::MessageBody::parse("body")?,
                reference: None,
                urgent: false,
            })
        };

        // One tick before the expiry both recipients are active.
        let before_expiry = Timestamp(expiry.0 - 1);
        store.test_clock.store(before_expiry.0, Ordering::Relaxed);
        sender.now = before_expiry;
        store.send_message(&sender, both("Before expiry")?).await?;
        assert_eq!(store.unread_count(active_id).await?, 1);
        assert_eq!(store.unread_count(expiring.id).await?, 1);
        let active_head = store.inbox_head(active_id).await?;
        let expiring_head = store.inbox_head(expiring.id).await?;

        // At the expiry the write time equals `expires_at`: the recipient is
        // expired though its stored state is still `active`.
        store.test_clock.store(expiry.0, Ordering::Relaxed);
        sender.now = expiry;
        let refused = store.send_message(&sender, both("At expiry")?).await;
        assert!(
            matches!(refused, Err(StoreError::Invalid(_))),
            "expected Invalid for expired recipient, got {refused:?}"
        );
        assert_eq!(store.unread_count(active_id).await?, 1);
        assert_eq!(store.unread_count(expiring.id).await?, 1);
        assert_eq!(store.inbox_head(active_id).await?, active_head);
        assert_eq!(store.inbox_head(expiring.id).await?, expiring_head);
        assert_eq!(
            store
                .list_inbox(
                    active_id,
                    board_store::InboxFilter::default(),
                    PageRequest::first(),
                )
                .await?
                .items
                .len(),
            1
        );

        // A send to the active recipient alone still goes through.
        let only = board_store::SendMessage {
            recipients: vec![active_id],
            subject: Some(board_core::MessageSubject::parse("Active only")?),
            body: board_core::MessageBody::parse("ok")?,
            reference: None,
            urgent: false,
        };
        store.send_message(&sender, only).await?;
        assert_eq!(store.unread_count(active_id).await?, 2);
        assert_eq!(store.unread_count(expiring.id).await?, 1);
        store.test_clock.store(i64::MIN, Ordering::Relaxed);
        Ok(())
    })
}

pub fn token_rotation_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::token_rotation_contract)
}

pub fn delivery_lanes_always_immediate_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_always_immediate_contract)
}

pub fn delivery_lanes_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_contract)
}

pub fn delivery_lanes_failure_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_failure_contract)
}

pub fn delivery_lanes_order_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_order_contract)
}

pub fn delivery_lanes_quiet_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_quiet_contract)
}

pub fn delivery_lanes_race_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::delivery_lanes_race_contract)
}

pub fn mentions_notice_routing_and_hourly_cap_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(
        new,
        conformance::mentions_notice_routing_and_hourly_cap_contract,
    )
}

pub fn sole_admin_departure_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::sole_admin_departure_contract)
}

pub fn concurrent_event_order_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::concurrent_event_order_contract)
}

pub fn hosted_event_scan_continuation_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::hosted_event_scan_continuation_contract)
}

/// Two handles on one workspace stand for two processes. A test trigger
/// stops each writer at its board's first event, before its commit, on its
/// own advisory lock (4242 for `race-one`, 4243 for `race-two`). Writer 2
/// first waits on the store's write lock, a row lock writer 1 holds. A
/// reader checks at each commit point: no event, then writer 1's board only,
/// then both, with one event per number from the head before.
pub fn two_writers_keep_one_event_order(new: NewFixture<'_>) -> TestResult {
    let (workspace, first) = workspace(new)?;
    let second = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    let admin = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    workspace.migrator.connect(NoTls)?.batch_execute(&format!(
        "CREATE FUNCTION {s}.pause() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF NEW.data LIKE '%race-%' THEN PERFORM pg_catalog.pg_advisory_xact_lock( \
         CASE WHEN NEW.data LIKE '%race-two%' THEN 4243 ELSE 4242 END); END IF; \
         RETURN NEW; END $$; \
         CREATE TRIGGER pause AFTER INSERT ON {s}.events FOR EACH ROW EXECUTE FUNCTION {s}.pause()",
        s = workspace.schema
    ))?;
    let role = format!("{}_rt", workspace.schema);
    // Whether a runtime session waits on this kind of lock.
    let waits = |kind: &str| {
        format!(
            "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
             WHERE a.usename = '{role}' AND NOT l.granted AND {kind})"
        )
    };
    let (first, second) = (Arc::new(first), Arc::new(second));
    let filter = EventFilter::default();
    run(async {
        let ctx = agent(first.as_ref(), "writer").await?;
        let start = first.head().await?;
        assert_eq!(second.head().await?, start);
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
        let until = |sql: String| {
            let admin = Arc::clone(&admin);
            async move {
                for _ in 0..50 {
                    if as_admin(&admin, sql.clone()).await? {
                        return Ok::<_, Box<dyn Error>>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Err(format!("never waited: {sql}").into())
            }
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
        let one = write(&first, "race-one");
        until(waits("l.locktype = 'advisory' AND l.objid = 4242")).await?;
        let two = write(&second, "race-two");
        until(waits("l.locktype = 'transactionid'")).await?;
        assert_eq!(
            seen().await?,
            (Vec::new(), Vec::new()),
            "an event showed before its commit"
        );
        as_admin(&admin, "SELECT pg_advisory_unlock(4242)".into()).await?;
        let one = one.await??.value.board.id;
        until(waits("l.locktype = 'advisory' AND l.objid = 4243")).await?;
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

/// An administrator session that holds the workspace write lock row, and
/// a second session that observes the runtime role waiting on it.
struct WorkspaceWriteBlocker {
    locker: Arc<Mutex<postgres::Client>>,
    observer: Arc<Mutex<postgres::Client>>,
    lock: String,
    waiting: String,
}

impl WorkspaceWriteBlocker {
    fn new(workspace: &Fixture) -> Result<Self, Box<dyn Error>> {
        let mut locker = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
        let blocker: i32 = locker
            .query_one("SELECT pg_backend_pid()", &[])
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        let role = workspace.runtime.get_user().ok_or("no runtime user")?;
        Ok(Self {
            locker: Arc::new(Mutex::new(locker)),
            observer: Arc::new(Mutex::new(
                workspace.admin.connect(NoTls).map_err(MigrateError::from)?,
            )),
            waiting: format!(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename='{role}' \
                 AND {blocker}=ANY(pg_blocking_pids(pid)))"
            ),
            lock: format!(
                "BEGIN; SELECT true FROM {}.settings WHERE key='{}' FOR UPDATE",
                workspace.schema,
                super::db::WRITE_LOCK,
            ),
        })
    }

    /// Runs a fixture action once the writer waits for the workspace lock.
    async fn hold_while<T>(
        &self,
        write: impl Future<Output = T>,
        while_blocked: impl Future<Output = TestResult>,
    ) -> Result<T, Box<dyn Error>> {
        assert!(as_admin(&self.locker, self.lock.clone()).await?);
        let (written, unlocked) = tokio::join!(write, async {
            let observed = tokio::time::timeout(Duration::from_secs(3), async {
                while !as_admin(&self.observer, self.waiting.clone()).await? {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                while_blocked.await
            })
            .await;
            let unlocked = as_admin(&self.locker, "ROLLBACK".into()).await;
            observed??;
            unlocked
        });
        unlocked?;
        Ok(written)
    }

    async fn hold_through_expiry<T>(
        &self,
        store: &PgStore,
        expiry: Timestamp,
        write: impl Future<Output = T>,
    ) -> Result<T, Box<dyn Error>> {
        self.hold_while(write, async {
            store.test_clock.store(expiry.0, Ordering::Relaxed);
            Ok(())
        })
        .await
    }
}

const CLOCK_START: Timestamp = Timestamp(10_000);

async fn register_queued_delegate(
    store: &PgStore,
    parent: board_core::AgentId,
    name: &str,
    digest: TokenDigest,
    at: Timestamp,
) -> Result<board_core::Agent, Box<dyn Error>> {
    Ok(store
        .register_agent(
            &admin(at.0),
            NewAgent {
                name: AgentName::parse(name)?,
                parent: Some(board_core::AgentLookup::Id(parent)),
                ttl_secs: Some(60),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            digest,
        )
        .await?
        .value)
}

async fn register_clocked_delegate(
    store: &PgStore,
    parent: board_core::AgentId,
    digest: TokenDigest,
) -> Result<board_core::Agent, Box<dyn Error>> {
    store.test_clock.store(CLOCK_START.0, Ordering::Relaxed);
    register_queued_delegate(store, parent, "queued-delegate", digest, CLOCK_START).await
}

/// A queued delegate write checks credential expiry under the workspace lock.
pub fn queued_delegate_write_checks_expiry(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        let parent = agent(&store, "expiry-parent").await?;
        let parent_id = parent.actor.id().ok_or(StoreError::Unauthorized)?;
        let at = Timestamp(Timestamp::now().0 + 60_000);
        store.test_clock.store(at.0, Ordering::Relaxed);
        let digest = TokenDigest::new([81; 32]);
        let delegate =
            register_queued_delegate(&store, parent_id, "queued-delegate", digest, at).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        let before = store.head().await?;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&delegate).into(),
                token_digest: digest,
            },
            ..admin(at.0)
        };
        let patch = board_core::AgentPatch {
            display_name: Some(Some("Queued profile".into())),
            ..Default::default()
        };
        let simulated_expiry = WriteCtx {
            now: expiry,
            ..ctx.clone()
        };
        let future_write = store
            .update_agent(&simulated_expiry, delegate.id, patch.clone())
            .await;
        expect!(future_write, Err(StoreError::Unauthorized));
        let written = blocker
            .hold_while(
                store.update_agent(&ctx, delegate.id, patch.clone()),
                async {
                    assert!(as_admin(&blocker.observer, format!(
                    "SELECT EXTRACT(EPOCH FROM pg_catalog.clock_timestamp()) * 1000 < {}",
                    expiry.0
                )).await?, "the database clock still precedes expiry");
                    store.test_clock.store(expiry.0, Ordering::Relaxed);
                    Ok(())
                },
            )
            .await?;
        expect!(written, Err(StoreError::Unauthorized));
        assert_eq!(store.head().await?, before);
        let current = store
            .get_agent(&board_core::AgentLookup::Id(delegate.id))
            .await?;
        assert_eq!(current, delegate);

        store.test_clock.store(i64::MIN, Ordering::Relaxed);
        let at = Timestamp::now();
        let digest = TokenDigest::new([89; 32]);
        let delegate =
            register_queued_delegate(&store, parent_id, "queued-wall-clock", digest, at).await?;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&delegate).into(),
                token_digest: digest,
            },
            ..admin(at.0)
        };
        let before = store.head().await?;
        let written = blocker
            .hold_while(store.update_agent(&ctx, delegate.id, patch), async {
                // The expiry falls after the writer reaches the lock.
                let expiry = Timestamp(Timestamp::now().0 + 30);
                as_admin(
                    &blocker.observer,
                    format!(
                        "UPDATE {}.agents SET expires_at = {at}, data = \
                     jsonb_set(data::jsonb, '{{expires_at}}', to_jsonb({at}::bigint))::text \
                     WHERE id = '{}'",
                        workspace.schema,
                        delegate.id,
                        at = expiry.0
                    ),
                )
                .await?;
                while Timestamp::now() < expiry {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(())
            })
            .await?;
        assert!(
            matches!(written, Err(StoreError::Unauthorized)),
            "the daemon clock rejects the queued write"
        );
        assert_eq!(store.head().await?, before);
        Ok(())
    })
}

/// Admin eligibility uses the time under the workspace lock.
pub fn queued_demotion_checks_backup_admin_expiry(new: NewFixture<'_>) -> TestResult {
    use board_core::{AgentLookup, BoardRole};

    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        let mut owner = agent(&store, "last-admin-owner").await?;
        let board = store_board(&store, &owner, "queued-demotion").await?;
        let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
        let delegate =
            register_clocked_delegate(&store, owner_id, TokenDigest::new([82; 32])).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        owner.now = CLOCK_START;
        store
            .add_member(
                &owner,
                board,
                AgentLookup::Id(delegate.id),
                Some(BoardRole::Admin),
            )
            .await?;
        let before = store.list_members(board, PageRequest::first()).await?;
        let demoted = blocker
            .hold_through_expiry(
                &store,
                expiry,
                store.set_member_role(&owner, board, AgentLookup::Id(owner_id), BoardRole::Member),
            )
            .await?;
        expect!(demoted, Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied })) if *denied == board);
        let after = store.list_members(board, PageRequest::first()).await?;
        assert_eq!(after, before);
        Ok(())
    })
}

/// A queued member add and a queued delegate registration check the target
/// and the parent at the time under the workspace lock.
pub fn queued_add_and_registration_check_expiry(new: NewFixture<'_>) -> TestResult {
    use board_core::{AgentLookup, BoardRole};

    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        let mut owner = agent(&store, "eligibility-owner").await?;
        let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
        let board = store_board(&store, &owner, "queued-add").await?;
        let delegate =
            register_clocked_delegate(&store, owner_id, TokenDigest::new([84; 32])).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        owner.now = CLOCK_START;
        let local = admin(CLOCK_START.0);
        let child = NewAgent {
            name: AgentName::parse("queued-child")?,
            parent: Some(AgentLookup::Id(delegate.id)),
            ttl_secs: Some(60),
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            delivery_channels: Vec::new(),
        };
        let before = store.head().await?;
        let (added, registered) = blocker
            .hold_through_expiry(&store, expiry, async {
                tokio::join!(
                    store.add_member(
                        &owner,
                        board,
                        AgentLookup::Id(delegate.id),
                        Some(BoardRole::Member),
                    ),
                    store.register_agent(&local, child, TokenDigest::new([85; 32])),
                )
            })
            .await?;
        expect!(added, Err(StoreError::Invalid(_)));
        expect!(registered, Err(StoreError::Invalid(_)));
        assert_eq!(store.head().await?, before);
        Ok(())
    })
}

/// A queued removal of a sole admin that expires during the lock wait keeps
/// the admin role, and the sweep hands the role to an active member.
pub fn queued_removal_keeps_expired_sole_admin(new: NewFixture<'_>) -> TestResult {
    use board_core::{AgentLookup, BoardRole};

    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        let parent = agent(&store, "sole-parent").await?;
        let parent_id = parent.actor.id().ok_or(StoreError::Unauthorized)?;
        let member = agent(&store, "sole-admin-member").await?;
        let member_id = member.actor.id().ok_or(StoreError::Unauthorized)?;
        let digest = TokenDigest::new([83; 32]);
        let delegate = register_clocked_delegate(&store, parent_id, digest).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        let delegate_ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&delegate).into(),
                token_digest: digest,
            },
            now: CLOCK_START,
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let board = store_board(&store, &delegate_ctx, "queued-sole-admin").await?;
        store.join_board(&member, board).await?;
        let before = store.list_members(board, PageRequest::first()).await?;
        let local = admin(CLOCK_START.0);
        let removed = blocker
            .hold_through_expiry(
                &store,
                expiry,
                store.remove_member(&local, board, AgentLookup::Id(delegate.id), false),
            )
            .await?;
        expect!(removed, Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied })) if *denied == board);
        assert_eq!(
            store.list_members(board, PageRequest::first()).await?,
            before
        );
        let swept = store.expire_agents(&admin(expiry.0), 10).await?;
        assert!(swept.value.contains(&delegate.id));
        let roles = store
            .list_members(board, PageRequest::first())
            .await?
            .items
            .iter()
            .map(|row| (row.agent.id, row.role))
            .collect::<Vec<_>>();
        assert_eq!(roles, vec![(member_id, BoardRole::Admin)]);
        Ok(())
    })
}

/// Runs `sql` as the server administrator, off the runtime threads: true
/// when a returned row starts with `t`.
async fn as_admin(
    admin: &Arc<Mutex<postgres::Client>>,
    sql: String,
) -> Result<bool, Box<dyn Error>> {
    let admin = Arc::clone(admin);
    let rows = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut admin = admin.lock().map_err(|e| e.to_string())?;
        admin
            .simple_query(&sql)
            .map_err(|e| format!("admin statement ({:?})", e.code()))
    })
    .await??;
    Ok(rows.iter().any(
        |row| matches!(row, postgres::SimpleQueryMessage::Row(row) if row.get(0) == Some("t")),
    ))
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

pub fn writer_recovers_after_plan_invalidation_and_reconnect(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let mut admin = workspace.admin.connect(NoTls)?;
    let schema = &workspace.schema;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ctx = runtime.block_on(agent(&store, "cache-owner"))?;
    let writer: i32 = admin
        .query_one(
            "SELECT pid FROM pg_stat_activity WHERE usename = $1 ORDER BY backend_start LIMIT 1",
            &[&format!("{schema}_rt")],
        )?
        .try_get(0)?;
    let create = || async { store.create_board(&ctx, board("after-alter")?).await };
    let alter =
        |ty: &str| format!("ALTER TABLE {schema}.meta ALTER COLUMN value TYPE {ty} COLLATE \"C\"");
    admin.batch_execute(&alter("varchar"))?;
    let failed = runtime.block_on(create());
    expect!(failed, Err(StoreError::Internal(text)) if text.contains("0A000"));
    runtime.block_on(create())?;
    admin.batch_execute(&alter("text"))?;
    let terminated: bool = admin
        .query_one("SELECT pg_terminate_backend($1, 3000)", &[&writer])?
        .try_get(0)?;
    assert!(terminated, "the original writer must be connected");
    runtime.block_on(until_ok(2, || async {
        store.create_board(&ctx, board("after-reconnect")?).await
    }))?;
    runtime.block_on(store.close())?;
    Ok(())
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
    })?;
    // A schema-version change or a corrupt schema on reconnect returns
    // SchemaMismatch.
    let current = crate::migrate::CURRENT_VERSION;
    for value in [(current + 1).to_string(), format!("0{current}")] {
        let (ws2, store2) = self::workspace(new)?;
        let admin2 = Arc::new(Mutex::new(ws2.admin.connect(NoTls)?));
        let mut mig2 = ws2.migrator.connect(NoTls)?;
        let role2 = format!("{}_rt", ws2.schema);
        let ctx2 = run(async { agent(&store2, "ver-check").await })?;
        mig2.batch_execute(&format!(
            "UPDATE {}.meta SET value = '{value}' WHERE key = 'postgres_schema'",
            ws2.schema
        ))?;
        run(async {
            as_admin(
                &admin2,
                format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                     WHERE usename = '{role2}'"
                ),
            )
            .await?;
            let write = until_ok(2, || async {
                store2.create_board(&ctx2, board("bumped")?).await
            })
            .await;
            expect!(write, Err(StoreError::SchemaMismatch(_)));
            let read = until_ok(7, || async {
                let result = store2.head().await;
                if matches!(result, Err(StoreError::Unavailable(_))) {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                result
            })
            .await;
            expect!(read, Err(StoreError::SchemaMismatch(_)));
            Ok(())
        })?;
    }
    Ok(())
}

/// Both event readers refuse a membership predicate until PostgreSQL can apply it.
pub fn member_event_filter_fails_closed(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    let start = board_core::Cursor::start(store.store_id());
    let filter = EventFilter {
        member: Some(board_core::AgentId::new()),
        ..EventFilter::default()
    };
    run(async {
        let plain = store.events_after(&start, &filter, 10).await;
        expect!(
            plain,
            Err(StoreError::Unsupported("member-scoped event reads"))
        );
        let budgeted = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(
            budgeted,
            Err(StoreError::Unsupported("member-scoped event reads"))
        );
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
    // A session that cannot pass its checks in time ends at its deadline.
    let mut short = workspace.runtime.clone();
    short.connect_timeout(std::time::Duration::from_millis(300));
    admin
        .lock()
        .map_err(|e| e.to_string())?
        .batch_execute(&lock("meta"))?;
    let begun = std::time::Instant::now();
    assert!(PgStore::open(&short, NoTls, &workspace.schema, None).is_err());
    assert!(begun.elapsed() < std::time::Duration::from_secs(2));
    admin
        .lock()
        .map_err(|e| e.to_string())?
        .batch_execute("ROLLBACK")?;
    run(async {
        for (table, warm) in [("meta", false), ("meta", true), ("events", true)] {
            // A cold `meta` stops the reconnect (every reader slot is empty); a
            // warm one the `store_id` check of a live reader, and `events` its
            // statement. A live reader is warmed first (a reconnect can still run).
            if warm {
                for _ in 0..30 {
                    if store.head().await.is_ok() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                store.head().await?;
            }
            as_admin(&admin, lock(table)).await?;
            let begun = std::time::Instant::now();
            let spent = store.events_after_budgeted(&start, &filter, 10).await;
            let waited = begun.elapsed();
            // The stopped work ends near the deadline, while the lock is still
            // held, and gives both permits back.
            let back = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                store.hold_query_permits(),
            );
            let back = back.await.is_ok();
            as_admin(&admin, "ROLLBACK".into()).await?;
            expect!(spent, Err(StoreError::QueryBudget(_)));
            assert!(
                waited < std::time::Duration::from_secs(2),
                "{table} (warm {warm}): waited {waited:?}"
            );
            assert!(back, "{table} (warm {warm}): the permits did not come back");
        }
        let reader = agent(&store, "favorites-reader").await?;
        let _held = store.hold_query_permits().await?;
        let busy = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(busy, Err(StoreError::QueryBusy(_)));
        let favorites = store.list_favorites(&reader.actor, true, None, None).await;
        expect!(favorites, Err(StoreError::QueryBusy(_)));
        let milestones = store
            .list_project_milestones(board_core::ProjectId::new(), None)
            .await;
        expect!(milestones, Err(StoreError::QueryBusy(_)));
        let recipient = board_core::AgentId::new();
        let query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
            waiting_on: Some(recipient),
            title: Some(board_core::TitleQuery::parse("ready")?),
            ..board_store::ItemSearch::default()
        });
        let local = store.find_items(query.clone(), PageRequest::first()).await;
        let hosted = store
            .find_items_for_member(query, PageRequest::first(), recipient)
            .await;
        store.head().await?;
        assert!(
            matches!(local, Err(StoreError::QueryBusy(_)))
                && matches!(hosted, Err(StoreError::QueryBusy(_))),
            "both recipient searches must take a query permit"
        );
        Ok(())
    })?;
    // A poll whose worker cannot start before its deadline (the one blocking
    // thread is busy) is `QueryBusy`, and its permits come back.
    let mut one_thread = tokio::runtime::Builder::new_multi_thread();
    one_thread.max_blocking_threads(1).enable_all();
    one_thread.build()?.block_on(async {
        let sleep = || std::thread::sleep(std::time::Duration::from_millis(800));
        let busy_thread = tokio::task::spawn_blocking(sleep);
        let queued = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(queued, Err(StoreError::QueryBusy(_)));
        busy_thread.await?;
        store.events_after_budgeted(&start, &filter, 10).await?;
        Ok(())
    })
}

async fn wait_for_lock(observer: &Arc<Mutex<postgres::Client>>, waiting: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !as_admin(observer, waiting.to_owned()).await? {}
        Ok(())
    })
    .await?
}

pub fn first_read_waits_for_the_workspace_lock(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    assert!(run(as_admin(&blocker.locker, blocker.lock.clone()))?);
    let store = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    run(async {
        let mut read = Box::pin(store.head());
        tokio::select! {
            result = wait_for_lock(&blocker.observer, &blocker.waiting) => result?,
            _ = &mut read => panic!("the first read must wait for the workspace lock"),
        }
        as_admin(&blocker.locker, "COMMIT".into()).await?;
        let head = tokio::time::timeout(Duration::from_secs(3), read).await??;
        assert_eq!(head, board_core::Cursor::start(store.store_id()));
        Ok(())
    })
}

pub fn recovery_reads_events_after_commit(new: NewFixture<'_>) -> TestResult {
    recovery_waits_for_writer(new, true)
}

pub fn recovery_readers_share_the_barrier_result(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    let role = workspace.runtime.get_user().ok_or("runtime role")?;
    let two_waiters = format!(
        "SELECT count(*) > 1 FROM pg_stat_activity WHERE usename='{role}' AND wait_event_type='Lock'"
    );
    run(async {
        assert!(as_admin(&blocker.locker, blocker.lock.clone()).await?);
        let observe = async {
            wait_for_lock(&blocker.observer, &blocker.waiting).await?;
            let two = tokio::time::timeout(
                Duration::from_millis(500),
                wait_for_lock(&blocker.observer, &two_waiters),
            )
            .await;
            assert!(two.is_err(), "one reader takes the shared lock");
            Ok::<_, Box<dyn Error>>(())
        };
        let (first, second, observed) = tokio::join!(store.head(), store.head(), observe);
        observed?;
        assert!(matches!((&first, &second), (Err(_), Err(_))) && first == second);
        as_admin(&blocker.locker, "ROLLBACK".into()).await?;
        let all = u32::try_from(READERS)?;
        let permits = store.permits.acquire_many(all).await?;
        let cached = tokio::time::timeout(Duration::from_millis(100), store.head()).await?;
        assert!(matches!(cached, Err(ref error) if first.as_ref().err() == Some(error)));
        drop(permits);
        tokio::time::sleep(Duration::from_millis(300)).await;
        store.head().await?;
        Ok(())
    })
}

pub fn recovery_reuses_readers_after_rollback(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        assert!(as_admin(&blocker.locker, blocker.lock.clone()).await?);
        let start = board_core::Cursor::start(store.store_id());
        let result = store
            .events_after_budgeted(&start, &EventFilter::default(), 1)
            .await;
        assert!(matches!(result, Err(StoreError::QueryBudget(_))));
        let all = u32::try_from(READERS)?;
        let _permits =
            tokio::time::timeout(Duration::from_secs(3), store.permits.acquire_many(all)).await??;
        assert!(
            pool(&store.readers)?
                .slots
                .iter()
                .all(|slot| matches!(slot, Slot::Live(_))),
            "all reader sessions can serve another transaction"
        );
        as_admin(&blocker.locker, "ROLLBACK".into()).await?;
        Ok(())
    })
}

pub fn commit_deadline_requests_replay(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let proxy = Proxy::start(&workspace, IpAddr::V4(Ipv4Addr::LOCALHOST))?;
    let config = proxy.config(&workspace, "127.0.0.1", Duration::from_secs(5));
    let store = Arc::new(PgStore::open(&config, NoTls, &workspace.schema, None)?);
    let guard = store.test_fence().arm_post_probe();
    run(async {
        let mut feed = store.feed();
        let writer = Arc::clone(&store);
        let write = tokio::spawn(async move { register_typed(&*writer, "writer").await });
        guard.signal.recv_timeout(Duration::from_secs(5))?;
        let release = Release(&proxy, 0);
        proxy.hold(0, true)?;
        guard.gate.send(())?;
        let result = tokio::time::timeout(Duration::from_secs(35), write).await;
        drop(release);
        assert!(matches!(
            result,
            Ok(Ok(Err(StoreError::WriteOutcomeUnknown)))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), feed.recv()).await,
            Ok(Err(board_store::FeedError::Lagged(0)))
        ));
        Ok(())
    })
}

pub fn commit_reply_deadline_keeps_one_write(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let armed = Arc::new(AtomicBool::new(false));
    let proxy = Proxy::listen(
        &workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::CommitReply(Arc::clone(&armed), CommitReply::Withhold),
    )?;
    let mut config = proxy.config(&workspace, "127.0.0.1", Duration::from_secs(5));
    config.ssl_mode(postgres::config::SslMode::Disable);
    let mut store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    let capture = Arc::new(Capture::default());
    store.capture = Some(Arc::clone(&capture));
    let (owner, board, start) = run(async {
        let owner = agent(&store, "owner").await?;
        let board = store_board(&store, &owner, "items").await?;
        Ok((owner, board, store.head().await?))
    })?;
    let item: board_core::input::NewItem = serde_json::from_value(serde_json::json!({
        "board": board, "kind": "task", "title": "Task", "creator_level": "none"
    }))?;
    let key = IdempotencyKey::parse("item-create")?;
    let fingerprint = Fingerprint::from_bytes([1; 32]);
    let method = "item.create";
    let ctx = WriteCtx {
        idempotency: Some(Idempotency {
            key: key.clone(),
            method: method.into(),
            fingerprint: fingerprint.clone(),
        }),
        ..owner.clone()
    };
    let mut db = workspace.admin.connect(NoTls)?;
    let schema = &workspace.schema;
    let sql = format!(
        "SELECT (SELECT count(*) FROM {schema}.events WHERE seq > $1), \
         count(*), min(id) FROM {schema}.items"
    );
    let seq = i64::try_from(start.seq.0)?;
    let mut stored_item = |phase| -> Result<String, Box<dyn Error>> {
        let row = db.query_one(&sql, &[&seq])?;
        assert_eq!(row.try_get::<_, i64>(0)?, 1, "{phase}: stored events");
        assert_eq!(row.try_get::<_, i64>(1)?, 1, "{phase}: stored items");
        Ok(row.try_get(2)?)
    };
    let mut feed = store.feed();
    let connections = proxy.accepted.load(Ordering::SeqCst);
    armed.store(true, Ordering::SeqCst);
    let statements = capture.start("FOR UPDATE");
    let begun = Instant::now();
    let result = run(async {
        Ok(tokio::time::timeout(
            Duration::from_secs(120),
            store.create_item(&ctx, item.clone(), None),
        )
        .await?)
    })?;
    assert!(
        !armed.load(Ordering::SeqCst),
        "proxy received COMMIT success"
    );
    assert!(begun.elapsed() >= Duration::from_secs(30));
    let attempts = statements
        .take()?
        .iter()
        .filter(|sql| sql.contains(super::db::WRITE_LOCK))
        .count();
    assert_eq!(attempts, 1, "write transaction attempts");
    let id = stored_item("deadline")?;
    assert!(
        matches!(result, Err(StoreError::WriteOutcomeUnknown)),
        "expected unknown write outcome, got success: {}",
        result.is_ok()
    );
    run(async {
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), feed.recv()).await,
            Ok(Err(board_store::FeedError::Lagged(0)))
        ));
        store.write(&owner, (), |_, ()| Ok(())).await?;
        Ok(())
    })?;
    assert_eq!(proxy.accepted.load(Ordering::SeqCst), connections + 1);
    assert!(stored_item("reconnect")? == id, "same item after reconnect");
    let replay = run(async {
        let actor = owner.actor.id().ok_or("no agent")?;
        let stored = store
            .lookup_idempotency(actor, &key, method, &fingerprint, ctx.now)
            .await?
            .ok_or("expected stored result")?;
        let replay = store.create_item(&ctx, item, None).await?;
        assert_eq!((replay.replayed, replay.events.len()), (true, 0));
        assert!(
            replay.cursor == stored.cursor && serde_json::to_value(&replay.value)? == stored.value,
            "replay returns the stored result"
        );
        assert_eq!(feed.drain_ready(1), board_store::DrainStatus::Idle);
        Ok(replay)
    })?;
    assert!(
        replay.value.item.id.to_string() == id,
        "replay returns stored item"
    );
    assert!(stored_item("resend")? == id, "same item after resend");
    Ok(())
}

pub fn recovery_reads_no_events_after_rollback(new: NewFixture<'_>) -> TestResult {
    recovery_waits_for_writer(new, false)
}

pub fn fatal_commit_conflict_has_no_retry_hint(new: NewFixture<'_>) -> TestResult {
    for reply in [
        b"SFATAL\0VFATAL\0C40001\0Mcommit reply\0\0".as_slice(),
        b"SFATAL\0VFATAL\0C40P01\0Mcommit reply\0\0",
    ] {
        commit_reply_reports_unknown_outcome(new, reply)?;
    }
    Ok(())
}

pub fn localized_fatal_commit_conflict_has_no_retry_hint(new: NewFixture<'_>) -> TestResult {
    for reply in [
        b"SFEHLER\0VFATAL\0C40001\0Mcommit reply\0\0".as_slice(),
        b"SFEHLER\0VFATAL\0C40P01\0Mcommit reply\0\0",
    ] {
        commit_reply_reports_unknown_outcome(new, reply)?;
    }
    Ok(())
}

pub fn commit_cancel_reports_unknown_outcome(new: NewFixture<'_>) -> TestResult {
    commit_reply_reports_unknown_outcome(new, b"SERROR\0VERROR\0C57014\0Mcommit reply\0\0")
}

fn commit_reply_reports_unknown_outcome(new: NewFixture<'_>, reply: &'static [u8]) -> TestResult {
    let workspace = new()?;
    let armed = Arc::new(AtomicBool::new(false));
    let proxy = Proxy::listen(
        &workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::CommitReply(Arc::clone(&armed), CommitReply::Replace(reply)),
    )?;
    let limit = Duration::from_secs(5);
    let mut config = proxy.config(&workspace, "127.0.0.1", limit);
    config.ssl_mode(postgres::config::SslMode::Disable);
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    run(async {
        let owner = agent(&store, "owner").await?;
        let board = store
            .create_board(&owner, board("items")?)
            .await?
            .value
            .board
            .id;
        let item = serde_json::from_value(serde_json::json!({
            "board": board, "kind": "task", "title": "Task", "creator_level": "none"
        }))?;
        let start = store.head().await?;
        let mut feed = store.feed();
        armed.store(true, Ordering::SeqCst);
        let result = store.create_item(&owner, item, None).await;
        assert!(
            matches!(
                tokio::time::timeout(limit, feed.recv()).await,
                Ok(Err(board_store::FeedError::Lagged(0)))
            ),
            "an unknown commit reply requests a feed replay"
        );
        assert!(
            matches!(result, Err(StoreError::WriteOutcomeUnknown)),
            "an unknown commit reply returns the unknown write outcome"
        );
        let events = store
            .events_after(&start, &EventFilter::default(), 10)
            .await?;
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::ItemCreated { .. }))
                .count(),
            1
        );
        Ok(())
    })
}

fn recovery_waits_for_writer(new: NewFixture<'_>, commit: bool) -> TestResult {
    let workspace = new()?;
    let writer = Arc::new(OnceLock::new());
    let proxy = Proxy::listen(
        &workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::CaptureWriter(Arc::clone(&writer)),
    )?;
    let limit = Duration::from_secs(3);
    let config = proxy.config(&workspace, "127.0.0.1", limit);
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    let mut admin = workspace.admin.connect(NoTls)?;
    let gate: i32 = admin
        .query_one(
            "SELECT pg_backend_pid(), pg_advisory_lock(pg_backend_pid()::bigint)",
            &[],
        )?
        .try_get(0)?;
    workspace.migrator.connect(NoTls)?.batch_execute(&format!(
        "CREATE FUNCTION {schema}.hold_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM pg_catalog.pg_advisory_xact_lock({gate}::bigint); \
         IF NOT {commit} THEN RAISE SQLSTATE '40001'; END IF; RETURN NEW; END $$; \
         CREATE CONSTRAINT TRIGGER hold_commit AFTER INSERT ON {schema}.events \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {schema}.hold_commit()",
        schema = workspace.schema,
    ))?;
    let admin = Arc::new(Mutex::new(admin));
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let blocked = format!(
        "SELECT 1 FROM pg_stat_activity writer WHERE writer.usename = '{role}' \
         AND pg_backend_pid() = ANY(pg_blocking_pids(writer.pid))"
    );
    let writer_waits = format!("SELECT EXISTS({blocked})");
    let reader_waits = format!(
        "SELECT EXISTS({blocked} AND EXISTS(SELECT 1 FROM pg_stat_activity reader \
         WHERE reader.usename = '{role}' AND writer.pid = ANY(pg_blocking_pids(reader.pid))))"
    );
    run(async {
        let start = store.head().await?;
        let mut shared = store.feed();
        let mut write = Box::pin(register_typed(&store, "writer"));
        tokio::select! {
            result = wait_for_lock(&admin, &writer_waits) => result?,
            _ = &mut write => panic!("the writer must wait at commit"),
        }
        writer
            .get()
            .ok_or("writer socket")?
            .shutdown(std::net::Shutdown::Write)?;
        assert!(tokio::time::timeout(limit, write).await?.is_err());
        assert_eq!(
            tokio::time::timeout(limit, shared.recv()).await?,
            Err(board_store::FeedError::Lagged(0))
        );
        let filter = EventFilter::default();
        let mut read = Box::pin(store.events_after(&start, &filter, 10));
        tokio::select! {
            result = wait_for_lock(&admin, &reader_waits) => result?,
            _ = &mut read => panic!("recovery must wait for the writer"),
        }
        assert!(as_admin(&admin, format!("SELECT pg_advisory_unlock({gate}::bigint)")).await?);
        let events = tokio::time::timeout(limit, read).await??;
        assert_eq!(events.len(), usize::from(commit));
        if commit {
            assert!(
                matches!(&events[0].body, EventBody::AgentRegistered { agent } if agent.name.as_str() == "writer")
            );
        }
        Ok(())
    })
}

pub fn recovery_publishes_only_durable_rows(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    run(async {
        let owner = agent(&store, "owner").await?;
        let start = store.head().await?;
        let mut shared = store.feed();
        let mut private = store.inbox_feed();
        let create = || async { store.create_board(&owner, board("durable")?).await };
        store.fail_next_commit_as_rollback();
        assert!(create().await.is_err());
        assert_eq!(shared.drain_ready(1), board_store::DrainStatus::Idle);
        assert_eq!(private.drain_ready(1), board_store::DrainStatus::Idle);
        store
            .redaction
            .arm_probe(super::watches::PROBE_UNCERTAIN_ROLLBACK);
        assert!(create().await.is_err());
        let limit = Duration::from_secs(3);
        assert_eq!(
            tokio::time::timeout(limit, shared.recv()).await?,
            Err(board_store::FeedError::Lagged(0))
        );
        assert_eq!(
            tokio::time::timeout(limit, private.recv()).await?,
            Err(board_store::FeedError::Lagged(0))
        );
        assert_eq!(store.head().await?, start);
        let committed = create().await?;
        assert_eq!(
            tokio::time::timeout(limit, shared.recv()).await??,
            committed.events[0]
        );
        assert_eq!(
            store
                .events_after(&start, &EventFilter::default(), 100)
                .await?,
            committed.events
        );
        Ok(())
    })
}

pub fn recovery_snapshot_follows_the_workspace_lock(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    let store = Arc::new(store);
    run(async {
        let start = store.head().await?;
        let initial = store.recovery.settled.load(Ordering::SeqCst);
        store.fail_next_commit_as_uncertain();
        assert!(register_typed(&*store, "first").await.is_err());
        let mut shared = store.feed();
        let mut private = store.inbox_feed();
        let guard = store.test_fence().arm_barrier();
        let writer = Arc::clone(&store);
        store.fail_next_commit_as_uncertain();
        let write = tokio::spawn(async move { register_typed(&*writer, "second").await });
        let limit = Duration::from_secs(5);
        guard.signal.recv_timeout(limit)?;
        write.abort();
        assert!(
            matches!(tokio::time::timeout(limit, write).await?, Err(error) if error.is_cancelled())
        );
        let filter = EventFilter::default();
        let read = store.events_after_budgeted(&start, &filter, 10).await;
        assert!(matches!(read, Err(StoreError::QueryBudget(_))));
        drop(tokio::time::timeout(limit, store.hold_query_permits()).await??);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut head = Box::pin(store.head());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut head)
                .await
                .is_err()
        );
        guard.gate.send(())?;
        assert_eq!(
            tokio::time::timeout(limit, shared.recv()).await?,
            Err(board_store::FeedError::Lagged(0))
        );
        assert_eq!(
            tokio::time::timeout(limit, private.recv()).await?,
            Err(board_store::FeedError::Lagged(0))
        );
        let recovered = tokio::time::timeout(limit, head).await??;
        let rows = store.events_after(&start, &filter, 10).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].seq, recovered.seq);
        assert_eq!(store.recovery.issued.load(Ordering::SeqCst), initial + 2);
        assert_eq!(store.recovery.settled.load(Ordering::SeqCst), initial + 2);
        Ok(())
    })
}

/// A session where the server can log bind values is refused. Only a role,
/// database, session or start-up setting pins the log off, not a reloadable
/// configuration file or a default.
pub fn sessions_refuse_parameter_logging(new: NewFixture<'_>) -> TestResult {
    let row = |name: &str, setting: &str, source: &str| {
        (name.to_owned(), setting.to_owned(), source.to_owned())
    };
    let settings = |max: &str, source: &str, plan: &str| {
        vec![
            row("log_parameter_max_length", max, source),
            row("log_parameter_max_length_on_error", "0", "session"),
            row("debug_print_plan", plan, source),
        ]
    };
    for (max, source, plan, quiet) in [
        ("0", "user", "off", true),
        ("0", "database", "off", true),
        ("0", "configuration file", "off", false),
        ("0", "default", "off", false),
        ("0", "user", "on", false),
    ] {
        let quiet_now = super::logs_no_bind_values(&settings(max, source, plan));
        assert_eq!(quiet_now, quiet, "{max} {source} {plan}");
    }
    // A loaded `auto_explain` must log no plan, pinned: a parameter limit
    // alone still logs the constants of a custom plan.
    let mut explain = settings("0", "user", "off");
    explain.push(row("auto_explain.log_parameter_max_length", "0", "user"));
    assert!(
        !super::logs_no_bind_values(&explain),
        "auto_explain can log plans"
    );
    explain.push(row(
        "auto_explain.log_min_duration",
        "-1",
        "configuration file",
    ));
    assert!(
        !super::logs_no_bind_values(&explain),
        "a reload can turn plans on"
    );
    explain[4] = row("auto_explain.log_min_duration", "-1", "database");
    assert!(super::logs_no_bind_values(&explain));
    let workspace = new()?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let sql = format!("ALTER ROLE {role} SET log_parameter_max_length = -1");
    workspace.admin.connect(NoTls)?.batch_execute(&sql)?;
    let open = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None);
    expect!(open, Err(RuntimeOpenError::ParameterLogging));
    Ok(())
}

/// The `log` records of this process, kept as text for the cases that check
/// that no secret reaches a log.
#[derive(Debug)]
pub struct LogCapture(Mutex<String>);

impl log::Log for LogCapture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        use std::fmt::Write as _;
        if let Ok(mut text) = self.0.lock() {
            let _ = writeln!(text, "{}", record.args());
        }
    }

    fn flush(&self) {}
}

impl LogCapture {
    /// Every record, one per line.
    pub fn text(&self) -> String {
        self.0.lock().map(|text| text.clone()).unwrap_or_default()
    }
}

/// Installs the process-wide capture at `trace` on the first call. Other
/// calls return the same capture. Other cases also write to it: a case checks
/// only its own sentinels.
pub fn capture_logs() -> Result<&'static LogCapture, String> {
    static CAPTURE: LogCapture = LogCapture(Mutex::new(String::new()));
    static INSTALLED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    INSTALLED
        .get_or_init(|| {
            log::set_logger(&CAPTURE).map_err(|e| e.to_string())?;
            log::set_max_level(log::LevelFilter::Trace);
            Ok(())
        })
        .clone()
        .map(|()| &CAPTURE)
}

/// The driver logs statements and bind values at debug level. The bind
/// values show as hidden, so no name, digest or text reaches the log.
pub fn driver_debug_logs_hold_no_bind_values(new: NewFixture<'_>) -> TestResult {
    const BIND_MARKER: &str = "5c1e848d7b584cecaff851fd";
    let capture = capture_logs()?;
    let workspace = new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let proxy = Proxy::listen(&workspace, listener, Startup::Notice)?;
    let mut config = proxy.config(&workspace, "127.0.0.1", std::time::Duration::from_secs(2));
    config.ssl_mode(postgres::config::SslMode::Disable);
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    let agent_name = format!("logged-agent-{BIND_MARKER}");
    let digest_byte = u8::try_from(agent_name.len())?;
    run(async {
        let ctx = agent(&store, &agent_name).await?;
        let mut new = board(&format!("logged-board-{BIND_MARKER}"))?;
        new.name = format!("logged-name-{BIND_MARKER}");
        store.create_board(&ctx, new).await?;
        Ok(())
    })?;
    let text = capture.text();
    assert!(text.contains("executing statement"), "no statement");
    assert!(text.contains("<hidden>"), "no hidden value");
    let matching_line = text.lines().find(|line| line.contains(BIND_MARKER));
    assert_eq!(matching_line, None, "a bind value reached the log");
    assert!(
        !text.contains("startup-notice-9d3f"),
        "startup notice reached the log"
    );
    // The `agent` helper fills the digest with the length of the name.
    assert!(
        !text.contains(&format!("{:?}", [digest_byte; 32].as_slice())),
        "a digest reached the log"
    );
    Ok(())
}

/// With every statement logged for the runtime role, no sentinel (all hold
/// `7e7e7e7e7e7e`: a token digest, an agent name, a slug and a status name, also in
/// refused writes) reaches the server log. CI and the local run read the
/// log: the marker must show and no sentinel may.
pub fn server_logs_hold_no_sentinels(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    workspace.admin.connect(NoTls)?.batch_execute(&format!(
        "ALTER ROLE {role} SET log_statement = 'all'; \
         ALTER ROLE {role} SET log_min_duration_statement = 0"
    ))?;
    // The marker comes from a runtime session: its log line shows that the
    // runtime role's statements are logged.
    workspace
        .runtime
        .connect(NoTls)?
        .batch_execute("SELECT 'board-store-postgres log check marker'")?;
    let store = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    run(async {
        let digest = TokenDigest::new([0x7e; 32]);
        let new_agent = || -> Result<NewAgent, StoreError> {
            Ok(NewAgent {
                name: AgentName::parse("sentinel-agent-7e7e7e7e7e7e")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            })
        };
        let agent = store
            .register_agent(&admin(1), new_agent()?, digest)
            .await?
            .value;
        assert!(
            store
                .register_agent(&admin(1), new_agent()?, digest)
                .await
                .is_err()
        );
        assert!(store.agent_by_token(&digest).await?.is_some());
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&agent).into(),
                token_digest: digest,
            },
            ..admin(2)
        };
        let id = store_board(&store, &ctx, "sentinel-slug-7e7e7e7e7e7e").await?;
        let taken = store
            .create_board(&ctx, board("sentinel-slug-7e7e7e7e7e7e")?)
            .await;
        expect!(taken, Err(StoreError::Conflict(ConflictReason::SlugTaken)));
        let status = |name: &str| -> Result<board_core::input::NewStatus, StoreError> {
            Ok(board_core::input::NewStatus {
                name: StatusName::parse(name)?,
                category: board_core::StatusCategory::Backlog,
                color: None,
            })
        };
        store
            .create_status(
                &ctx,
                id,
                ItemKind::Task,
                status("sentinel-status-7e7e7e7e7e7e")?,
                None,
            )
            .await?;
        let named = store
            .create_status(
                &ctx,
                id,
                ItemKind::Task,
                status("Sentinel-Status-7e7e7e7e7e7e")?,
                None,
            )
            .await;
        expect!(named, Err(StoreError::Conflict(ConflictReason::NameTaken)));
        Ok(())
    })
}

/// The test proxy's upstream: the fixture server's own endpoint.
enum Endpoint {
    Tcp(String, u16),
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

impl Endpoint {
    fn answers(&self) -> bool {
        match self {
            Endpoint::Tcp(host, port) => {
                std::net::TcpStream::connect((host.as_str(), *port)).is_ok()
            }
            #[cfg(unix)]
            Endpoint::Unix(path) => std::os::unix::net::UnixStream::connect(path).is_ok(),
        }
    }
}

/// Host lists follow the driver's rules, and `load_balance_hosts=random`
/// changes the order of the host attempts. A probe error advances the list.
pub fn host_lists_follow_the_driver_rules(new: NewFixture<'_>) -> TestResult {
    use super::client::{async_configs, attempt_order};
    for bad in [
        "host=a,b port=1,2,3",
        "host=a,b hostaddr=127.0.0.1",
        "user=x",
    ] {
        assert!(async_configs(&bad.parse()?).is_none(), "{bad}");
    }
    let good = async_configs(&"host=a,b port=1,2 load_balance_hosts=random".parse()?);
    let good = good.ok_or("two hosts refused")?;
    let ports: Vec<_> = good.iter().map(|one| one.get_ports().to_vec()).collect();
    assert_eq!(ports, [[1], [2]]);
    let firsts: std::collections::HashSet<_> = (0..64)
        .map(|_| attempt_order(&good)[0].get_ports().to_vec())
        .collect();
    assert_eq!(firsts.len(), 2, "the host order never changed");
    let workspace = new()?;
    let canceled = Proxy::listen(
        &workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::CancelProbe,
    )?;
    let live = Proxy::start(&workspace, Ipv4Addr::LOCALHOST.into())?;
    let mut config = canceled.config(&workspace, "127.0.0.1", Duration::from_secs(1));
    config
        .host("127.0.0.1")
        .port(live.port)
        .ssl_mode(postgres::config::SslMode::Disable);
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    run(async { Ok(store.head().await.map(|_| ())?) })?;
    assert_eq!(canceled.accepted.load(Ordering::SeqCst), READERS + 1);
    assert_eq!(live.accepted.load(Ordering::SeqCst), READERS + 1);
    Ok(())
}

#[derive(Clone)]
enum Startup {
    Normal,
    Count(Arc<AtomicUsize>),
    CommitReply(Arc<AtomicBool>, CommitReply),
    CaptureWriter(Arc<OnceLock<TcpStream>>),
    Notice,
    StallSetup,
    CancelProbe,
    SlowSetup,
    RejectSetup(&'static [u8]),
}

#[derive(Clone, Copy)]
enum Ready<'a> {
    Forward,
    Count(&'a AtomicUsize),
    CommitReply(&'a AtomicBool, &'a CommitReply),
    Notice,
    Cancel,
    Delay(Duration),
    Reject(&'static [u8]),
}

#[derive(Clone, Copy)]
enum CommitReply {
    Replace(&'static [u8]),
    Withhold,
}

/// Forwards a response through its `ReadyForQuery` boundary.
fn through_ready(
    server: &mut impl io::Read,
    client: &mut TcpStream,
    ready: Ready<'_>,
) -> io::Result<()> {
    loop {
        let mut header = [0; 5];
        server.read_exact(&mut header)?;
        let size = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        if !(4..=1024 * 1024).contains(&size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid fixture frame",
            ));
        }
        let mut body = vec![0; (size - 4) as usize];
        server.read_exact(&mut body)?;
        if let Ready::CommitReply(armed, reply) = ready
            && header[0] == b'C'
            && body == b"COMMIT\0"
            && armed.swap(false, Ordering::SeqCst)
        {
            let CommitReply::Replace(reply) = reply else {
                return io::copy(server, &mut io::sink()).map(|_| ());
            };
            let size = u32::try_from(reply.len()).unwrap_or_default() + 4;
            client.write_all(b"E")?;
            client.write_all(&size.to_be_bytes())?;
            client.write_all(reply)?;
            continue;
        }
        if header[0] != b'Z' && matches!(ready, Ready::Cancel | Ready::Reject(_)) {
            continue;
        }
        if header[0] == b'Z' {
            let extra: Option<(u8, &[u8])> = match ready {
                Ready::Notice => Some((b'N', b"SNOTICE\0C00000\0Mstartup-notice-9d3f\0\0")),
                Ready::Cancel => {
                    Some((b'E', b"SERROR\0C57014\0Mfixture cancels primary probe\0\0"))
                }
                Ready::Delay(duration) => {
                    thread::sleep(duration);
                    None
                }
                Ready::Forward | Ready::CommitReply(..) => None,
                Ready::Count(count) => {
                    count.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Ready::Reject(payload) => Some((b'E', payload)),
            };
            if let Some((tag, payload)) = extra {
                let size = u32::try_from(payload.len()).unwrap_or_default() + 4;
                client.write_all(&[tag])?;
                client.write_all(&size.to_be_bytes())?;
                client.write_all(payload)?;
                if matches!(ready, Ready::Reject(_)) {
                    return Ok(());
                }
            }
        }
        client.write_all(&header)?;
        client.write_all(&body)?;
        if header[0] == b'Z' {
            return Ok(());
        }
    }
}

/// Pipes a client and server in both directions. A hold pauses frontend
/// traffic; a setup stall pauses responses after the primary probe.
fn forward(
    client: TcpStream,
    endpoint: &Endpoint,
    startup: Startup,
    hold: Arc<AtomicBool>,
) -> io::Result<()> {
    fn pipe<S: io::Read + io::Write + Send + 'static>(
        client: TcpStream,
        (mut to_server, mut from_server): (S, S),
        startup: Startup,
        hold: Arc<AtomicBool>,
        close: fn(&S) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut from_client, mut to_client) = (client.try_clone()?, client);
        thread::spawn(move || -> io::Result<()> {
            let mut buffer = [0; 8192];
            loop {
                let read = from_client.read(&mut buffer)?;
                if read == 0 {
                    return close(&to_server);
                }
                while hold.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                }
                to_server.write_all(&buffer[..read])?;
            }
        });
        thread::spawn(move || -> io::Result<u64> {
            match startup {
                Startup::Normal => {}
                Startup::Count(count) => {
                    let mut from_server = io::BufReader::new(from_server);
                    loop {
                        through_ready(&mut from_server, &mut to_client, Ready::Count(&count))?;
                    }
                }
                Startup::CommitReply(armed, reply) => {
                    let mut from_server = io::BufReader::new(from_server);
                    loop {
                        through_ready(
                            &mut from_server,
                            &mut to_client,
                            Ready::CommitReply(&armed, &reply),
                        )?;
                    }
                }
                Startup::CaptureWriter(writer) => {
                    if writer.get().is_none() {
                        let _ = writer.set(to_client.try_clone()?);
                    }
                }
                Startup::Notice => through_ready(&mut from_server, &mut to_client, Ready::Notice)?,
                Startup::StallSetup => {
                    through_ready(&mut from_server, &mut to_client, Ready::Forward)?;
                    through_ready(&mut from_server, &mut to_client, Ready::Forward)?;
                    return io::copy(&mut from_server, &mut io::sink());
                }
                Startup::CancelProbe => {
                    through_ready(&mut from_server, &mut to_client, Ready::Forward)?;
                    through_ready(&mut from_server, &mut to_client, Ready::Cancel)?;
                }
                Startup::RejectSetup(payload) => {
                    through_ready(&mut from_server, &mut to_client, Ready::Forward)?;
                    through_ready(&mut from_server, &mut to_client, Ready::Forward)?;
                    through_ready(&mut from_server, &mut to_client, Ready::Reject(payload))?;
                }
                Startup::SlowSetup => {
                    through_ready(
                        &mut from_server,
                        &mut to_client,
                        Ready::Delay(Duration::from_millis(750)),
                    )?;
                    through_ready(
                        &mut from_server,
                        &mut to_client,
                        Ready::Delay(Duration::from_millis(400)),
                    )?;
                }
            }
            io::copy(&mut from_server, &mut to_client)
        });
        Ok(())
    }
    match endpoint {
        Endpoint::Tcp(host, port) => {
            let server = TcpStream::connect((host.as_str(), *port))?;
            let close = |server: &TcpStream| server.shutdown(std::net::Shutdown::Write);
            pipe(client, (server.try_clone()?, server), startup, hold, close)
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let server = std::os::unix::net::UnixStream::connect(path)?;
            let close = |server: &std::os::unix::net::UnixStream| {
                server.shutdown(std::net::Shutdown::Write)
            };
            pipe(client, (server.try_clone()?, server), startup, hold, close)
        }
    }
}

/// Releases a proxy hold when dropped, also when a check fails.
struct Release<'a>(&'a Proxy, usize);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        let _ = self.0.hold(self.1, false);
    }
}

/// The accept and EOF timestamps for one stalled startup.
type Stall = thread::JoinHandle<io::Result<(Instant, Instant)>>;

/// A local TCP proxy to the fixture server. The accept thread owns the
/// listener. Each stalled connection independently records its lifetime.
struct Proxy {
    port: u16,
    stall: Arc<AtomicBool>,
    accepted: Arc<AtomicUsize>,
    held: Arc<Mutex<Vec<Stall>>>,
    holds: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
    stop: mpsc::Sender<()>,
    listener: Option<thread::JoinHandle<()>>,
}

impl Proxy {
    fn start(workspace: &Fixture, ip: IpAddr) -> Result<Self, Box<dyn Error>> {
        Self::listen(workspace, TcpListener::bind((ip, 0))?, Startup::Normal)
    }

    fn listen(
        workspace: &Fixture,
        listener: TcpListener,
        startup: Startup,
    ) -> Result<Self, Box<dyn Error>> {
        // The first fixture endpoint that answers, in order (a host address
        // before its host, as libpq): a TCP name or a Unix socket directory.
        let config = &workspace.runtime;
        let (hosts, addrs, ports) = (
            config.get_hosts(),
            config.get_hostaddrs(),
            config.get_ports(),
        );
        let server = (0..hosts.len().max(addrs.len()))
            .filter_map(|i| {
                let port = *ports.get(i).or(ports.first()).unwrap_or(&5432);
                Some(match (addrs.get(i), hosts.get(i)) {
                    (Some(addr), _) => Endpoint::Tcp(addr.to_string(), port),
                    (None, Some(postgres::config::Host::Tcp(name))) => {
                        Endpoint::Tcp(name.clone(), port)
                    }
                    #[cfg(unix)]
                    (None, Some(postgres::config::Host::Unix(dir))) => {
                        Endpoint::Unix(dir.join(format!(".s.PGSQL.{port}")))
                    }
                    (None, None) => return None,
                })
            })
            .find(Endpoint::answers)
            .ok_or("no fixture endpoint answers")?;
        listener.set_nonblocking(true)?;
        let (stop, stopped) = mpsc::channel();
        let mut proxy = Self {
            port: listener.local_addr()?.port(),
            stall: Arc::new(AtomicBool::new(false)),
            accepted: Arc::new(AtomicUsize::new(0)),
            held: Arc::new(Mutex::new(Vec::new())),
            holds: Arc::new(Mutex::new(Vec::new())),
            stop,
            listener: None,
        };
        let (stall, accepted, held, holds) = (
            Arc::clone(&proxy.stall),
            Arc::clone(&proxy.accepted),
            Arc::clone(&proxy.held),
            Arc::clone(&proxy.holds),
        );
        proxy.listener = Some(thread::Builder::new().spawn(move || {
            while stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
                let (mut client, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if stopped.recv_timeout(Duration::from_millis(2))
                            != Err(mpsc::RecvTimeoutError::Timeout)
                        {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                let at = Instant::now();
                if client.set_nonblocking(false).is_err() || client.set_nodelay(true).is_err() {
                    continue;
                }
                let hold = Arc::new(AtomicBool::new(false));
                let Ok(mut entries) = holds.lock() else {
                    break;
                };
                entries.push(Arc::clone(&hold));
                accepted.fetch_add(1, Ordering::SeqCst);
                drop(entries);
                if stall.load(Ordering::SeqCst) {
                    if let Ok(mut held) = held.lock() {
                        held.push(thread::spawn(move || {
                            client.set_read_timeout(Some(Duration::from_secs(6)))?;
                            while client.read(&mut [0; 512])? != 0 {}
                            Ok((at, Instant::now()))
                        }));
                    }
                } else {
                    let _ = forward(client, &server, startup.clone(), hold);
                }
            }
        })?);
        Ok(proxy)
    }

    async fn expect_accepted(&self, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.accepted.load(Ordering::SeqCst) < expected && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(self.accepted.load(Ordering::SeqCst), expected);
    }

    fn check_stalled_sockets(&self, expected: usize, deadline: Duration) -> TestResult {
        let sockets = std::mem::take(&mut *self.held.lock().map_err(|e| e.to_string())?);
        assert_eq!(sockets.len(), expected);
        let scheduling = Duration::from_millis(300);
        for (i, socket) in sockets.into_iter().enumerate() {
            let (accepted, eof) = socket.join().map_err(|_| "socket observer stopped")??;
            let elapsed = eof.duration_since(accepted);
            assert!(
                elapsed >= deadline.saturating_sub(scheduling) && elapsed <= deadline + scheduling,
                "socket {i}: {elapsed:?}, deadline {deadline:?}, tolerance {scheduling:?}"
            );
        }
        Ok(())
    }

    /// The runtime role's configuration through the proxy at `host`.
    fn config(&self, workspace: &Fixture, host: &str, timeout: std::time::Duration) -> Config {
        let mut config = Config::new();
        config.host(host).port(self.port).connect_timeout(timeout);
        config.user(workspace.runtime.get_user().unwrap_or_default());
        config.dbname(workspace.runtime.get_dbname().unwrap_or("postgres"));
        if let Some(password) = workspace.runtime.get_password() {
            config.password(password);
        }
        config
    }

    /// Holds (or releases) what connection `index` sends.
    fn hold(&self, index: usize, hold: bool) -> Result<(), Box<dyn Error>> {
        let holds = self.holds.lock().map_err(|e| e.to_string())?;
        let flag = holds.get(index).ok_or("no such proxy connection")?;
        flag.store(hold, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        if let Ok(holds) = self.holds.lock() {
            for hold in &*holds {
                hold.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// Each `ReadyForQuery` ends one round trip. Warm the cache before comparing writes.
pub fn write_round_trips_do_not_depend_on_recipient_count(new: NewFixture<'_>) -> TestResult {
    use board_core::{
        CommentBody, CommentKind, StatusCategory, SubscriptionLevel,
        input::{ClaimItem, MoveTo, Position, Precondition},
    };
    let workspace = new()?;
    let count = Arc::new(AtomicUsize::new(0));
    let proxy = Proxy::listen(
        &workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::Count(count.clone()),
    )?;
    let config = proxy.config(&workspace, "127.0.0.1", Duration::from_secs(10));
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    run(async move {
        let actor = agent(&store, "sender").await?;
        let owner = actor.actor.id().ok_or("sender")?;
        let mut agents = Vec::new();
        for name in ["ann", "bert", "clara", "daniela", "emmanuel"] {
            agents.push(agent(&store, name).await?);
        }
        let take = || count.swap(0, Ordering::Relaxed);
        let mut counts = Vec::new();
        for (index, size) in [5, 1, 5].into_iter().enumerate() {
            let made = store
                .create_board(&actor, board(&format!("counts-{index}"))?)
                .await?
                .value;
            let review = made
                .task_statuses
                .iter()
                .find(|status| status.category == StatusCategory::Review)
                .ok_or("review")?;
            let recipients = agents[..size]
                .iter()
                .map(|ctx| ctx.actor.id().ok_or("recipient"))
                .collect::<Result<Vec<_>, _>>()?;
            let task = serde_json::from_value::<board_core::input::NewItem>(serde_json::json!({
                "board": made.board.id, "kind": "task", "title": "Task", "creator_level": "none", "subscribers": recipients
            }))?;
            take();
            store.create_item(&actor, task.clone(), None).await?;
            let enrolling = take();
            let item = store.create_item(&actor, task, None).await?.value.item.id;
            let create = take();
            let pre = Precondition::default();
            for recipient in &recipients {
                store
                    .set_subscription_level(&actor, item, *recipient, SubscriptionLevel::All, pre)
                    .await?;
            }
            take();
            store
                .add_comment(
                    &actor,
                    item,
                    CommentBody::parse("Update")?,
                    CommentKind::Comment,
                    None,
                    pre,
                )
                .await?;
            let comment = take();
            let claim = ClaimItem {
                owner,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            };
            store.claim_item(&actor, item, claim, pre).await?;
            let claim = take();
            let target = MoveTo {
                status: review.id,
                position: Position::Bottom,
            };
            store.move_item(&actor, item, target, None, pre).await?;
            let moved = take();
            let send = board_store::SendMessage {
                recipients,
                subject: None,
                body: board_core::MessageBody::parse("Update")?,
                reference: None,
                urgent: false,
            };
            store.send_message(&actor, send).await?;
            counts.push([create, comment, claim, moved, take(), enrolling]);
        }
        assert_eq!(
            counts[1], counts[2],
            "warm round trips: create, comment, claim, move, send, create with enrollment"
        );
        let limits = [36, 36, 48, 44, 15, 51];
        let five = counts[2];
        let within_limits = five.iter().zip(limits).all(|(&trips, max)| trips <= max);
        assert!(within_limits, "five: {five:?}, limits: {limits:?}");
        Ok(())
    })
}

/// A session that comes back after the store is dropped (a read or a
/// reconnect that outlives it) closes, and never stays in the pool.
pub fn sessions_close_after_the_store(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let mut admin = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let mut observer = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let idle = std::mem::replace(&mut pool(&store.readers)?.slots, [Slot::Empty].into());
    let schema = &workspace.schema;
    admin
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE ONLY {schema}.meta IN ACCESS EXCLUSIVE MODE"
        ))
        .map_err(MigrateError::from)?;
    let blocker: i32 = admin
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    let start = board_core::Cursor::start(store.store_id());
    let polled = run(async {
        Ok(store
            .events_after_budgeted(&start, &EventFilter::default(), 100)
            .await)
    })?;
    expect!(polled, Err(StoreError::QueryBudget(_)));
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let waiting: bool = observer
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename = $1 \
                 AND $2 = ANY(pg_blocking_pids(pid)))",
                &[&role, &blocker],
            )
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if waiting {
            break;
        }
        assert!(Instant::now() < until, "the reconnect must wait on meta");
        thread::sleep(Duration::from_millis(5));
    }
    pool(&store.readers)?.slots.extend(idle);
    let readers = Arc::clone(&store.readers);
    let (reconnect, store_id) = (Arc::clone(&store.reconnect), store.store_id);
    run(async { Ok(tokio::spawn(async move { drop(store) }).await?) })?;
    admin
        .batch_execute("ROLLBACK")
        .map_err(MigrateError::from)?;

    let until = Instant::now() + Duration::from_secs(5);
    while reconnect.running.load(Ordering::SeqCst) != 0 {
        assert!(Instant::now() < until, "the blocked reconnect must finish");
        thread::sleep(Duration::from_millis(5));
    }
    let (client, _) = reconnect.open.as_ref()(Some(store_id), Some(reconnect.attempt))?;
    check_in(&readers, Slot::Live(Box::new(client)))?;
    assert!(
        pool(&readers)?.slots.is_empty(),
        "a session stayed in the pool of a dropped store"
    );
    let count = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1";
    loop {
        let open: i64 = admin
            .query_one(count, &[&role])
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if open == 0 {
            return Ok(());
        }
        assert!(
            Instant::now() < until,
            "{open} runtime sessions stayed open"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A lock on `meta` that ends with a rollback when it drops: a failed
/// assert leaves no read that waits on it.
struct MetaLock(postgres::Client);

impl Drop for MetaLock {
    fn drop(&mut self) {
        let _ = self.0.batch_execute("ROLLBACK");
    }
}

/// Locks `meta`, then starts a read (or, with `write`, a write) on
/// `runtime` and drops its caller after 300 ms: the worker stays with
/// its reader and permit (the writer thread stays with its job).
/// Returns when the server shows the statement as blocked. Declare
/// `runtime` before the lock: the lock drops first.
fn stall_read(
    workspace: &Fixture,
    store: &PgStore,
    runtime: &tokio::runtime::Runtime,
    write: bool,
) -> Result<MetaLock, Box<dyn Error>> {
    let mut lock = MetaLock(workspace.admin.connect(NoTls).map_err(MigrateError::from)?);
    let mut observer = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    lock.0
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE ONLY {}.meta IN ACCESS EXCLUSIVE MODE",
            workspace.schema
        ))
        .map_err(MigrateError::from)?;
    let blocker: i32 = lock
        .0
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    let read = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(300), async {
            if write {
                agent(store, "stalled").await.map(|_| ())
            } else {
                store.head().await.map(|_| ()).map_err(Into::into)
            }
        })
        .await
    });
    assert!(read.is_err(), "the statement must wait on meta");
    let waiting = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename = $1 \
                   AND $2 = ANY(pg_blocking_pids(pid)))";
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = observer
            .query_one(waiting, &[&role, &blocker])
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if blocked {
            return Ok(lock);
        }
        assert!(Instant::now() < until, "the read must wait on meta");
        thread::sleep(Duration::from_millis(5));
    }
}

/// `close` returns after a read that its caller dropped has ended: no
/// session of the store is open when it returns.
pub fn close_waits_for_dropped_reads(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let lock = stall_read(&workspace, &store, &runtime, false)?;
    let mut closing = Box::pin(store.close());
    let early = runtime
        .block_on(async { tokio::time::timeout(Duration::from_millis(500), &mut closing).await });
    drop(lock);
    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(10), closing).await })??;
    assert!(early.is_err(), "close returned while a read ran");
    let mut observer = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let count = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1";
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let open: i64 = observer
            .query_one(count, &[&role])
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if open == 0 {
            return Ok(());
        }
        assert!(Instant::now() < until, "{open} sessions open after close");
        thread::sleep(Duration::from_millis(5));
    }
}

/// `close` gives up with a fixed `Unavailable` text when a read that
/// its caller dropped does not end before the deadline (here 700 ms).
pub fn close_gives_up_on_a_stalled_read(new: NewFixture<'_>) -> TestResult {
    gives_up(new, false)
}

/// The same when the writer thread waits on a write that its caller
/// dropped: the join of the writer is inside the deadline.
pub fn close_gives_up_on_a_stalled_writer(new: NewFixture<'_>) -> TestResult {
    gives_up(new, true)
}

fn gives_up(new: NewFixture<'_>, write: bool) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let lock = stall_read(&workspace, &store, &runtime, write)?;
    let begun = Instant::now();
    let closed = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.close_within(Duration::from_millis(700)),
        )
        .await
    });
    drop(lock);
    let Ok(closed) = closed else {
        return Err("close did not end".into());
    };
    assert!(
        matches!(&closed, Err(StoreError::Unavailable(text)) if text == CLOSE_TIMEOUT),
        "close must give up with the fixed text"
    );
    assert!(begun.elapsed() < Duration::from_secs(3), "close was late");
    Ok(())
}

/// The number of agents of the workspace, read as the administrator.
fn agent_count(workspace: &Fixture) -> Result<i64, Box<dyn Error>> {
    let mut admin = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let count = format!("SELECT count(*) FROM {}.agents", workspace.schema);
    Ok(admin.query_one(&count, &[])?.try_get(0)?)
}

/// After `fence`, no queued write lands and a new write is refused with
/// the fixed text. The write that already ran its statements is rolled
/// back at its COMMIT. A close with no fence runs a queued write.
pub fn a_fence_stops_queued_writes_and_a_plain_close_drains(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // One write waits on `meta`; two more queue behind it.
    let lock = stall_read(&workspace, &store, &runtime, true)?;
    let store = Arc::new(store);
    let releaser = Arc::clone(&store);
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        releaser.test_fence().trip();
        drop(lock);
    });
    let queued = runtime
        .block_on(async { tokio::join!(agent(&*store, "queued-1"), agent(&*store, "queued-2")) });
    release.join().map_err(|_| "the release thread panicked")?;
    for result in [queued.0, queued.1] {
        let error = result.err().ok_or("a queued write ran after the fence")?;
        assert!(error.to_string().contains(FENCED), "{error}");
    }
    let refused = runtime.block_on(agent(&*store, "after"));
    assert!(refused.is_err(), "a write after the fence ran");
    assert_eq!(
        agent_count(&workspace)?,
        0,
        "a write landed after the fence"
    );
    // A store with no fence runs the write that waits when it closes.
    let plain = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    let lock = stall_read(&workspace, &plain, &runtime, true)?;
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        drop(lock);
    });
    runtime.block_on(plain.close())?;
    release.join().map_err(|_| "the release thread panicked")?;
    assert_eq!(agent_count(&workspace)?, 1, "close did not run the write");
    Ok(())
}

/// The fence covers the telemetry write: one that waits on `meta`
/// sends no COMMIT after the fence. A fence set through its handle
/// while `close` waits on a stalled write stops the queued writes too.
pub fn a_fence_covers_telemetry_and_a_close_in_progress(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ctx = runtime.block_on(agent(&store, "touched"))?;
    let ActorRef::Agent { agent: who, .. } = &ctx.actor else {
        return Err("no agent".into());
    };
    let (id, seen) = (who.id, Timestamp(4_000_000_000_000));
    let mut lock = MetaLock(workspace.admin.connect(NoTls).map_err(MigrateError::from)?);
    lock.0
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE ONLY {}.meta IN ACCESS EXCLUSIVE MODE",
            workspace.schema
        ))
        .map_err(MigrateError::from)?;
    let waiting = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(300), store.touch_agent(id, seen)).await
    });
    assert!(waiting.is_err(), "the touch must wait on meta");
    store.test_fence().trip();
    drop(lock);
    // The next job runs after the touch ended.
    let _ = runtime.block_on(agent(&store, "after"));
    let stored = runtime.block_on(store.get_agent(&board_core::AgentLookup::Id(id)))?;
    assert_ne!(
        stored.last_seen_at,
        Some(seen),
        "the touch committed after the fence"
    );
    let closing = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    let handle = closing.test_fence();
    let lock = stall_read(&workspace, &closing, &runtime, true)?;
    let queued = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(100), agent(&closing, "queued")).await
    });
    assert!(queued.is_err(), "the write must queue");
    let mut done = Box::pin(closing.close());
    let early = runtime
        .block_on(async { tokio::time::timeout(Duration::from_millis(300), &mut done).await });
    assert!(early.is_err(), "close ended before the stall");
    handle.trip();
    drop(lock);
    runtime.block_on(done)?;
    assert_eq!(
        agent_count(&workspace)?,
        1,
        "close ran a write after the fence"
    );
    Ok(())
}

/// A fenced write pending on a full channel resolves FENCED promptly.
pub fn fenced_write_on_full_channel(new: NewFixture<'_>) -> TestResult {
    let (workspace, _) = workspace(new)?;
    let store = PgStore::open_1(&workspace.runtime, NoTls, &workspace.schema, None)?;
    let s = Arc::new(store);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let lock = stall_read(&workspace, &s, &rt, true)?;
    let (a, b) = (Arc::clone(&s), Arc::clone(&s));
    let j1 = rt.spawn(async move { agent(&*a, "j1").await.map_err(|e| e.to_string()) });
    let d = Instant::now() + Duration::from_secs(2);
    while s.writer_capacity() > 0 {
        assert!(Instant::now() < d);
        thread::sleep(Duration::from_millis(1));
    }
    let (sub_tx, sub_rx) = std::sync::mpsc::channel();
    let j2 = rt.spawn(async move {
        let mut fut = std::pin::pin!(agent(&*b, "j2"));
        let mut signalled = false;
        std::future::poll_fn(|cx| {
            let poll = fut.as_mut().poll(cx);
            if poll.is_pending() && !signalled {
                signalled = true;
                let _ = sub_tx.send(());
            }
            poll
        })
        .await
        .map_err(|e| e.to_string())
    });
    sub_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| "j2 did not reach Pending on full channel")?;
    assert!(!j2.is_finished(), "j2 must block on a full channel");
    s.test_fence().trip();
    let r2 = rt.block_on(async { tokio::time::timeout(Duration::from_secs(1), j2).await })??;
    assert!(r2.err().is_some_and(|e| e.contains(FENCED)));
    drop(lock);
    let j1_err = rt.block_on(j1)?.err().ok_or("j1 succeeded unexpectedly")?;
    assert!(j1_err.contains(FENCED));
    Ok(())
}

/// A writer reconnect failure after lock loss returns FENCED.
pub fn reconnect_failure_during_loss_returns_fenced(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let store = Arc::new(store);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut admin = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let mut blocker_conn = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    // End the writer session and drop it with one failed write.
    admin.batch_execute(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}'"
    ))?;
    let _ = rt.block_on(agent(&*store, "drop-dead-writer"));
    // Block reconnect's open_runtime on meta, then trip the fence.
    blocker_conn.batch_execute(&format!(
        "BEGIN; LOCK TABLE ONLY {}.meta IN ACCESS EXCLUSIVE MODE",
        workspace.schema
    ))?;
    let blocker_pid: i32 = blocker_conn
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    let s2 = Arc::clone(&store);
    let write_task = rt.spawn(async move {
        agent(&*s2, "reconnect-fenced")
            .await
            .map_err(|e| e.to_string())
    });
    let until = Instant::now() + Duration::from_secs(5);
    let blocked_pid: i32 = loop {
        let row = admin.query_opt(
            "SELECT pid FROM pg_stat_activity WHERE usename = $1 \
             AND $2 = ANY(pg_blocking_pids(pid)) LIMIT 1",
            &[&role, &blocker_pid],
        )?;
        if let Some(r) = row {
            break r.try_get(0)?;
        }
        assert!(Instant::now() < until, "writer reconnect did not block");
        thread::sleep(Duration::from_millis(10));
    };
    store.test_fence().trip();
    admin.execute("SELECT pg_terminate_backend($1)", &[&blocked_pid])?;
    let res =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), write_task).await })??;
    blocker_conn.batch_execute("ROLLBACK")?;
    let err = res.err().ok_or("write succeeded after fenced reconnect")?;
    assert!(err.contains(FENCED), "expected FENCED, got {err}");
    Ok(())
}

/// A store paired with a workspace lock on a new workspace, after one
/// write that landed. The fields drop in this order: runtime, store,
/// lock, connector, workspace.
struct Locked {
    rt: tokio::runtime::Runtime,
    store: Arc<PgStore>,
    lock: crate::lock::WorkspaceLock,
    connector: crate::connect::Connector,
    workspace: Fixture,
}

fn locked(new: NewFixture<'_>) -> Result<Locked, Box<dyn Error>> {
    use crate::{TlsMode, connect::Connector, lock::WorkspaceLock};
    let workspace = new()?;
    let connector = Connector::new(TlsMode::Disable, None)?;
    let lock = WorkspaceLock::take(
        &workspace.runtime,
        &connector,
        &workspace.schema,
        Duration::from_secs(60),
        None,
    )?;
    let store = Arc::new(PgStore::open_with_fence(
        &workspace.runtime,
        NoTls,
        &workspace.schema,
        None,
        lock.fence().clone(),
    )?);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(agent(&*store, "before-loss"))?;
    assert_eq!(agent_count(&workspace)?, 1, "normal write did not land");
    Ok(Locked {
        rt,
        store,
        lock,
        connector,
        workspace,
    })
}

/// One agent registration that keeps the store's own error type.
async fn register_typed(store: &dyn Store, name: &str) -> Result<(), StoreError> {
    agent(store, name)
        .await
        .map(|_| ())
        .map_err(|e| match e.downcast::<StoreError>() {
            Ok(e) => *e,
            Err(e) => StoreError::Internal(e.to_string()),
        })
}

/// The writer needs the backend start time as well as the lock row.
pub fn lock_check_requires_the_backend_start(new: NewFixture<'_>) -> TestResult {
    use crate::lock::{LockIdentity, WriteFence};
    use std::time::SystemTime;

    let s = locked(new)?;
    let fence = s.lock.fence();
    let pid = fence.lock_pid().ok_or("the fence has no PID")?;
    let mut other = s.workspace.migrator.connect(NoTls)?;
    let start: Option<SystemTime> = other
        .query_one(
            "SELECT backend_start FROM pg_catalog.pg_stat_get_activity($1)",
            &[&pid],
        )?
        .try_get(0)?;
    assert!(start.is_none(), "the other role can read the backend start");
    let identity = fence.identity().ok_or("the fence has no lock identity")?;
    let other_start = WriteFence::with_identity(
        Some(LockIdentity {
            backend_start: SystemTime::UNIX_EPOCH,
            ..*identity
        }),
        std::sync::Weak::new(),
    );
    for (config, fence, name) in [
        (&s.workspace.migrator, fence.clone(), "unreadable-start"),
        (&s.workspace.runtime, other_start, "different-start"),
    ] {
        let store = PgStore::open_with_fence(config, NoTls, &s.workspace.schema, None, fence)?;
        let result = s.rt.block_on(register_typed(&store, name));
        assert!(
            matches!(&result, Err(StoreError::Unavailable(text)) if text == FENCED),
            "the write must require a matching backend start for {name}: {result:?}"
        );
    }
    assert_eq!(agent_count(&s.workspace)?, 1);
    Ok(())
}

/// The writer check counts a lock only in the database of the writer.
pub fn lock_check_ignores_a_lock_in_another_database(new: NewFixture<'_>) -> TestResult {
    use crate::{TlsMode, connect::Connector, lock::WorkspaceLock};

    let workspace = new()?;
    let name = format!("{}_db", workspace.schema);
    let mut admin = workspace.admin.connect(NoTls)?;
    admin.batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))?;
    let mut other = workspace.runtime.clone();
    other.dbname(&name);
    let connector = Connector::new(TlsMode::Disable, None)?;
    let lock = WorkspaceLock::take(
        &other,
        &connector,
        &workspace.schema,
        Duration::from_secs(60),
        None,
    )?;
    let store = PgStore::open_with_fence(
        &workspace.runtime,
        NoTls,
        &workspace.schema,
        None,
        lock.fence().clone(),
    )?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(register_typed(&store, "other-database"));
    assert!(
        matches!(&result, Err(StoreError::Unavailable(text)) if text == FENCED),
        "expected FENCED, got {result:?}"
    );
    assert_eq!(agent_count(&workspace)?, 0, "the write committed");
    drop(store);
    rt.block_on(lock.release());
    admin.batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))?;
    Ok(())
}

/// A lock check that fails with a database error trips the fence and
/// returns `FENCED`, which no retry runs again. The write rolls back,
/// the arm gets one message and the next write is refused with no wait.
pub fn lock_check_error_trips_fence_and_refuses_next_write(new: NewFixture<'_>) -> TestResult {
    let s = locked(new)?;
    let mut watch = s.lock.lost();
    let head_before = s.rt.block_on(s.store.head())?;
    let (arm_tx, arm_rx) = mpsc::channel();
    s.lock.attach_arm(arm_tx);
    let fence = s.store.test_fence();
    fence.arm_probe_failure();
    // While the discovery guard is held, the trip of the writer waits.
    let discovery = s.lock.discovery_guard();
    let held = discovery
        .lock()
        .map_err(|_| "the discovery guard is poisoned")?;
    let store_th = Arc::clone(&s.store);
    let mut write =
        s.rt.spawn(async move { register_typed(&*store_th, "probe-err").await });
    let early =
        s.rt.block_on(async { tokio::time::timeout(Duration::from_millis(500), &mut write).await });
    assert!(
        early.is_err(),
        "the write did not wait for the discovery guard"
    );
    assert!(!fence.is_tripped(), "the fence tripped under a held guard");
    drop(held);
    let err =
        s.rt.block_on(write)
            .map_err(|_| "writer task panicked")?
            .err()
            .ok_or("the write should fail")?;
    assert!(
        matches!(&err, StoreError::Unavailable(m) if m == FENCED),
        "expected FENCED, got {err:?}"
    );
    assert!(!fence.take_probe_failure(), "the fault was not consumed");
    assert!(fence.is_tripped(), "the fence was not tripped");
    let signal = s.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), watch.wait_for(|ended| *ended)).await
    });
    assert!(matches!(signal, Ok(Ok(_))), "the lock watch did not signal");
    assert!(
        fence.write_check_failed(),
        "the fence did not report the writer check"
    );
    assert_eq!(agent_count(&s.workspace)?, 1, "the write committed");
    assert_eq!(s.rt.block_on(s.store.head())?, head_before);
    assert!(
        arm_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "exit watchdog not armed"
    );
    // The next write is refused before it starts: no retry, no wait.
    let begun = Instant::now();
    let again =
        s.rt.block_on(register_typed(&*s.store, "after-err2"))
            .err()
            .ok_or("the second write should fail")?;
    assert!(
        matches!(&again, StoreError::Unavailable(m) if m == FENCED),
        "expected FENCED, got {again:?}"
    );
    assert!(begun.elapsed() < Duration::from_secs(1), "refusal was late");
    assert_eq!(agent_count(&s.workspace)?, 1, "the second write committed");
    assert!(arm_rx.try_recv().is_err(), "the arm got a second message");
    Ok(())
}

/// A fence trip between the lock check and COMMIT sends no COMMIT: the
/// write returns `FENCED` and rolls back.
pub fn fence_trip_after_lock_check_sends_no_commit(new: NewFixture<'_>) -> TestResult {
    let s = locked(new)?;
    let head_before = s.rt.block_on(s.store.head())?;
    let (arm_tx, arm_rx) = mpsc::channel();
    s.lock.attach_arm(arm_tx);
    let fence = s.store.test_fence();
    let guard = fence.arm_post_probe();
    let store_th = Arc::clone(&s.store);
    let write =
        s.rt.spawn(async move { register_typed(&*store_th, "late-trip").await });
    guard
        .signal
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "writer never passed the lock check")?;
    assert!(!fence.is_tripped(), "the lock check tripped the fence");
    fence.trip();
    guard.gate.send(()).map_err(|_| "writer channel closed")?;
    let result = s.rt.block_on(write).map_err(|_| "writer task panicked")?;
    let err = result.err().ok_or("the write should fail")?;
    assert!(
        matches!(&err, StoreError::Unavailable(m) if m == FENCED),
        "expected FENCED, got {err:?}"
    );
    assert_eq!(agent_count(&s.workspace)?, 1, "the write committed");
    assert_eq!(s.rt.block_on(s.store.head())?, head_before);
    assert!(
        arm_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "exit watchdog not armed"
    );
    assert!(arm_rx.try_recv().is_err(), "the arm got a second message");
    Ok(())
}

/// A barrier at the pre-commit point lets a test terminate the lock
/// session and confirm that `check_workspace_lock` trips the fence
/// and rolls back the transaction. The agent row is never committed,
/// and a store on the successor lock writes with no wait.
pub fn lock_loss_at_commit_trips_fence_and_rolls_back(new: NewFixture<'_>) -> TestResult {
    use crate::lock::WorkspaceLock;
    let s = locked(new)?;
    let (rt, store, lock, workspace) = (&s.rt, &s.store, &s.lock, &s.workspace);
    let pid = lock.fence().lock_pid().ok_or("fence has no pid")?;
    let head_before = rt.block_on(store.head())?;
    let (arm_tx, arm_rx) = mpsc::channel();
    lock.attach_arm(arm_tx);
    let guard = store.test_fence().arm_barrier();
    let store_th = Arc::clone(store);
    let write = rt.spawn(async move { register_typed(&*store_th, "fenced-commit").await });
    guard
        .signal
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "writer never reached the barrier")?;
    let mut admin = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    admin.execute("SELECT pg_terminate_backend($1)", &[&pid])?;
    // Check whether the lock row cleared before releasing the write.
    let check = "SELECT NOT EXISTS(\
         SELECT 1 FROM pg_catalog.pg_locks \
         WHERE locktype = 'advisory' AND objsubid = 1 AND pid = $1)";
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let gone: bool = admin.query_one(check, &[&pid])?.try_get(0)?;
        if gone {
            break;
        }
        assert!(Instant::now() < deadline, "lock row never cleared");
        thread::sleep(Duration::from_millis(5));
    }
    // A successor daemon takes the same schema advisory lock on a new
    // PID; the stale writer's check must reject it via pid matching.
    let successor = WorkspaceLock::take(
        &workspace.runtime,
        &s.connector,
        &workspace.schema,
        Duration::from_secs(60),
        None,
    )?;
    guard.gate.send(()).map_err(|_| "writer channel closed")?;
    let result = rt.block_on(write).map_err(|_| "writer task panicked")?;
    let err = result.err().ok_or("the write should fail")?;
    assert!(
        matches!(&err, StoreError::Unavailable(m) if m == FENCED),
        "expected FENCED error: {err:?}"
    );
    assert_eq!(agent_count(workspace)?, 1, "write committed after the loss");
    assert_eq!(
        rt.block_on(store.head())?,
        head_before,
        "event head moved after failed pre-commit lock check"
    );
    assert!(store.test_fence().is_tripped(), "the fence was not tripped");
    assert!(*lock.lost().borrow(), "the lock watch did not signal");
    // trip() sends the arm message before it returns, outside the state
    // mutex; the 60-second tick keeps the lock monitor from tripping
    // first.
    assert!(
        arm_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "exit watchdog not armed"
    );
    // The rolled-back transaction freed the write lock row: a store on
    // the successor lock commits a write with no wait.
    let successor_store = PgStore::open_with_fence(
        &workspace.runtime,
        NoTls,
        &workspace.schema,
        None,
        successor.fence().clone(),
    )?;
    rt.block_on(agent(&successor_store, "after-loss"))?;
    assert_eq!(agent_count(workspace)?, 2, "successor write did not land");
    drop(successor_store);
    drop(successor);
    Ok(())
}

/// A reconnect thread that panics leaves the count: `close` returns and
/// the count is zero.
pub fn close_ends_after_a_panicking_reconnect(new: NewFixture<'_>) -> TestResult {
    let (_workspace, mut store) = workspace(new)?;
    store.reconnect = Arc::new(Reconnect {
        open: Arc::new(
            |_: Option<StoreId>, _: Option<Duration>| -> super::Session {
                panic!("reconnect hook")
            },
        ),
        attempt: Duration::from_secs(1),
        running: AtomicUsize::new(0),
        next: AtomicU64::new(0),
    });
    store.forget_readers()?;
    let reconnect = Arc::clone(&store.reconnect);
    run(async {
        for _ in 0..READERS {
            let read = store.head().await;
            expect!(read, Err(StoreError::Unavailable(_)));
        }
        let closed = store.close_within(Duration::from_secs(5)).await;
        assert!(closed.is_ok(), "close must end after the panic");
        Ok(())
    })?;
    assert_eq!(reconnect.running.load(Ordering::SeqCst), 0);
    Ok(())
}

/// A refused write ends its transaction before it returns: another handle
/// on the workspace writes at once, with no wait for the write lock.
pub fn refused_writes_release_the_write_lock(new: NewFixture<'_>) -> TestResult {
    let (workspace, first) = workspace(new)?;
    let second = PgStore::open(&workspace.runtime, NoTls, &workspace.schema, None)?;
    run(async {
        let ctx = agent(&first, "lock-holder").await?;
        store_board(&first, &ctx, "taken").await?;
        let refused = first.create_board(&ctx, board("taken")?).await;
        expect!(refused, Err(StoreError::Conflict(_)));
        let begun = std::time::Instant::now();
        store_board(&second, &ctx, "after").await?;
        assert!(begun.elapsed() < std::time::Duration::from_secs(2));
        let refused = first.get_board(board_core::BoardId::new()).await;
        expect!(refused, Err(StoreError::NotFound { .. }));
        Ok(())
    })?;
    let mut admin = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let idle: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename = $1 \
             AND state LIKE 'idle in transaction%')",
            &[&role],
        )
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    assert!(!idle, "a refused read holds its snapshot");

    let (mut client, _) = first.reconnect.open.as_ref()(Some(first.store_id), None)?;
    let mut tx = client
        .transaction(postgres::IsolationLevel::RepeatableRead, true)
        .map_err(MigrateError::from)?;
    let schema = &workspace.schema;
    crate::open::Sql::batch_execute(&mut tx, &format!("SELECT 1 FROM {schema}.events LIMIT 0"))
        .map_err(MigrateError::from)?;
    drop(tx);
    admin
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE ONLY {schema}.events IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK"
        ))
        .map_err(MigrateError::from)?;
    Ok(())
}

/// A warm reader whose server stops answering ends with its poll's budget,
/// so its permits come back. A reconnect to a server that accepts and never
/// answers: the budgeted poll ends at its budget with its permits back at
/// once, the next poll reconnects another empty slot, more stalled attempts
/// than reader slots each end at their own deadline, a read then reconnects
/// to the healthy server, and a host (or one address of a host name) that
/// never answers leaves time for the next one.
pub fn stalled_reconnect_frees_the_poll(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let loopback = std::net::Ipv4Addr::LOCALHOST.into();
    let proxy = Proxy::start(&workspace, loopback)?;
    let (stall, accepted) = (&proxy.stall, &proxy.accepted);
    let connect_deadline = Duration::from_millis(1500);
    let proxied = proxy.config(&workspace, "127.0.0.1", connect_deadline);
    let store = PgStore::open(&proxied, NoTls, &workspace.schema, None)?;
    let (start, filter) = (
        board_core::Cursor::start(store.store_id()),
        EventFilter::default(),
    );
    // One warm reader, then its server stops answering on an open socket.
    store.forget_readers()?;
    run(async {
        store.head().await?;
        let warm = accepted.load(Ordering::SeqCst) - 1;
        proxy.hold(warm, true)?;
        let _release = Release(&proxy, warm);
        let stalled = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(stalled, Err(StoreError::QueryBudget(_)));
        let permits = store.hold_query_permits();
        let back = tokio::time::timeout(std::time::Duration::from_millis(600), permits).await;
        assert!(
            matches!(back, Ok(Ok(_))),
            "a stalled reader kept the permits"
        );
        drop(back);
        store.events_after_budgeted(&start, &filter, 10).await?;
        Ok(())
    })?;
    stall.store(true, Ordering::SeqCst);
    store.forget_readers()?;
    let before = accepted.load(Ordering::SeqCst);
    let result = run(async {
        let begun = std::time::Instant::now();
        let spent = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(spent, Err(StoreError::QueryBudget(_)));
        assert!(
            begun.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            begun.elapsed()
        );
        let permits = store.hold_query_permits();
        let back = tokio::time::timeout(std::time::Duration::from_millis(200), permits).await;
        assert!(matches!(back, Ok(Ok(_))), "the permits did not come back");
        drop(back);
        let second = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(second, Err(StoreError::QueryBudget(_)));
        proxy.expect_accepted(before + 2).await;
        // Polls reconnect at most two slots; an ordinary read still can.
        let third = store.events_after_budgeted(&start, &filter, 10).await;
        assert!(third.is_err() && accepted.load(Ordering::SeqCst) == before + 2);
        assert!(store.head().await.is_err());
        proxy.expect_accepted(before + 3).await;
        // More stalled attempts than reader slots, each after the last one's
        // deadline: each one ends there and frees its thread and socket.
        let pause = std::time::Duration::from_millis(1600);
        for attempt in 4..=READERS + 3 {
            tokio::time::sleep(pause).await;
            let stalled = store.events_after_budgeted(&start, &filter, 10).await;
            expect!(stalled, Err(StoreError::QueryBudget(_)));
            proxy.expect_accepted(before + attempt).await;
        }
        // Once the server answers again, the next read opens a healthy reader.
        stall.store(false, Ordering::SeqCst);
        tokio::time::sleep(pause).await;
        store.head().await?;
        assert_eq!(accepted.load(Ordering::SeqCst), before + READERS + 4);
        Ok(())
    });
    result?;
    proxy.check_stalled_sockets(READERS + 3, connect_deadline)?;
    session_failover(&workspace)
}

fn session_failover(workspace: &Fixture) -> TestResult {
    use super::client::{PgClient, async_configs, budget};

    const STALLED: usize = 6;

    let live = Proxy::start(workspace, Ipv6Addr::LOCALHOST.into())?;
    let dead = Proxy::listen(
        workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, live.port))?,
        Startup::Normal,
    )?;
    dead.stall.store(true, Ordering::SeqCst);
    let per_address = Duration::from_millis(300);
    let mut config = live.config(workspace, "first.test", per_address);
    config.ssl_mode(postgres::config::SslMode::Disable);
    let setup = |client: &mut PgClient| {
        client
            .batch_execute("SELECT 1")
            .map_err(crate::open::SetupError::initialize)
    };
    let connect =
        |config: &Config, resolve: &dyn Fn(&str, u16, Instant) -> Vec<IpAddr>| -> TestResult {
            let configs = async_configs(config).ok_or("invalid failover fixture")?;
            let deadline = Instant::now() + budget(configs.len(), per_address);
            let (client, ()) =
                PgClient::connect(&configs, &NoTls, per_address, deadline, &resolve, setup)?;
            drop(client);
            Ok(())
        };
    let bad = IpAddr::from(Ipv4Addr::LOCALHOST);
    let good = IpAddr::from(Ipv6Addr::LOCALHOST);
    let stalled = || vec![bad; STALLED];
    connect(&config, &|name, _, _| {
        assert_eq!(name, "first.test");
        let mut addresses = stalled();
        addresses.push(good);
        addresses
    })?;
    assert_eq!(dead.accepted.load(Ordering::SeqCst), STALLED);
    assert_eq!(live.accepted.load(Ordering::SeqCst), 1);

    config.host("second.test");
    let order = Mutex::new(Vec::new());
    connect(&config, &|name, _, until| {
        order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(name.to_owned());
        assert!(until > Instant::now(), "lookup has time left");
        if name == "first.test" {
            stalled()
        } else {
            vec![good]
        }
    })?;
    assert_eq!(
        order.into_inner().map_err(|e| e.to_string())?,
        ["first.test", "second.test"]
    );
    assert_eq!(dead.accepted.load(Ordering::SeqCst), 2 * STALLED);
    assert_eq!(live.accepted.load(Ordering::SeqCst), 2);

    let stalls_setup = Proxy::listen(
        workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::StallSetup,
    )?;
    let mut config = stalls_setup.config(workspace, "127.0.0.1", per_address);
    config
        .host("::1")
        .port(live.port)
        .ssl_mode(postgres::config::SslMode::Disable);
    connect(&config, &super::client::resolve)?;
    assert_eq!(stalls_setup.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(live.accepted.load(Ordering::SeqCst), 3);

    let slow = Proxy::listen(
        workspace,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        Startup::SlowSetup,
    )?;
    let per_address = Duration::from_secs(1);
    let mut config = slow.config(workspace, "127.0.0.1", per_address);
    config
        .host("::1")
        .port(live.port)
        .ssl_mode(postgres::config::SslMode::Disable);
    let configs = async_configs(&config).ok_or("invalid slow setup fixture")?;
    let start = Instant::now();
    let (connected, _) = PgClient::connect(
        &configs,
        &NoTls,
        per_address,
        start + budget(configs.len(), per_address),
        &super::client::resolve,
        |client| {
            let check = client
                .transaction(postgres::IsolationLevel::ReadCommitted, true)
                .map_err(|_| RuntimeOpenError::Database)?;
            crate::open::validate(check, &workspace.schema, None)
        },
    )?;
    assert!(start.elapsed() > per_address);
    assert_eq!(slow.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(
        live.accepted.load(Ordering::SeqCst),
        3,
        "the first address completes workspace validation"
    );
    drop(connected);
    setup_error_failover(workspace, &live)?;

    let mut config = workspace.runtime.clone();
    config.connect_timeout(Duration::from_hours(120));
    let store = PgStore::open(&config, NoTls, &workspace.schema, None)?;
    store.forget_readers()?;
    run(async { Ok(store.head().await.map(|_| ())?) })
}

fn setup_error_failover(workspace: &Fixture, live: &Proxy) -> TestResult {
    let responses: &[(&[u8], bool)] = &[
        (b"SFATAL\0C57P01\0Mfixture-setup-sentinel\0\0", true),
        (b"SFATAL\0C57P02\0Mfixture-setup-sentinel\0\0", true),
        (b"SFATAL\0C57P03\0Mfixture-setup-sentinel\0\0", true),
        (b"SFATAL\0C08006\0Mfixture-setup-sentinel\0\0", true),
        (b"SERROR\0C42501\0Mfixture-setup-sentinel\0\0", false),
        (b"SFATAL\0C28P01\0Mfixture-setup-sentinel\0\0", false),
    ];
    for &(response, retry) in responses {
        let first = Proxy::listen(
            workspace,
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
            Startup::RejectSetup(response),
        )?;
        let mut config = first.config(workspace, "127.0.0.1", Duration::from_secs(2));
        config
            .host("::1")
            .port(live.port)
            .ssl_mode(postgres::config::SslMode::Disable);
        let before = live.accepted.load(Ordering::SeqCst);
        let opened = PgStore::open(&config, NoTls, &workspace.schema, None);
        if retry {
            let store = opened?;
            run(async { Ok(store.head().await.map(|_| ())?) })?;
            assert_eq!(first.accepted.load(Ordering::SeqCst), READERS + 1);
            assert_eq!(live.accepted.load(Ordering::SeqCst) - before, READERS + 1);
        } else {
            expect!(opened, Err(RuntimeOpenError::Database));
            assert_eq!(first.accepted.load(Ordering::SeqCst), 1);
            assert_eq!(live.accepted.load(Ordering::SeqCst), before);
        }
    }

    let first = Proxy::start(workspace, Ipv4Addr::LOCALHOST.into())?;
    let mut config = first.config(workspace, "127.0.0.1", Duration::from_secs(2));
    config.host("::1").port(live.port);
    let before = live.accepted.load(Ordering::SeqCst);
    let opened = PgStore::open(&config, NoTls, &workspace.schema, Some(StoreId::new()));
    expect!(opened, Err(RuntimeOpenError::StoreIdMismatch));
    assert_eq!(first.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(live.accepted.load(Ordering::SeqCst), before);
    Ok(())
}

/// Row and workspace guards: a board update that changes no row rolls back
/// with no event, stored JSON that does not decode reports no stored text,
/// and a workspace whose `store_id` changed under live sessions is never
/// read or written.
pub fn rows_and_workspace_are_checked_in_each_transaction(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let (ctx, id) = run(async {
        let ctx = agent(&store, "row-guards").await?;
        let id = store_board(&store, &ctx, "row-guards").await?;
        Ok((ctx, id))
    })?;
    let mut migrator = workspace.migrator.connect(NoTls)?;
    migrator.batch_execute(&format!(
        "CREATE FUNCTION {s}.skip() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RETURN NULL; END $$; \
         CREATE TRIGGER skip BEFORE UPDATE ON {s}.boards FOR EACH ROW EXECUTE FUNCTION {s}.skip()",
        s = workspace.schema
    ))?;
    run(async {
        let head = store.head().await?;
        let rename = BoardPatch {
            name: Some("renamed".into()),
            ..BoardPatch::default()
        };
        let renamed = store.update_board(&ctx, id, rename).await;
        expect!(renamed, Err(StoreError::Internal(_)));
        assert_eq!(
            store.head().await?,
            head,
            "a failed update committed an event"
        );
        Ok(())
    })?;
    let schema = &workspace.schema;
    migrator.batch_execute(&format!(
        "UPDATE {schema}.agents SET data = '\"json-sentinel-91f3\"' WHERE name = 'row-guards'"
    ))?;
    run(async {
        let lookup = board_core::AgentLookup::Name(AgentName::parse("row-guards")?);
        let broken = store.get_agent(&lookup).await;
        let shown = broken
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let text = format!("{broken:?} {shown}");
        assert!(broken.is_err() && !text.contains("91f3"), "{text}");
        Ok(())
    })?;
    let id = StoreId::new();
    migrator.batch_execute(&format!(
        "UPDATE {schema}.meta SET value = '{id}' WHERE key = 'store_id'"
    ))?;
    run(async {
        let read = store.head().await;
        expect!(read, Err(StoreError::Unavailable(text)) if text.contains("store_id"));
        let write = store.create_board(&ctx, board("after-change")?).await;
        expect!(write, Err(StoreError::Unavailable(text)) if text.contains("store_id"));
        Ok(())
    })
}

/// Writes are refused when the recorded schema version does not match the
/// version this store was compiled for. The test uses `CURRENT_VERSION` + 1
/// to simulate a forward migration, checks both the regular write path
/// and the telemetry write path, and verifies that reads are not affected.
pub fn writer_fence_refuses_a_mismatched_schema_version(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let ctx = run(async { agent(&store, "fence-agent").await })?;
    let ActorRef::Agent { agent: who, .. } = &ctx.actor else {
        return Err("not an agent actor".into());
    };
    let agent_id = who.id;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator.connect(NoTls)?;
    // A write succeeds before any change.
    run(async {
        store.create_board(&ctx, board("fence-baseline")?).await?;
        Ok::<_, Box<dyn Error>>(())
    })?;
    let head_before = run(async {
        let h = store.head().await?;
        Ok::<_, Box<dyn Error>>(h)
    })?;
    let seen_before = run(async {
        let a = store
            .get_agent(&board_core::AgentLookup::Id(agent_id))
            .await?;
        Ok::<_, Box<dyn Error>>(a.last_seen_at)
    })?;
    // Advance the recorded version past CURRENT_VERSION (forward-upgrade path).
    let bumped = crate::migrate::CURRENT_VERSION + 1;
    migrator.batch_execute(&format!(
        "UPDATE {schema}.meta SET value = '{bumped}' \
         WHERE key = 'postgres_schema'"
    ))?;
    // Writes are refused while the version does not match.
    run(async {
        let write = store.create_board(&ctx, board("fence-refused")?).await;
        expect!(write, Err(StoreError::SchemaMismatch(_)));
        let touch = store.touch_agent(agent_id, Timestamp(999_999)).await;
        expect!(touch, Err(StoreError::SchemaMismatch(_)));
        // No event was written.
        assert_eq!(
            store.head().await?,
            head_before,
            "a refused write left an event"
        );
        Ok(())
    })?;
    // A fresh session also fails to open: the schema is at a newer version.
    let reopen = PgStore::open(&workspace.runtime, NoTls, schema, None);
    match &reopen {
        Err(RuntimeOpenError::Newer { found }) => {
            assert_eq!(*found, bumped, "open reported the wrong version");
        }
        other => return Err(format!("expected Newer, got {other:?}").into()),
    }
    // Telemetry was not written.
    let seen_after = run(async {
        let a = store
            .get_agent(&board_core::AgentLookup::Id(agent_id))
            .await?;
        Ok::<_, Box<dyn Error>>(a.last_seen_at)
    })?;
    assert_eq!(
        seen_after, seen_before,
        "a refused touch updated last_seen_at"
    );
    // Reads are not affected.
    run(async {
        store.head().await?;
        Ok(())
    })?;
    // Reset the version: writes succeed again.
    let current = crate::migrate::CURRENT_VERSION;
    migrator.batch_execute(&format!(
        "UPDATE {schema}.meta SET value = '{current}' \
         WHERE key = 'postgres_schema'"
    ))?;
    run(async {
        store.create_board(&ctx, board("fence-matched")?).await?;
        Ok(())
    })
}

/// Proves the write-lock ordering in both directions.
///
/// Case (a): a migration holds the write-lock row; a real `PgStore`
/// write blocks deterministically (observed via `pg_stat_activity`)
/// then returns `SchemaMismatch` after the migration commits with a
/// bumped version. The active-wait projection on the task is verified
/// unchanged after the fenced write.
///
/// Case (b): a writer holding the write lock blocks a migration's
/// `UPDATE meta` via the `meta_lock_update_delete` trigger. A short
/// `lock_timeout` proves contention without an indefinite wait.
pub fn lock_ordering_between_writer_and_migrator(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let schema = &workspace.schema;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // Setup: two agents, a board, a task with an active wait.
    let (asker, task_id) = rt.block_on(async {
        let asker = agent(&store, "asker").await?;
        let recip = agent(&store, "recipient").await?;
        let board_id = store
            .create_board(&asker, board("b")?)
            .await?
            .value
            .board
            .id;
        let task_id = store
            .create_item(
                &asker,
                serde_json::from_value(serde_json::json!({
                    "board": board_id, "kind": "task",
                    "title": "t", "creator_level": "none"
                }))?,
                None,
            )
            .await?
            .value
            .item
            .id;
        let wait_input = serde_json::json!({
            "agent": recip.actor.id().ok_or("no id")?,
            "question": "q"
        });
        store
            .set_waiting(
                &asker,
                task_id,
                serde_json::from_value(wait_input)?,
                board_core::input::Precondition::default(),
            )
            .await?;
        Ok::<_, Box<dyn Error>>((asker, task_id))
    })?;
    let head_before = rt.block_on(async { Ok::<_, Box<dyn Error>>(store.head().await?) })?;
    let detail_before =
        rt.block_on(async { Ok::<_, Box<dyn Error>>(store.get_item(task_id).await?.value) })?;
    assert!(
        detail_before.card.wait_id.is_some(),
        "expected an active wait before fence"
    );
    assert_eq!(
        detail_before.active_waits.len(),
        1,
        "expected one active wait row before fence"
    );
    // Case (a): migration holds the write-lock row; a real PgStore
    // write blocks, then returns SchemaMismatch after the migration
    // commits with a bumped version.
    let role = workspace.runtime.get_user().ok_or("no runtime user")?;
    let mut mig = workspace
        .migrator
        .connect(NoTls)
        .map_err(MigrateError::from)?;
    let mut obs = workspace.admin.connect(NoTls).map_err(MigrateError::from)?;
    mig.batch_execute(&format!(
        "BEGIN; SELECT 1 FROM {schema}.settings \
         WHERE key = 'postgres_write_lock' FOR UPDATE"
    ))?;
    let blocker: i32 = mig
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    // Start a PgStore write that blocks on the held write-lock row.
    let mut write_fut = Box::pin(store.clear_waiting(
        &asker,
        task_id,
        None,
        board_core::input::Precondition::default(),
    ));
    let early = rt
        .block_on(async { tokio::time::timeout(Duration::from_millis(300), &mut write_fut).await });
    assert!(
        early.is_err(),
        "PgStore write did not block behind migration"
    );
    // Poll pg_stat_activity to confirm the PgStore session is blocked
    // by the migrator.
    let waiting = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                   WHERE usename = $1 AND $2 = ANY(pg_blocking_pids(pid)))";
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let blocked: bool = obs
            .query_one(waiting, &[&role, &blocker])
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if blocked {
            break;
        }
        assert!(Instant::now() < until, "PgStore writer never blocked");
        thread::sleep(Duration::from_millis(10));
    }
    // Migrate: bump the version and commit; the trigger acquires the
    // write lock (re-entrant in this transaction) before the UPDATE.
    let bumped = crate::migrate::CURRENT_VERSION + 1;
    mig.batch_execute(&format!(
        "UPDATE {schema}.meta SET value = '{bumped}' \
         WHERE key = 'postgres_schema'; COMMIT"
    ))?;
    // The unblocked write sees the bumped version and returns a mismatch.
    let write_result = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), write_fut).await })
        .map_err(|_| "write did not complete after migration")?;
    assert!(
        matches!(write_result, Err(StoreError::SchemaMismatch(_))),
        "expected SchemaMismatch, got {write_result:?}"
    );
    // Head, card, and active waits stay unchanged after the fenced write.
    rt.block_on(async {
        let head_after = store.head().await?;
        assert_eq!(head_after, head_before, "head changed after fenced write");
        let detail_after = store.get_item(task_id).await?.value;
        assert_eq!(
            detail_after.card, detail_before.card,
            "card changed after fenced write"
        );
        assert_eq!(
            detail_after.active_waits, detail_before.active_waits,
            "active waits changed after fenced write"
        );
        Ok::<(), Box<dyn Error>>(())
    })?;
    // Reset to CURRENT_VERSION so Case (b) and future writes succeed.
    let current = crate::migrate::CURRENT_VERSION;
    obs.batch_execute(&format!(
        "UPDATE {schema}.meta SET value = '{current}' \
         WHERE key = 'postgres_schema'"
    ))?;
    // Case (b): writer holds the write lock; a concurrent migration
    // UPDATE meta blocks behind it (observed via pg_blocking_pids)
    // and completes after the writer rolls back.
    let mut b = workspace
        .migrator
        .connect(NoTls)
        .map_err(MigrateError::from)?;
    b.batch_execute(&format!(
        "BEGIN; SELECT 1 FROM {schema}.settings \
         WHERE key = 'postgres_write_lock' FOR UPDATE"
    ))?;
    let writer_pid: i32 = b
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    let mig_pid: i32 = mig
        .query_one("SELECT pg_backend_pid()", &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    let schema_b = schema.clone();
    let update_thread = thread::spawn(move || -> Result<(), MigrateError> {
        mig.batch_execute(&format!(
            "BEGIN; UPDATE {schema_b}.meta SET value = value \
             WHERE key = 'postgres_schema'; ROLLBACK"
        ))
        .map_err(MigrateError::from)
    });
    let until_b = Instant::now() + Duration::from_secs(5);
    loop {
        let blocked: bool = obs
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE pid = $1 AND $2 = ANY(pg_blocking_pids(pid)))",
                &[&mig_pid, &writer_pid],
            )
            .and_then(|row| row.try_get(0))
            .map_err(MigrateError::from)?;
        if blocked {
            break;
        }
        assert!(
            Instant::now() < until_b,
            "migration did not block behind writer"
        );
        thread::sleep(Duration::from_millis(10));
    }
    b.batch_execute("ROLLBACK")?;
    update_thread
        .join()
        .map_err(|_| "migration update thread panicked")??;
    Ok(())
}

/// A write retries a serialization failure: with three failures it commits
/// once (one ledger row, one `board_created`); with a failure on every try
/// it ends `Unavailable` and leaves no ledger row and no event.
pub fn writes_retry_serialization_failures(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let ctx = run(async { agent(&store, "retrying").await })?;
    let mut migrator = workspace.migrator.connect(NoTls)?;
    migrator.batch_execute(&format!(
        "CREATE SEQUENCE {s}.fails MINVALUE -100; \
         CREATE FUNCTION {s}.fail() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = pg_catalog AS $$ BEGIN \
         IF nextval('{s}.fails') <= 0 THEN RAISE EXCEPTION USING ERRCODE = '40001'; END IF; \
         RETURN NEW; END $$; \
         CREATE TRIGGER fail BEFORE INSERT ON {s}.events FOR EACH ROW EXECUTE FUNCTION {s}.fail()",
        s = workspace.schema
    ))?;
    let agent_id = ctx.actor.id().ok_or("no agent")?;
    let fingerprint = Fingerprint::from_bytes([9; 32]);
    for (slug, restart, commits) in [("retried", -2, true), ("exhausted", -100, false)] {
        let schema = &workspace.schema;
        migrator.batch_execute(&format!("ALTER SEQUENCE {schema}.fails RESTART {restart}"))?;
        let key = IdempotencyKey::parse(slug)?;
        let keyed = WriteCtx {
            idempotency: Some(Idempotency {
                key: key.clone(),
                method: "create_board".into(),
                fingerprint: fingerprint.clone(),
            }),
            ..ctx.clone()
        };
        run(async {
            let start = store.head().await?;
            let written = store.create_board(&keyed, board(slug)?).await;
            if commits {
                written?;
            } else {
                expect!(written, Err(StoreError::Unavailable(_)));
            }
            let now = Timestamp(2);
            let ledger =
                store.lookup_idempotency(agent_id, &key, "create_board", &fingerprint, now);
            assert_eq!(ledger.await?.is_some(), commits, "{slug}: ledger row");
            let events = store
                .events_after(&start, &EventFilter::default(), 500)
                .await?;
            let created = events
                .iter()
                .filter(|event| matches!(&event.body, EventBody::BoardCreated { .. }))
                .count();
            assert_eq!(
                created,
                usize::from(commits),
                "{slug}: board_created events"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A writer session whose health check times out closes before the reply.
/// With a role connection limit that fits only the pool, the next write then
/// opens its replacement once the server answers again.
pub fn failed_writer_checks_close_the_session(new: NewFixture<'_>) -> TestResult {
    let workspace = new()?;
    let role = format!("{}_rt", workspace.schema);
    let schema = &workspace.schema;
    let admin = Arc::new(Mutex::new(
        workspace.admin.connect(NoTls).map_err(MigrateError::from)?,
    ));
    let locker = Arc::new(Mutex::new(
        workspace.admin.connect(NoTls).map_err(MigrateError::from)?,
    ));
    let limit = format!("ALTER ROLE {role} CONNECTION LIMIT {}", READERS + 1);
    workspace
        .admin
        .connect(NoTls)
        .map_err(MigrateError::from)?
        .batch_execute(&limit)
        .map_err(MigrateError::from)?;
    let proxy = Proxy::start(&workspace, std::net::Ipv4Addr::LOCALHOST.into())?;
    let config = proxy.config(&workspace, "127.0.0.1", std::time::Duration::from_secs(2));
    let store = PgStore::open(&config, NoTls, schema, None)?;
    run(async {
        let ctx = agent(&store, "capped").await?;
        let lock = format!("BEGIN; LOCK TABLE ONLY {schema}.settings IN ACCESS EXCLUSIVE MODE");
        as_admin(&locker, lock).await?;
        let waiting =
            format!("FROM pg_stat_activity WHERE usename = '{role}' AND wait_event_type = 'Lock'");
        // The writer (the first session) waits on the lock. Its next messages
        // are held, so the health check after the canceled write times out.
        let release = Release(&proxy, 0);
        let steps = async {
            let mut seen = false;
            for _ in 0..100 {
                seen = as_admin(&admin, format!("SELECT count(*) > 0 {waiting}")).await?;
                if seen {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(seen, "the write never waited on the lock");
            proxy.hold(0, true)?;
            as_admin(&admin, format!("SELECT pg_cancel_backend(pid) {waiting}")).await?;
            Ok::<_, Box<dyn Error>>(std::time::Instant::now())
        };
        let (written, steps) = tokio::join!(store.create_board(&ctx, board("held")?), steps);
        let canceled = steps?;
        expect!(written, Err(StoreError::Unavailable(_)));
        // Rollback and session cleanup bound the refused write's reply.
        let replied = canceled.elapsed();
        assert!(replied < std::time::Duration::from_secs(4), "{replied:?}");
        as_admin(&locker, "ROLLBACK".into()).await?;
        drop(release);
        // The next write opens a new session at once: the server can still
        // hold the old one for a moment.
        store.create_board(&ctx, board("after")?).await?;

        as_admin(&admin, format!("ALTER ROLE {role} CONNECTION LIMIT 0")).await?;
        as_admin(&admin, format!(
            "SELECT pg_terminate_backend(pid, 3000) FROM pg_stat_activity WHERE usename = '{role}'"
        )).await?;
        let before = proxy.accepted.load(Ordering::SeqCst);
        let (first, second, third) = tokio::time::timeout(Duration::from_secs(3), async {
            Ok::<_, StoreError>(tokio::join!(
                store.create_board(&ctx, board("limited-a")?),
                store.create_board(&ctx, board("limited-b")?),
                store.create_board(&ctx, board("limited-c")?),
            ))
        })
        .await??;
        expect!(first, Err(StoreError::Unavailable(_)));
        expect!(second, Err(StoreError::Unavailable(_)));
        expect!(third, Err(StoreError::Unavailable(_)));
        assert_eq!(proxy.accepted.load(Ordering::SeqCst) - before, 2);
        Ok(())
    })
}

/// Hosted replay checks access for prefixed and bare ledgers. Plain
/// readers refuse both forms.
pub fn hosted_results_refuse_plain_readers(new: NewFixture<'_>) -> TestResult {
    use board_store::write_scope::{Target, run as scoped};
    let (workspace, store) = workspace(new)?;
    let (ctx, id) = run(async {
        let ctx = agent(&store, "ledger").await?;
        let id = store_board(&store, &ctx, "ledger").await?;
        Ok((ctx, id))
    })?;
    let member = ctx.actor.id().ok_or("no agent")?;
    let fingerprint = Fingerprint::from_bytes([4; 32]);
    let keyed = |key: &str| -> Result<WriteCtx, StoreError> {
        Ok(WriteCtx {
            idempotency: Some(Idempotency {
                key: IdempotencyKey::parse(key)?,
                method: "update_board".into(),
                fingerprint: fingerprint.clone(),
            }),
            ..ctx.clone()
        })
    };
    let (plain, hosted) = (keyed("plain")?, keyed("hosted")?);
    let lookalike = serde_json::json!({
        "hosted_scope": { "boards": [], "items": [], "named": [] },
        "payload": null
    });
    assert!(super::hosted::remember_plain(&lookalike).is_err());

    let store = &store;
    let update = |ctx: WriteCtx| async move {
        let target = Target::Board(BoardRef::Id(id));
        let patch = BoardPatch::default();
        scoped(
            member,
            "update_board",
            target,
            store.update_board(&ctx, id, patch),
        )
        .await
    };
    run(async {
        store
            .update_board(&plain, id, BoardPatch::default())
            .await?;
        store.set_grants_only(true);
        update(hosted.clone()).await?;
        assert!(update(hosted.clone()).await?.replayed, "no hosted replay");
        let refused = update(plain.clone()).await;
        expect!(refused, Err(StoreError::NotFound { .. }));
        store.set_grants_only(false);
        Ok(())
    })?;
    // Plain lookup and replay refuse each ledger format.
    let plain_readers = || {
        run(async {
            let key = IdempotencyKey::parse("hosted")?;
            let direct =
                store.lookup_idempotency(member, &key, "update_board", &fingerprint, ctx.now);
            let direct = direct.await;
            expect!(direct, Err(StoreError::Internal(_)));
            let keyed = keyed("hosted")?;
            let replay = store.update_board(&keyed, id, BoardPatch::default()).await;
            expect!(replay, Err(StoreError::Internal(_)));
            Ok(())
        })
    };
    plain_readers()?;
    let sql = format!(
        "SELECT result FROM {}.idempotency WHERE key = 'hosted'",
        workspace.schema
    );
    let text: String = workspace
        .admin
        .connect(NoTls)
        .map_err(MigrateError::from)?
        .query_one(&sql, &[])
        .and_then(|row| row.try_get(0))
        .map_err(MigrateError::from)?;
    assert!(
        text.starts_with("hosted:"),
        "the hosted result has no prefix"
    );
    let json = serde_json::from_str::<serde_json::Value>(&text);
    assert!(json.is_err(), "a JSON reader decodes the hosted result");
    let bare = format!(
        "UPDATE {}.idempotency SET result = substr(result, 8) WHERE key = 'hosted'",
        workspace.schema
    );
    workspace
        .admin
        .connect(NoTls)
        .map_err(MigrateError::from)?
        .batch_execute(&bare)
        .map_err(MigrateError::from)?;
    plain_readers()?;
    run(async {
        store.set_grants_only(true);
        assert!(update(hosted.clone()).await?.replayed, "no legacy replay");
        store.set_grants_only(false);
        let outsider = agent(store, "ledger-outsider").await?;
        store.join_board(&outsider, id).await?;
        let outsider_id = outsider.actor.id().ok_or("no outsider")?;
        store
            .set_member_role(
                &ctx,
                id,
                board_core::AgentLookup::Id(outsider_id),
                board_core::BoardRole::Admin,
            )
            .await?;
        store.leave_board(&ctx, id).await?;
        store.set_grants_only(true);
        let revoked = scoped(
            member,
            "update_board",
            Target::Global,
            store.update_board(&hosted, id, BoardPatch::default()),
        )
        .await;
        expect!(revoked, Err(StoreError::NotFound { .. }));
        Ok(())
    })
}

pub fn agents_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::agents_contract)
}

pub fn shared_board_members_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::shared_board_members_contract)
}

pub fn write_time_expiry_contract(new: NewFixture<'_>) -> TestResult {
    let (_workspace, store) = workspace(new)?;
    let clock = Arc::clone(&store.test_clock);
    let store: Arc<dyn Store> = Arc::new(store);
    run(async move { Ok(conformance::write_time_expiry_contract((store, clock)).await?) })
}

pub fn member_board_reads_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::member_board_reads_contract)
}

pub fn released_alias_keyed_retry_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::released_alias_keyed_retry_contract)
}

pub fn board_roles_last_admin_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::board_roles_last_admin_contract)
}

pub fn board_watch_membership_cleanup_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::board_watch_membership_cleanup_contract)
}

pub fn label_catalog_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::label_catalog_contract)
}

pub fn board_alias_release_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::board_alias_release_contract)
}

pub fn settings_patch_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::settings_patch_contract)
}

/// Independent pools share the write lock, event log, and replay ledger.
pub fn membership_and_watches_across_pools(new: NewFixture<'_>) -> TestResult {
    use board_core::{AgentLookup, BoardRole, BoardWatchLevel};
    use board_store::write_scope::{Target, run as scoped};

    let (workspace, left) = workspace(new)?;
    let right = PgStore::open(
        &workspace.runtime,
        NoTls,
        &workspace.schema,
        Some(left.store_id()),
    )?;
    run(async {
        let owner = agent(&left, "pool-owner").await?;
        let admin = agent(&left, "pool-second-admin").await?;
        let mut watcher = agent(&left, "pool-watcher").await?;
        let board = store_board(&left, &owner, "pool-members").await?;
        let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
        let admin_id = admin.actor.id().ok_or(StoreError::Unauthorized)?;
        let watcher_id = watcher.actor.id().ok_or(StoreError::Unauthorized)?;
        left.add_member(
            &owner,
            board,
            AgentLookup::Id(admin_id),
            Some(BoardRole::Admin),
        )
        .await?;
        left.add_member(&owner, board, AgentLookup::Id(watcher_id), None)
            .await?;
        let (a, b) = tokio::join!(
            left.set_member_role(&owner, board, AgentLookup::Id(owner_id), BoardRole::Member),
            right.set_member_role(&admin, board, AgentLookup::Id(admin_id), BoardRole::Member),
        );
        let winner = match (a, b) {
            (
                Ok(changed),
                Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied })),
            ) if denied == board => {
                assert_eq!(changed.events.len(), 1);
                &admin
            }
            (
                Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied })),
                Ok(changed),
            ) if denied == board => {
                assert_eq!(changed.events.len(), 1);
                &owner
            }
            results => return Err(format!("unexpected role race: {results:?}").into()),
        };
        watcher.idempotency = Some(Idempotency {
            key: IdempotencyKey::parse("watch-once")?,
            method: "watch_board".into(),
            fingerprint: Fingerprint::from_bytes([26; 32]),
        });
        left.set_admin_grants_only(true);
        right.set_admin_grants_only(true);
        let target = || Target::Board(BoardRef::Id(board));
        let before = right.head().await?;
        let (one, two) = tokio::join!(
            scoped(
                watcher_id,
                "watch_board",
                target(),
                left.watch_board(&watcher, board, BoardWatchLevel::All)
            ),
            scoped(
                watcher_id,
                "watch_board",
                target(),
                right.watch_board(&watcher, board, BoardWatchLevel::All)
            ),
        );
        let (one, two) = (one?, two?);
        assert_ne!(one.replayed, two.replayed);
        assert_eq!(one.cursor, two.cursor);
        assert_eq!(one.value, two.value);
        let persisted = right
            .events_after(&before, &EventFilter::default(), 5)
            .await?;
        assert_eq!(persisted.len(), 1);
        assert!(matches!(
            &persisted[0].body,
            EventBody::BoardWatchChanged {
                level: Some(BoardWatchLevel::All),
                ..
            }
        ));
        let unkeyed = WriteCtx {
            idempotency: None,
            ..watcher.clone()
        };
        let unwatched = scoped(
            watcher_id,
            "unwatch_board",
            target(),
            right.unwatch_board(&unkeyed, board),
        )
        .await?;
        assert!(matches!(
            &unwatched.events[0].body,
            EventBody::BoardWatchChanged { level: None, .. }
        ));
        assert_eq!(
            scoped(
                watcher_id,
                "unwatch_board",
                target(),
                left.unwatch_board(&unkeyed, board)
            )
            .await?
            .events,
            Vec::new()
        );
        scoped(
            watcher_id,
            "watch_board",
            target(),
            left.watch_board(&unkeyed, board, BoardWatchLevel::None),
        )
        .await?;
        let winner_id = winner.actor.id().ok_or(StoreError::Unauthorized)?;
        scoped(
            winner_id,
            "remove_member",
            Target::AdminBoard(BoardRef::Id(board)),
            left.remove_member(winner, board, AgentLookup::Id(watcher_id), false),
        )
        .await?;
        let replay = scoped(
            watcher_id,
            "watch_board",
            target(),
            right.watch_board(&watcher, board, BoardWatchLevel::All),
        )
        .await;
        expect!(replay, Err(StoreError::NotFound { what: "board" }));
        let hidden = right
            .list_members_scoped(board, PageRequest::first(), Some(watcher_id))
            .await;
        expect!(hidden, Err(StoreError::NotFound { what: "board" }));
        assert_eq!(
            right
                .list_board_watches(watcher_id, PageRequest::first())
                .await?
                .items,
            Vec::new()
        );
        Ok(())
    })
}

/// A hosted history scan past events on five boards outside the reader's
/// grants stops at its stop time, or when a statement ends at its limit,
/// with the visible events and a private token. The token resumes past
/// the hidden run to the older visible event and serves only its member
/// and read; under the page budget of a lease, a stopped scan delivers
/// its page. One member's tokens keep another's, and one position keeps
/// one token. The expiry markers of three waits count an unreadable card,
/// a refused text and a failed marker, and the fourth wait is marked.
#[rustfmt::skip]
pub fn hosted_scans_resume_past_hidden_events(new: NewFixture<'_>) -> TestResult {
    use super::ops::items::{Finish, Scan, Scans, history, mark_expired_waits, visible};
    let (workspace, store) = workspace(new)?;
    let (expiring, waits) = run(async {
        let (owner, reader) = (agent(&store, "scan-owner").await?, agent(&store, "scan-reader-x").await?);
        let (oid, rid) = (owner.actor.id().ok_or("id")?, reader.actor.id().ok_or("id")?);
        let a = store.create_board(&owner, board("scan-a")?).await?.value.board.id;
        store.add_member(&owner, a, board_core::AgentLookup::Id(rid), None).await?;
        let task = |board| -> Result<board_core::input::NewItem, Box<dyn Error>> {
            Ok(serde_json::from_value(serde_json::json!({ "board": board, "kind": "task", "title": "t", "creator_level": "none" }))?)
        };
        let item = store.create_item(&owner, task(a)?, None).await?.value.item.id;
        for slug in ["scan-c0", "scan-c1", "scan-c2", "scan-c3", "scan-c4"] {
            let hidden = store.create_board(&owner, board(slug)?).await?.value.board.id;
            let other = store.create_item(&owner, task(hidden)?, None).await?.value.item.id;
            store.relate_items(&owner, item, other).await?;
        }
        let scan = |member, stop| Scan { member, scans: Arc::clone(&store.scans), stop, done: Arc::default() };
        let read = |member, page: PageRequest| {
            let scan = scan(member, Instant::now());
            store.read(move |c, s| history(c, s, (item, None, true, Some(scan)), &page))
        };
        let (mut page, mut seen, mut stops) = (PageRequest { limit: 1, after: None }, Vec::new(), 0);
        loop {
            let found = read(rid, page.clone()).await?;
            seen.extend(found.items.iter().map(|e| e.body.kind()));
            let Some(next) = found.next else { break };
            if next.0.starts_with("\"scan:") {
                stops += 1;
                let other = read(oid, PageRequest { after: Some(next.clone()), ..page.clone() }).await;
                expect!(other, Err(StoreError::SnapshotRequired));
            }
            page.after = Some(next);
        }
        assert!(stops >= 4, "{stops}");
        assert_eq!(seen, [board_core::EventKind::ItemCreated]);
        let events = store.item_history_newest_first(item, None, PageRequest { limit: 100, after: None }).await?.items;
        let (batch, last, cursor) = (events[..2].to_vec(), events[1].seq.0, store.head().await?);
        // Past progress, a statement canceled at the stop time and a call
        // that outlasts the read's budget deliver the page so far; a read
        // whose transaction outlasts the budget delivers its last page.
        for mode in 0..3 {
            let batch = batch.clone();
            let page = store.scanned(rid, move |c, _, scan| {
                let finish: Finish = Arc::new(move |items, at: Option<u64>| Ok(board_core::Page { items, next: at.map(|at| board_core::PageToken(at.to_string())), cursor }));
                scan.done.lock().map_err(|e| StoreError::Internal(e.to_string()))?.finish = Some(Arc::clone(&finish));
                let (kept, at) = visible(c, (Some(&scan), 1), |c, bound| match (bound, mode) {
                    (None, _) => Ok(batch.clone()),
                    (Some(_), 0) => c.exec("SELECT pg_sleep(5)", &[]).map(|_| Vec::new()),
                    (Some(_), 1) => {
                        thread::sleep(Duration::from_secs(1));
                        Ok(Vec::new())
                    }
                    (Some(_), _) => Ok(Vec::new()),
                })?;
                if mode == 2 {
                    thread::sleep(Duration::from_secs(1));
                }
                finish(kept, at)
            }).await?;
            let next = (mode < 2).then(|| board_core::PageToken(last.to_string()));
            assert!(page.items.is_empty() && page.next == next, "{mode} {page:?}");
        }
        let (scans, position) = (Scans::default(), |n: u64| board_core::PageToken(n.to_string()));
        let token = scans.issue(rid, "read".into(), position(0))?;
        assert_eq!(scans.issue(rid, "read".into(), position(0))?, token);
        (0..200).try_for_each(|n| scans.issue(oid, "read".into(), position(n)).map(drop))?;
        let resumed = scans.resolve(rid, "read", &PageRequest { limit: 1, after: Some(token) })?;
        assert_eq!(resumed.after, Some(position(0)));
        // A scan past 40 batches of hidden events keeps the member's other
        // tokens: it makes a token for the page that it returns only.
        let held = store.scans.issue(rid, "other".into(), position(1))?;
        let hidden = store.create_board(&owner, board("scan-h")?).await?.value.board.id;
        let far = store.create_item(&owner, task(hidden)?, None).await?.value.item.id;
        for _ in 0..40 {
            store.relate_items(&owner, item, far).await?;
            store.unrelate_items(&owner, item, far).await?;
        }
        let scan = Scan { member: rid, scans: Arc::clone(&store.scans), stop: Instant::now() + Duration::from_secs(60), done: Arc::default() };
        let all = store.read(move |c, s| history(c, s, (item, None, true, Some(scan)), &PageRequest { limit: 1, after: None })).await?;
        assert!(all.items.len() == 1 && all.next.is_none(), "{all:?}");
        store.scans.resolve(rid, "other", &PageRequest { limit: 1, after: Some(held) })?;
        let mut waits = Vec::new();
        for _ in 0..4 {
            let item = store.create_item(&owner, task(a)?, None).await?.value.item.id;
            let wait = serde_json::json!({ "agent": rid, "question": "q" });
            store.set_waiting(&owner, item, serde_json::from_value(wait)?, board_core::input::Precondition::default()).await?;
            waits.push(item.to_string());
        }
        Ok((rid, waits))
    })?;
    let (schema, token) = (&workspace.schema, format!("bat_{}", "a".repeat(52)));
    workspace.admin.connect(NoTls)?.batch_execute(&format!("UPDATE {schema}.items SET card='{{' WHERE id='{}'; \
        UPDATE {schema}.items SET card=replace(card,'\"title\":\"t\"','\"title\":\"{token}\"') WHERE id='{}'; \
        CREATE FUNCTION {schema}.fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.data LIKE '%{}%' THEN \
        RAISE EXCEPTION 'fault'; END IF; RETURN NEW; END $$; \
        CREATE TRIGGER fault BEFORE INSERT ON {schema}.events FOR EACH ROW EXECUTE FUNCTION {schema}.fault()", waits[0], waits[1], waits[2]))?;
    run(async {
        let marked = store.write(&admin(3), expiring, mark_expired_waits).await?;
        assert_eq!(marked.value, [1, 1, 1]);
        assert_eq!(marked.events.iter().map(|e| e.item.map(|i| i.to_string())).collect::<Vec<_>>(), [Some(waits[3].clone())]);
        Ok(())
    })
}

/// A hosted scan that its caller finishes from the progress it published,
/// while its worker stops at another position, issues one token: the
/// caller's token is in the member's 32 slots after 31 more, and the worker
/// returns `QueryBudget`. When the worker finishes first, the caller gets no
/// page and the member holds the token of the worker.
#[rustfmt::skip]
pub fn hosted_scan_issues_one_token(new: NewFixture<'_>) -> TestResult {
    use super::ops::items::{Finish, Scan, scanned};
    let (_workspace, store) = workspace(new)?;
    let limit = Duration::from_secs(10);
    run(async {
        tokio::time::timeout(Duration::from_secs(12), async {
            let owner = agent(&store, "one-token-owner").await?;
            for reverse in [false, true] {
                let reader = agent(&store, &format!("one-token-reader-{reverse}")).await?;
                let rid = reader.actor.id().ok_or("id")?;
                let board = store.create_board(&owner, board(&format!("one-token-{reverse}"))?).await?.value.board.id;
                // Four events on a board that the reader does not hold.
                let mut outside = Vec::new();
                for n in 0..4 {
                    let new = serde_json::json!({ "board": board, "kind": "task", "title": format!("t{n}"), "creator_level": "none" });
                    outside.push((*store.create_item(&owner, serde_json::from_value(new)?, None).await?.events[0]).clone());
                }
                let (scans, cursor) = (Arc::clone(&store.scans), store.head().await?);
                let finish: Finish = Arc::new(move |items, at: Option<u64>| {
                    let next = at.map(|at| scans.issue(rid, "read".into(), board_core::PageToken(at.to_string()))).transpose()?;
                    Ok(board_core::Page { items, next, cursor })
                });
                let scan = Scan { member: rid, scans: Arc::clone(&store.scans), stop: Instant::now() + Duration::from_secs(60), done: Arc::default() };
                let done = Arc::clone(&scan.done);
                let ((started, caller_turn), (go, worker_turn)) = (mpsc::channel::<()>(), mpsc::channel::<()>());
                let mut batches = 0;
                // The worker reads two events of the other board and
                // publishes its progress. In its second read it waits for the caller, then
                // reads two more; its third read ends at the time limit.
                let worker = store.read(move |c, _| scanned(c, (Some(&scan), 1), |_, _| {
                    batches += 1;
                    match batches {
                        1 => Ok(outside[..2].to_vec()),
                        2 => {
                            if !reverse {
                                started.send(()).map_err(|e| StoreError::Internal(e.to_string()))?;
                                worker_turn.recv_timeout(limit).map_err(|e| StoreError::Internal(e.to_string()))?;
                            }
                            Ok(outside[2..].to_vec())
                        }
                        _ => Err(StoreError::QueryBudget(String::new())),
                    }
                }, &finish));
                let caller = async {
                    if !reverse {
                        caller_turn.recv_timeout(limit)?;
                    }
                    let page = done.lock().map_err(|e| StoreError::Internal(e.to_string()))?.page();
                    if !reverse {
                        go.send(())?;
                    }
                    Ok::<_, Box<dyn Error>>(page.transpose()?)
                };
                let (worker, caller) = if reverse {
                    (worker.await, caller.await)
                } else {
                    tokio::join!(worker, caller)
                };
                let caller = caller?;
                let token = if reverse {
                    assert!(caller.is_none(), "{caller:?}");
                    worker?.next.ok_or("the worker has no token")?
                } else {
                    expect!(worker, Err(StoreError::QueryBudget(_)));
                    caller.ok_or("no progress")?.next.ok_or("the caller has no token")?
                };
                for n in 0..31 {
                    store.scans.issue(rid, "other".into(), board_core::PageToken(n.to_string()))?;
                }
                store.scans.resolve(rid, "read", &PageRequest { limit: 1, after: Some(token) })?;
            }
            Ok(())
        }).await?
    })
}

/// An expiry marker whose delivery fails late rolls back to its
/// savepoint, and the write publishes none of its staged events. The
/// wait whose notice fails after its inbox event is staged is skipped
/// as a failed marker; the other wait is marked. The inbox events that
/// the feed carries equal the rows that the commit made.
#[rustfmt::skip]
pub fn expiry_marker_rollback_publishes_nothing(new: NewFixture<'_>) -> TestResult {
    use super::ops::items::mark_expired_waits;
    let (workspace, store) = workspace(new)?;
    let (owner_id, target, items) = run(async {
        let (owner, reader) = (agent(&store, "marker-owner").await?, agent(&store, "marker-target-x").await?);
        let (oid, tid) = (owner.actor.id().ok_or("id")?, reader.actor.id().ok_or("id")?);
        let board_id = store.create_board(&owner, board("marker-a")?).await?.value.board.id;
        store.add_member(&owner, board_id, board_core::AgentLookup::Id(tid), None).await?;
        let mut items = Vec::new();
        for _ in 0..2 {
            let new = serde_json::json!({ "board": board_id, "kind": "task", "title": "t", "creator_level": "none" });
            let item = store.create_item(&owner, serde_json::from_value(new)?, None).await?.value.item.id;
            let wait = serde_json::json!({ "agent": tid, "question": "q" });
            store.set_waiting(&owner, item, serde_json::from_value(wait)?, board_core::input::Precondition::default()).await?;
            items.push(item.to_string());
        }
        Ok((oid, tid, items))
    })?;
    let schema = &workspace.schema;
    let mut db = workspace.admin.connect(NoTls)?;
    let rows = |db: &mut postgres::Client| -> Result<i64, Box<dyn Error>> {
        let sql = format!("SELECT count(*) FROM {schema}.inbox_events WHERE recipient='{owner_id}'");
        Ok(db.query_one(&sql, &[])?.get(0))
    };
    let before = rows(&mut db)?;
    // The last statement of a stored notice fails for the first item, after
    // the notice staged its inbox event.
    db.batch_execute(&format!("CREATE FUNCTION {schema}.late_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
        RAISE EXCEPTION 'late fault'; END $$; \
        CREATE TRIGGER late_fault BEFORE UPDATE ON {schema}.messages FOR EACH ROW WHEN (NEW.item = '{}') \
        EXECUTE FUNCTION {schema}.late_fault()", items[0]))?;
    let mut feed = store.inbox_feed.subscribe();
    let marked = run(async { Ok(store.write(&admin(3), target, mark_expired_waits).await?) })?;
    assert_eq!(marked.value, [0, 0, 1], "one marker fails, one is written");
    assert_eq!(marked.events.iter().map(|e| e.item.map(|i| i.to_string())).collect::<Vec<_>>(), [Some(items[1].clone())]);
    let mut published = 0;
    while let Ok(message) = feed.try_recv() {
        let board_store::FeedMessage::Event(event) = message else {
            return Err("expected a committed notice".into());
        };
        published += usize::from(event.recipient == owner_id);
    }
    assert_eq!(rows(&mut db)? - before, 1, "the commit keeps one notice");
    assert_eq!(published, 1, "the feed carries the committed notice only");
    Ok(())
}
