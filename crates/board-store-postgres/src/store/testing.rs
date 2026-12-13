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

use super::{PgStore, READERS, Slot, check_in, pool};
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
        f.write_str(&self.schema)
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

pub fn token_rotation_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::token_rotation_contract)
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
        let mut locker = workspace.admin.connect(NoTls)?;
        let blocker: i32 = locker
            .query_one("SELECT pg_backend_pid()", &[])?
            .try_get(0)?;
        let role = workspace.runtime.get_user().ok_or("no runtime user")?;
        Ok(Self {
            locker: Arc::new(Mutex::new(locker)),
            observer: Arc::new(Mutex::new(workspace.admin.connect(NoTls)?)),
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

    /// Holds the workspace write lock until `expiry` passes while `write`
    /// waits for it. The blocking clients stay with `self` and drop outside
    /// the runtime.
    async fn hold_through_expiry<T>(
        &self,
        expiry: Timestamp,
        write: impl Future<Output = T>,
    ) -> Result<T, Box<dyn Error>> {
        use std::time::Duration;

        assert!(as_admin(&self.locker, self.lock.clone()).await?);
        let (written, unlocked) = tokio::join!(write, async {
            let waited = tokio::time::timeout(Duration::from_secs(2), async {
                while !as_admin(&self.observer, self.waiting.clone()).await? {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let observed = Timestamp::now();
                if observed >= expiry {
                    return Err("delegate expires before the lock wait is observed".into());
                }
                Ok::<_, Box<dyn Error>>(observed)
            })
            .await;
            if let Ok(Ok(observed)) = &waited {
                let remaining = u64::try_from(expiry.0 - observed.0)?;
                tokio::time::sleep(Duration::from_millis(remaining + 1)).await;
            }
            let unlocked = as_admin(&self.locker, "ROLLBACK".into()).await;
            waited??;
            assert!(
                Timestamp::now() >= expiry,
                "delegate expires during the lock wait"
            );
            unlocked
        });
        unlocked?;
        Ok(written)
    }
}

/// Registers a delegate of `parent` whose credential expires in about
/// three seconds.
async fn register_delegate_near_expiry(
    store: &PgStore,
    parent: board_core::AgentId,
    digest: TokenDigest,
) -> Result<board_core::Agent, Box<dyn Error>> {
    Ok(store
        .register_agent(
            &admin(Timestamp::now().0 - 57_000),
            NewAgent {
                name: AgentName::parse("queued-delegate")?,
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

/// A queued delegate write checks credential expiry under the workspace lock.
pub fn queued_delegate_write_checks_expiry(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let blocker = WorkspaceWriteBlocker::new(&workspace)?;
    run(async {
        let parent = agent(&store, "expiry-parent").await?;
        let parent_id = parent.actor.id().ok_or(StoreError::Unauthorized)?;
        let digest = TokenDigest::new([81; 32]);
        let delegate = register_delegate_near_expiry(&store, parent_id, digest).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        let before = store.head().await?;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&delegate).into(),
                token_digest: digest,
            },
            ..admin(Timestamp::now().0)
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
            .hold_through_expiry(expiry, store.update_agent(&ctx, delegate.id, patch))
            .await?;
        expect!(written, Err(StoreError::Unauthorized));
        assert_eq!(store.head().await?, before);
        let current = store
            .get_agent(&board_core::AgentLookup::Id(delegate.id))
            .await?;
        assert_eq!(current, delegate);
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
            register_delegate_near_expiry(&store, owner_id, TokenDigest::new([82; 32])).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        owner.now = Timestamp::now();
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
            register_delegate_near_expiry(&store, owner_id, TokenDigest::new([84; 32])).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        owner.now = Timestamp::now();
        let local = admin(Timestamp::now().0);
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
            .hold_through_expiry(expiry, async {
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
        let delegate = register_delegate_near_expiry(&store, parent_id, digest).await?;
        let expiry = delegate.expires_at.ok_or("delegate expiry missing")?;
        let delegate_ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: (&delegate).into(),
                token_digest: digest,
            },
            now: Timestamp::now(),
            idempotency: None,
            surface: None,
        };
        let board = store_board(&store, &delegate_ctx, "queued-sole-admin").await?;
        store.join_board(&member, board).await?;
        let before = store.list_members(board, PageRequest::first()).await?;
        let local = admin(Timestamp::now().0);
        let removed = blocker
            .hold_through_expiry(
                expiry,
                store.remove_member(&local, board, AgentLookup::Id(delegate.id), false),
            )
            .await?;
        expect!(removed, Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied })) if *denied == board);
        assert_eq!(
            store.list_members(board, PageRequest::first()).await?,
            before
        );
        let swept = store.expire_agents(&admin(Timestamp::now().0), 10).await?;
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
        expect!(plain, Err(StoreError::Unavailable(_)));
        let budgeted = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(budgeted, Err(StoreError::Unavailable(_)));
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
        let _held = store.hold_query_permits().await?;
        let busy = store.events_after_budgeted(&start, &filter, 10).await;
        expect!(busy, Err(StoreError::QueryBusy(_)));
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
    // `agent` derives the digest from the name length (17): no byte list either.
    assert!(
        !text.contains(&format!("{:?}", [17_u8; 32].as_slice())),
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
/// changes the order of the host attempts (no server needed).
pub fn host_lists_follow_the_driver_rules(_new: NewFixture<'_>) -> TestResult {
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
    Ok(())
}

/// Pipes `client` to `endpoint` both ways, on two threads. While `hold` is
/// set, what the client sends waits in the proxy and the socket stays open.
fn forward(
    client: std::net::TcpStream,
    endpoint: &Endpoint,
    hold: Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    fn pipe<S: std::io::Read + std::io::Write + Send + 'static>(
        client: std::net::TcpStream,
        (mut to_server, mut from_server): (S, S),
        hold: Arc<std::sync::atomic::AtomicBool>,
        close: fn(&S) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let (mut from_client, mut to_client) = (client.try_clone()?, client);
        std::thread::spawn(move || -> std::io::Result<()> {
            let mut buffer = [0; 8192];
            loop {
                let read = std::io::Read::read(&mut from_client, &mut buffer)?;
                while hold.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if read == 0 {
                    // The server ends the session, also after an abort.
                    return close(&to_server);
                }
                to_server.write_all(&buffer[..read])?;
            }
        });
        std::thread::spawn(move || std::io::copy(&mut from_server, &mut to_client));
        Ok(())
    }
    match endpoint {
        Endpoint::Tcp(host, port) => {
            let server = std::net::TcpStream::connect((host.as_str(), *port))?;
            let close = |server: &std::net::TcpStream| server.shutdown(std::net::Shutdown::Write);
            pipe(client, (server.try_clone()?, server), hold, close)
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let server = std::os::unix::net::UnixStream::connect(path)?;
            let close = |server: &std::os::unix::net::UnixStream| {
                server.shutdown(std::net::Shutdown::Write)
            };
            pipe(client, (server.try_clone()?, server), hold, close)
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

/// A local TCP proxy to the fixture server. Once `stall` is set, it accepts
/// and never answers (`held` keeps those sockets). `holds[i]` holds what
/// connection `i` sends (see [`forward`]).
struct Proxy {
    port: u16,
    stall: Arc<std::sync::atomic::AtomicBool>,
    accepted: Arc<std::sync::atomic::AtomicUsize>,
    held: Arc<Mutex<Vec<std::net::TcpStream>>>,
    holds: Arc<Mutex<Vec<Arc<std::sync::atomic::AtomicBool>>>>,
}

impl Proxy {
    /// Listens on `ip`, any port.
    fn start(workspace: &Fixture, ip: std::net::IpAddr) -> Result<Self, Box<dyn Error>> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
        let listener = std::net::TcpListener::bind((ip, 0))?;
        let proxy = Self {
            port: listener.local_addr()?.port(),
            stall: Arc::new(AtomicBool::new(false)),
            accepted: Arc::new(AtomicUsize::new(0)),
            held: Arc::new(Mutex::new(Vec::new())),
            holds: Arc::new(Mutex::new(Vec::new())),
        };
        let (stall, accepted, held, holds) = (
            Arc::clone(&proxy.stall),
            Arc::clone(&proxy.accepted),
            Arc::clone(&proxy.held),
            Arc::clone(&proxy.holds),
        );
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                accepted.fetch_add(1, Ordering::SeqCst);
                let hold = Arc::new(AtomicBool::new(false));
                holds
                    .lock()
                    .map(|mut holds| holds.push(Arc::clone(&hold)))
                    .ok();
                if stall.load(Ordering::SeqCst) {
                    held.lock().map(|mut held| held.push(client)).ok();
                    continue;
                }
                let _ = forward(client, &server, hold);
            }
        });
        Ok(proxy)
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
        flag.store(hold, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// A session that comes back after the store is dropped (a read or a
/// reconnect that outlives it) closes, and never stays in the pool.
pub fn sessions_close_after_the_store(new: NewFixture<'_>) -> TestResult {
    let (workspace, store) = workspace(new)?;
    let mut admin = workspace.admin.connect(NoTls)?;
    // Idle readers, and a reconnect still in flight when the store is
    // dropped: its checks wait on a lock of `meta` until after the drop.
    let idle = std::mem::replace(&mut pool(&store.readers)?.slots, [Slot::Empty].into());
    let schema = &workspace.schema;
    admin.batch_execute(&format!(
        "BEGIN; LOCK TABLE ONLY {schema}.meta IN ACCESS EXCLUSIVE MODE"
    ))?;
    let start = board_core::Cursor::start(store.store_id());
    let polled = run(async {
        Ok(store
            .events_after_budgeted(&start, &EventFilter::default(), 10)
            .await)
    })?;
    expect!(polled, Err(StoreError::QueryBudget(_)));
    pool(&store.readers)?.slots.extend(idle);
    let readers = Arc::clone(&store.readers);
    let (reconnect, store_id) = (Arc::clone(&store.reconnect), store.store_id);
    drop(store);
    admin.batch_execute("ROLLBACK")?;
    let (client, _) = reconnect.open.as_ref()(Some(store_id), Some(reconnect.attempt))?;
    check_in(&readers, Slot::Live(Box::new(client)))?;
    assert!(
        pool(&readers)?.slots.is_empty(),
        "a session stayed in the pool of a dropped store"
    );
    // No runtime session stays open: the writer, the readers, the late ones.
    let role = format!("{}_rt", workspace.schema);
    let count = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1";
    let mut open = -1;
    for _ in 0..50 {
        open = admin.query_one(count, &[&role])?.get::<_, i64>(0);
        if open == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(open, 0, "runtime sessions stayed open after the drop");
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
        Ok(())
    })
}

/// A warm reader whose server stops answering ends with its poll's budget,
/// so its permits come back. A reconnect to a server that accepts and never
/// answers: the budgeted poll ends at its budget with its permits back at
/// once, the next poll reconnects another empty slot, more stalled attempts
/// than reader slots each end at their own deadline, a read then reconnects
/// to the healthy server, and a host (or one address of a host name) that
/// never answers leaves time for the next one.
pub fn stalled_reconnect_frees_the_poll(new: NewFixture<'_>) -> TestResult {
    use std::{net::TcpListener, sync::atomic::Ordering};
    let workspace = new()?;
    let loopback = std::net::Ipv4Addr::LOCALHOST.into();
    let proxy = Proxy::start(&workspace, loopback)?;
    let (port, stall, accepted, held) = (proxy.port, &proxy.stall, &proxy.accepted, &proxy.held);
    // Each reconnect attempt ends at 1.5 s, past the 500 ms poll budget.
    let proxied = proxy.config(
        &workspace,
        "127.0.0.1",
        std::time::Duration::from_millis(1500),
    );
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
        assert_eq!(accepted.load(Ordering::SeqCst), before + 2);
        // Polls reconnect at most two slots; an ordinary read still can.
        let third = store.events_after_budgeted(&start, &filter, 10).await;
        assert!(third.is_err() && accepted.load(Ordering::SeqCst) == before + 2);
        assert!(store.head().await.is_err());
        assert_eq!(accepted.load(Ordering::SeqCst), before + 3);
        // More stalled attempts than reader slots, each after the last one's
        // deadline: each one ends there and frees its thread and socket.
        let pause = std::time::Duration::from_millis(1600);
        for attempt in 4..=READERS + 3 {
            tokio::time::sleep(pause).await;
            let stalled = store.events_after_budgeted(&start, &filter, 10).await;
            expect!(stalled, Err(StoreError::QueryBudget(_)));
            assert_eq!(accepted.load(Ordering::SeqCst), before + attempt);
        }
        // Once the server answers again, the next read opens a healthy reader.
        stall.store(false, Ordering::SeqCst);
        tokio::time::sleep(pause).await;
        store.head().await?;
        assert_eq!(accepted.load(Ordering::SeqCst), before + READERS + 4);
        Ok(())
    });
    result?;
    // Each stalled attempt closed its socket at its deadline: after what
    // it sent, the proxy's end reads the end of the stream.
    for socket in held.lock().map_err(|e| e.to_string())?.iter_mut() {
        socket.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        while std::io::Read::read(socket, &mut [0; 512])? > 0 {}
    }
    held.lock().map(|mut held| held.clear()).ok();
    // A first host that never answers (a listener that never accepts).
    let dead = TcpListener::bind("127.0.0.1:0")?;
    let mut failover = Config::new();
    failover.host("127.0.0.1").port(dead.local_addr()?.port());
    failover.host("127.0.0.1").port(port);
    failover.connect_timeout(std::time::Duration::from_secs(1));
    failover.user(workspace.runtime.get_user().unwrap_or_default());
    failover.dbname(workspace.runtime.get_dbname().unwrap_or("postgres"));
    if let Some(password) = workspace.runtime.get_password() {
        failover.password(password);
    }
    PgStore::open(&failover, NoTls, &workspace.schema, None)?;
    // One host name with two addresses (`localhost` where it has two): the
    // first never answers, the second is a proxy.
    let ips: Vec<std::net::IpAddr> = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", 0))?
        .map(|addr| addr.ip())
        .collect();
    if let [first, second, ..] = ips[..]
        && first != second
    {
        let live = Proxy::start(&workspace, second)?;
        let _dead = TcpListener::bind((first, live.port))?;
        let named = live.config(&workspace, "localhost", std::time::Duration::from_secs(1));
        PgStore::open(&named, NoTls, &workspace.schema, None)?;
    }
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
    let admin = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let locker = Arc::new(Mutex::new(workspace.admin.connect(NoTls)?));
    let limit = format!("ALTER ROLE {role} CONNECTION LIMIT {}", READERS + 1);
    workspace.admin.connect(NoTls)?.batch_execute(&limit)?;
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
        // The reply waits for the health check (2 s), not for a graceful close.
        let replied = canceled.elapsed();
        assert!(replied < std::time::Duration::from_secs(4), "{replied:?}");
        as_admin(&locker, "ROLLBACK".into()).await?;
        proxy.hold(0, false)?;
        // The next write opens a new session at once: the server can still
        // hold the old one for a moment.
        store.create_board(&ctx, board("after")?).await?;
        Ok(())
    })
}

/// A keyed hosted result is stored as `hosted:` and its JSON ledger. A
/// reader that decodes the column as JSON (an older build, or the
/// non-hosted lookup) refuses it, and the hosted replay refuses a result
/// stored without a proof.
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
        assert!(update(hosted).await?.replayed, "no hosted replay");
        let refused = update(plain).await;
        expect!(refused, Err(StoreError::NotFound { .. }));
        store.set_grants_only(false);
        Ok(())
    })?;
    // The plain lookup and replay refuse the stored form, and a bare JSON
    // ledger (as an older build stored it) too.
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
    let text: String = workspace.admin.connect(NoTls)?.query_one(&sql, &[])?.get(0);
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
    workspace.admin.connect(NoTls)?.batch_execute(&bare)?;
    plain_readers()
}

pub fn agents_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::agents_contract)
}

pub fn shared_board_members_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::shared_board_members_contract)
}

pub fn write_time_expiry_contract(new: NewFixture<'_>) -> TestResult {
    conformance_case(new, conformance::write_time_expiry_contract)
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
