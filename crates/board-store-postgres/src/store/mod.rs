//! The PostgreSQL `Store`: one writer thread and five read-only connections,
//! the SQLite store's shape, each with the search path `pg_catalog, pg_temp`.

pub(crate) mod client;
mod db;
mod delivery;
mod favorites;
mod gaps;
mod hosted;
mod inbox;
mod notify;
mod ops;
mod store_impl;
#[cfg(feature = "pg-tests")]
#[doc(hidden)]
pub mod testing;
mod watches;

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::lock::WriteFence;

use board_core::{BoardId, Cursor, Event, StoreId};
use board_store::{FeedMessage, StoreError, WriteCtx, Written};
use postgres::{
    Config, IsolationLevel, Socket,
    tls::{MakeTlsConnect, TlsConnect},
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};

use self::client::PgClient;
use crate::migrate::check_server_settings;
#[cfg(feature = "pg-tests")]
use crate::open::logs_no_bind_values;
use crate::open::{LOG_SETTINGS, RuntimeOpenError, SetupError, Sql, logging_is_safe, validate};
pub(crate) use db::{Conn, Mutation};

pub(crate) type Result<T, E = StoreError> = std::result::Result<T, E>;

/// The read connections of the pool.
const READERS: usize = 5;
/// The read connections that budgeted reads can hold at one time, so
/// polling never takes every reader (as in the SQLite store).
const QUERY_READERS: usize = 2;
/// The tries of one write when PostgreSQL reports a serialization failure
/// or a deadlock (SQLSTATE 40001 or 40P01).
const WRITE_ATTEMPTS: u32 = 5;
const SEARCH_PATH: &str = "SET search_path TO pg_catalog, pg_temp";
/// The `Unavailable` text of a write that can run again.
const RETRY: &str = "PostgreSQL transaction conflict; retry the request";
/// The `Unavailable` text of a canceled statement (SQLSTATE 57014).
const CANCELED: &str = "PostgreSQL statement canceled";
/// Queued writes share the failure of a recent writer reconnect.
const WRITER_RECONNECT_PAUSE: Duration = Duration::from_millis(250);
const MAX_STATEMENT_MS: u128 = i32::MAX as u128;
/// The deadline of one session reconnect when the configuration sets no
/// `connect_timeout`.
pub(crate) const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long past its deadline a budgeted read's session stays open, so the
/// server's `statement_timeout` ends a slow statement first and the session
/// stays in the pool.
const STALL_GRACE: Duration = Duration::from_millis(250);
/// How long [`PgStore::close`] waits for the reads, the reconnects and
/// the writer to end.
const CLOSE_DEADLINE: Duration = Duration::from_secs(15);
/// The `Unavailable` text of a write that a fence refuses.
const FENCED: &str = "the workspace lock ended; the store runs no more writes";
/// The `Unavailable` text of a close that did not end in time.
const CLOSE_TIMEOUT: &str = "PostgreSQL store did not close in time";

/// A committed write: its value as JSON and its events.
struct Outcome {
    erasure: Option<board_store::ErasureSource>,
    value: serde_json::Value,
    events: Vec<Arc<Event>>,
    inbox_events: Vec<Arc<board_core::InboxEvent>>,
    cursor: Cursor,
    inbox_cursor: Option<Cursor>,
    replayed: bool,
    checkpoint: bool,
    generation: u64,
}

impl Outcome {
    fn seq(&self) -> Option<board_core::Seq> {
        self.events.last().map(|event| event.seq)
    }
}

enum JobError {
    Known(StoreError),
    Uncertain,
}

impl From<StoreError> for JobError {
    fn from(error: StoreError) -> Self {
        Self::Known(error)
    }
}

type Work = Box<dyn FnOnce(&mut PgClient, &Recovery) -> Result<Outcome, JobError> + Send>;

struct Recovery {
    issued: AtomicU64,
    settled: AtomicU64,
    barrier: Mutex<Option<(Instant, StoreError)>>,
}

impl Recovery {
    fn pending(&self) -> bool {
        self.issued.load(Ordering::SeqCst) > self.settled.load(Ordering::SeqCst)
    }

    fn recent_failure(&self) -> Option<StoreError> {
        if !self.pending() {
            return None;
        }
        let barrier = self.barrier.try_lock().ok()?;
        let (retry_at, error) = barrier.as_ref()?;
        (Instant::now() < *retry_at).then(|| error.clone())
    }

    /// Each barrier covers only the generations observed before it began.
    fn settle(
        &self,
        client: &mut PgClient,
        schema: &str,
        store_id: StoreId,
        deadline: Option<Instant>,
    ) -> Result<(), (StoreError, bool)> {
        if !self.pending() {
            return Ok(());
        }
        let mut failure = self
            .barrier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut issued = self.issued.load(Ordering::SeqCst);
        if issued <= self.settled.load(Ordering::SeqCst) {
            return Ok(());
        }
        let now = Instant::now();
        if let Some((retry_at, error)) = failure.as_ref()
            && now < *retry_at
        {
            return Err((error.clone(), true));
        }
        let limit = deadline.unwrap_or(now + Duration::from_secs(5));
        if now >= limit {
            return Err((StoreError::QueryBudget(String::new()), true));
        }
        client.arm(limit + STALL_GRACE);
        let result = loop {
            if let Err(error) = db::settle_writes(client, schema, store_id, limit) {
                break Err(error);
            }
            self.settled.store(issued, Ordering::SeqCst);
            issued = self.issued.load(Ordering::SeqCst);
            if issued <= self.settled.load(Ordering::SeqCst) {
                break Ok(());
            }
        };
        let reusable = !lost_session(&result, client);
        client.ready();
        if let Err(error) = result {
            *failure = Some((Instant::now() + Duration::from_millis(250), error.clone()));
            return Err((error, reusable && !client.is_closed()));
        }
        *failure = None;
        Ok(())
    }
}

struct Job {
    work: Work,
    reply: oneshot::Sender<Result<Outcome>>,
}

/// Opens one session and validates its workspace. With `Some(id)`, a
/// workspace with another `store_id` is refused.
type Connector = Arc<dyn Fn(Option<StoreId>, Option<Duration>) -> Session + Send + Sync>;
type Session = std::result::Result<(PgClient, StoreId), RuntimeOpenError>;

/// The PostgreSQL implementation of the backend-neutral store contract,
/// bound to one workspace schema and its `store_id`.
pub struct PgStore {
    store_id: StoreId,
    schema: Arc<str>,
    sender: Option<mpsc::Sender<Job>>,
    writer: Option<thread::JoinHandle<()>>,
    feed: broadcast::Sender<FeedMessage<Event>>,
    inbox_feed: broadcast::Sender<FeedMessage<board_core::InboxEvent>>,
    recovery: Arc<Recovery>,
    reconnect: Arc<Reconnect>,
    readers: Arc<Pool>,
    permits: Arc<Semaphore>,
    query_permits: Arc<Semaphore>,
    #[cfg(feature = "pg-tests")]
    test_page_budget: Option<Duration>,
    /// Hosted mode (`Store::set_admin_grants_only`), read by each write job.
    admin_grants_only: Arc<AtomicBool>,
    /// Set on lock loss: the writer runs no more jobs.
    fence: WriteFence,
    test_clock: Arc<AtomicI64>,
    /// The timestamp of the last inbox prune, in milliseconds.
    last_pruned: Arc<AtomicI64>,
    /// The statements of a test store; `None` for every other store.
    capture: Option<Arc<db::Capture>>,
    /// The private positions of hosted event scans.
    scans: Arc<ops::items::Scans>,
    /// Live `watch_visibility` watches, fenced across write commits.
    read_watches: Arc<tokio::sync::Mutex<watches::ReadWatches>>,
    /// Redaction generations for buffered replay readers.
    redaction: Arc<watches::RedactionState>,
}

impl std::fmt::Debug for PgStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStore")
            .field("store_id", &self.store_id)
            .finish_non_exhaustive()
    }
}

/// Whether a session can serve the next statement, checked after any
/// failure: a terminated session can look open until it is used.
fn lost_session<T>(result: &Result<T>, client: &mut PgClient) -> bool {
    result.is_err() && !alive(client)
}

fn alive(client: &mut PgClient) -> bool {
    !client.is_closed() && client.is_valid(Duration::from_secs(2))
}

/// A session that was lost and could not be opened and validated again.
fn lost(error: RuntimeOpenError) -> StoreError {
    match error {
        RuntimeOpenError::Newer { .. }
        | RuntimeOpenError::Older { .. }
        | RuntimeOpenError::VersionUnreadable
        | RuntimeOpenError::SchemaCorrupt => {
            StoreError::SchemaMismatch(format!("PostgreSQL session not restored: {error}"))
        }
        other => StoreError::Unavailable(format!("PostgreSQL session not restored: {other}")),
    }
}

impl PgStore {
    /// Opens with a fresh fence. See [`Self::open_core`].
    pub fn open<T>(
        config: &Config,
        tls: T,
        schema: &str,
        expected: Option<StoreId>,
    ) -> std::result::Result<Self, RuntimeOpenError>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send + Sync,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        Self::open_core(config, tls, schema, expected, WriteFence::new(), 1024)
    }

    /// Opens with the given fence. Blocks: call off Tokio threads.
    pub(crate) fn open_with_fence<T>(
        config: &Config,
        tls: T,
        schema: &str,
        expected: Option<StoreId>,
        fence: WriteFence,
    ) -> std::result::Result<Self, RuntimeOpenError>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send + Sync,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        if !crate::migrate::valid_schema_name(schema) {
            return Err(RuntimeOpenError::InvalidSchemaName);
        }
        if fence
            .identity()
            .is_none_or(|id| id.key != crate::lock::lock_key(schema))
        {
            return Err(RuntimeOpenError::WorkspaceLockMismatch);
        }
        Self::open_core(config, tls, schema, expected, fence, 1024)
    }

    /// Opens with a channel capacity of 1 (tests only).
    #[cfg(feature = "pg-tests")]
    pub(crate) fn open_1<T: MakeTlsConnect<Socket> + Clone + 'static + Send + Sync>(
        config: &Config,
        tls: T,
        schema: &str,
        expected: Option<StoreId>,
    ) -> std::result::Result<Self, RuntimeOpenError>
    where
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        Self::open_core(config, tls, schema, expected, WriteFence::new(), 1)
    }

    /// Forces the next pre-commit watch reader query to fail inside its savepoint (tests only).
    #[cfg(feature = "pg-tests")]
    pub fn fail_next_watch_reader_query(&self) {
        self.redaction.arm_probe(watches::PROBE_FAIL_READERS);
    }

    /// Makes PostgreSQL reject the next watch reader savepoint rollback (tests only).
    #[cfg(feature = "pg-tests")]
    pub fn fail_next_watch_reader_rollback(&self) {
        self.redaction
            .arm_probe(watches::PROBE_WATCH_READER_ROLLBACK);
    }

    /// Forces the next write COMMIT to roll back definitively (tests only).
    #[cfg(feature = "pg-tests")]
    pub fn fail_next_commit_as_rollback(&self) {
        self.redaction.arm_probe(watches::PROBE_ROLLBACK);
    }

    /// Forces the next write COMMIT to commit on PG but return an uncertain error (tests only).
    #[cfg(feature = "pg-tests")]
    pub fn fail_next_commit_as_uncertain(&self) {
        self.redaction.arm_probe(watches::PROBE_UNCERTAIN);
    }

    /// Opens the writer and the readers as the runtime role; each session
    /// passes [`crate::open_runtime`]'s checks with the same `store_id` (with `expected`, that
    /// one), also when it opens again after a loss. Blocks: call it off Tokio
    /// worker threads. Server notices are dropped, never logged.
    fn open_core<T>(
        config: &Config,
        tls: T,
        schema: &str,
        expected: Option<StoreId>,
        fence: WriteFence,
        capacity: usize,
    ) -> std::result::Result<Self, RuntimeOpenError>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send + Sync,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let mut config = config.clone();
        crate::connect::with_keepalives(&mut config);
        let workspace = schema.to_owned();
        let configs = client::async_configs(&config).ok_or(RuntimeOpenError::Database)?;
        // Each lookup, address and setup has `connect_timeout` (or the
        // default); an attempt ends by the sum of them.
        let per_address = config
            .get_connect_timeout()
            .copied()
            .unwrap_or(RECONNECT_TIMEOUT);
        let attempt = client::budget(configs.len(), per_address);
        let connect: Connector = Arc::new(
            move |expected: Option<StoreId>, timeout: Option<Duration>| -> Session {
                let deadline = Instant::now()
                    .checked_add(timeout.unwrap_or(attempt))
                    .ok_or(RuntimeOpenError::Database)?;
                PgClient::connect(
                    &configs,
                    &tls,
                    per_address,
                    deadline,
                    &client::resolve,
                    |client| {
                        // The server must never log bind values (token digests, text). A
                        // budgeted reconnect bounds every statement, `open_runtime` too.
                        let limit = timeout.map_or(String::new(), |t| {
                            format!(
                                "; SET statement_timeout = {}",
                                t.as_millis().clamp(1, MAX_STATEMENT_MS)
                            )
                        });
                        client
                            .batch_execute(&format!(
                                "{SEARCH_PATH}; SET log_parameter_max_length_on_error = 0{limit}"
                            ))
                            .map_err(SetupError::initialize)?;
                        let mut check = client
                            .transaction(IsolationLevel::ReadCommitted, true)
                            .map_err(SetupError::initialize)?;
                        check_server_settings(&mut check)?;
                        let safe = check
                            .query(LOG_SETTINGS, &[])
                            .and_then(|rows| logging_is_safe(&rows))
                            .map_err(SetupError::initialize)?;
                        if !safe {
                            return Err(RuntimeOpenError::ParameterLogging.into());
                        }
                        let store_id = validate(check, &workspace, expected)?;
                        if timeout.is_some() {
                            client
                                .batch_execute("SET statement_timeout TO DEFAULT")
                                .map_err(SetupError::initialize)?;
                        }
                        Ok(store_id)
                    },
                )
            },
        );
        let (writer, store_id) = connect.as_ref()(expected, None)?;
        let readers = (0..READERS)
            .map(|_| {
                connect.as_ref()(Some(store_id), None)
                    .map(|(client, _)| Slot::Live(Box::new(client)))
            })
            .collect::<std::result::Result<VecDeque<_>, _>>()?;
        let (feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (inbox_feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (sender, mut receiver) = mpsc::channel::<Job>(capacity);
        let read_watches: Arc<tokio::sync::Mutex<watches::ReadWatches>> = Arc::default();
        let redaction: Arc<watches::RedactionState> = Arc::default();
        let publisher = feed.clone();
        let private_publisher = inbox_feed.clone();
        let recovery = Arc::new(Recovery {
            issued: AtomicU64::new(1),
            settled: AtomicU64::new(0),
            barrier: Mutex::new(None),
        });
        let generations = Arc::clone(&recovery);
        let reconnect = Arc::clone(&connect);
        let fenced = fence.clone();
        let writer = thread::Builder::new()
            .name("board-postgres-writer".into())
            .spawn(move || {
                let mut writer = Some(writer);
                let mut failed: Option<(Instant, RuntimeOpenError)> = None;
                while let Some(job) = receiver.blocking_recv() {
                    if fenced.is_tripped() {
                        let _ = job.reply.send(Err(StoreError::Unavailable(FENCED.into())));
                        continue;
                    }
                    // A write that lost its session is never run again here:
                    // its commit outcome is unknown. The next job reconnects.
                    let open = writer.take().filter(|client| !client.is_closed());
                    let classify_reconnect = |error: RuntimeOpenError| {
                        if fenced.is_tripped() {
                            Err(StoreError::Unavailable(FENCED.into()))
                        } else {
                            Err(lost(error))
                        }
                    };
                    if let Some((when, error)) = failed
                        && when.elapsed() < WRITER_RECONNECT_PAUSE
                    {
                        let _ = job.reply.send(classify_reconnect(error));
                        continue;
                    }
                    let mut client = match open {
                        Some(client) => client,
                        None => match reconnect.as_ref()(Some(store_id), Some(attempt)) {
                            Ok((client, _)) => {
                                failed = None;
                                client
                            }
                            Err(error) => {
                                failed = Some((Instant::now(), error));
                                let _ = job.reply.send(classify_reconnect(error));
                                continue;
                            }
                        },
                    };
                    let result = match (job.work)(&mut client, &generations) {
                        Ok(outcome) => Ok(outcome),
                        Err(JobError::Known(error)) => Err(error),
                        Err(JobError::Uncertain) => {
                            client.abort();
                            let _ = publisher.send(FeedMessage::Resync);
                            let _ = private_publisher.send(FeedMessage::Resync);
                            let _ = job.reply.send(Err(StoreError::WriteOutcomeUnknown));
                            continue;
                        }
                    };
                    // A lost session closes at once, before the reply, so it
                    // holds no server connection that the reconnect needs.
                    if lost_session(&result, &mut client) {
                        client.abort();
                    } else {
                        writer = Some(client);
                    }
                    if let Ok(outcome) = &result {
                        for event in &outcome.events {
                            let _ = publisher.send(FeedMessage::Event(Arc::clone(event)));
                        }
                        for event in &outcome.inbox_events {
                            let _ = private_publisher.send(FeedMessage::Event(Arc::clone(event)));
                        }
                    }
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|_| RuntimeOpenError::Database)?;
        Ok(Self {
            store_id,
            schema: schema.into(),
            sender: Some(sender),
            writer: Some(writer),
            feed,
            inbox_feed,
            recovery,
            reconnect: Arc::new(Reconnect {
                open: connect,
                attempt,
                running: AtomicUsize::new(0),
                next: AtomicU64::new(0),
            }),
            readers: Arc::new(Mutex::new(Readers {
                slots: readers,
                closed: false,
            })),
            permits: Arc::new(Semaphore::new(READERS)),
            query_permits: Arc::new(Semaphore::new(QUERY_READERS)),
            #[cfg(feature = "pg-tests")]
            test_page_budget: None,
            admin_grants_only: Arc::new(AtomicBool::new(false)),
            fence,
            test_clock: Arc::new(AtomicI64::new(i64::MIN)),
            last_pruned: Arc::new(AtomicI64::new(0)),
            capture: None,
            scans: Arc::default(),
            read_watches,
            redaction,
        })
    }

    #[cfg_attr(
        not(feature = "pg-tests"),
        expect(
            clippy::unused_self,
            reason = "Only the test build reads a per-store budget."
        )
    )]
    fn page_budget(&self) -> Duration {
        #[cfg(feature = "pg-tests")]
        if let Some(budget) = self.test_page_budget {
            return budget;
        }
        Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS)
    }

    /// Runs `f` in one read-only `REPEATABLE READ` transaction on a pooled
    /// connection, so a value and its cursor come from one snapshot.
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Conn<'_, '_>, StoreId) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.lease(None, f).await
    }

    /// [`Self::read`] with a time budget, on a [`QUERY_READERS`] share. The
    /// budget covers the permit waits (`QueryBusy`) and the statements
    /// (`statement_timeout`, then `QueryBudget`).
    async fn lease<T: Send + 'static>(
        &self,
        budget: Option<Duration>,
        f: impl FnOnce(&mut Conn<'_, '_>, StoreId) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if let Some(error) = self.recovery.recent_failure() {
            return Err(error);
        }
        let now = Instant::now();
        let deadline = budget.map(|budget| (budget, now + budget)).or_else(|| {
            board_store::replay_deadline().map(|at| (at.saturating_duration_since(now), at))
        });
        let query_permit = match deadline {
            Some(deadline) => Some(acquire(&self.query_permits, Some(deadline)).await?),
            None => None,
        };
        let permit = acquire(&self.permits, deadline).await?;
        let (readers, connect) = (Arc::clone(&self.readers), Arc::clone(&self.reconnect));
        let recovery = Arc::clone(&self.recovery);
        let clock = Arc::clone(&self.test_clock);
        let capture = self.capture.clone();
        let schema = Arc::clone(&self.schema);
        let store_id = self.store_id;
        // The worker owns the permits until it returns its connection, also
        // when the caller stops waiting.
        // Whoever sets it first wins: a worker that starts after its caller
        // gave up frees its permits and does nothing (the caller is `QueryBusy`).
        let claimed = Arc::new(AtomicBool::new(false));
        let started = Arc::clone(&claimed);
        let work = tokio::task::spawn_blocking(move || {
            let _permits = (permit, query_permit);
            if started.swap(true, Ordering::SeqCst) {
                return Err(StoreError::QueryBusy(String::new()));
            }
            let mut client = checkout(&readers, &connect, store_id, deadline)?;
            if let Err((error, reusable)) =
                recovery.settle(&mut client, &schema, store_id, deadline.map(|(_, at)| at))
            {
                let slot = if reusable {
                    Slot::Live(Box::new(client))
                } else {
                    client.abort();
                    Slot::Empty
                };
                check_in(&readers, slot)?;
                return Err(error);
            }
            // One absolute deadline: a read that cannot start in time is busy.
            let timeout_ms = match deadline {
                Some((budget, at)) => {
                    let Some(left) = at.checked_duration_since(Instant::now()) else {
                        check_in(&readers, Slot::Live(Box::new(client)))?;
                        return Err(busy(budget));
                    };
                    Some(left.as_millis().clamp(1, MAX_STATEMENT_MS))
                }
                None => None,
            };
            // The client also ends the whole transaction, a little after the
            // server's own `statement_timeout`: a peer that keeps the socket
            // open and never answers cannot keep the permits.
            if let Some((_, at)) = deadline {
                client.arm(at + STALL_GRACE);
            }
            let result = read_once(
                &mut client,
                (&schema, store_id, capture.as_deref()),
                timeout_ms,
                &clock,
                f,
            );
            let lost = client.is_closed() || lost_session(&result, &mut client);
            client.ready();
            let slot = if lost || client.is_closed() {
                // A dropped client blocks while it closes: never under the pool lock.
                drop(client);
                Slot::Empty
            } else {
                Slot::Live(Box::new(client))
            };
            check_in(&readers, slot)?;
            result
        });
        let joined = |joined: std::result::Result<Result<T>, tokio::task::JoinError>| {
            joined.map_err(|e| StoreError::Internal(e.to_string()))?
        };
        let replaying = budget.is_none();
        let Some((budget, at)) = deadline else {
            return joined(work.await);
        };
        let spent = || {
            if replaying {
                return StoreError::Unavailable(CANCELED.into());
            }
            StoreError::QueryBudget(format!(
                "the query used all of its time budget ({} ms); narrow the filter or the scope before you send it again",
                budget.as_millis()
            ))
        };
        // Nothing waits past the deadline: a stalled reconnect or statement
        // keeps its permits until it ends, but the caller gets its answer.
        let Ok(result) = tokio::time::timeout_at(at.into(), work).await else {
            return Err(if claimed.swap(true, Ordering::SeqCst) {
                spent()
            } else {
                busy(budget)
            });
        };
        match joined(result) {
            Err(StoreError::QueryBudget(_)) => Err(spent()),
            Err(StoreError::Unavailable(text)) if text == CANCELED => Err(spent()),
            // A result (an error from a stopped reconnect too) that arrives at
            // or after the deadline is not delivered.
            _ if Instant::now() >= at => Err(spent()),
            result => result,
        }
    }

    /// Runs one write transaction on the writer thread (see `db::write_once`),
    /// again with a fresh `input` after a serialization failure or deadlock.
    async fn write<I, T>(
        &self,
        ctx: &WriteCtx,
        input: I,
        f: impl Fn(&mut Mutation<'_, '_>, I) -> Result<T> + Send + 'static,
    ) -> Result<Written<T>>
    where
        I: Clone + Send + 'static,
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        self.write_gated(ctx, input, None, f).await
    }

    /// Runs one write transaction with an optional wiki gate before replay.
    async fn write_gated<I, T>(
        &self,
        ctx: &WriteCtx,
        input: I,
        wiki_gate: Option<(BoardId, &'static str)>,
        f: impl Fn(&mut Mutation<'_, '_>, I) -> Result<T> + Send + 'static,
    ) -> Result<Written<T>>
    where
        I: Clone + Send + 'static,
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        let ctx = ctx.clone();
        let schema = Arc::clone(&self.schema);
        let store_id = self.store_id;
        // The hosted dispatch scope lives in this task: capture it before the
        // writer thread runs the job.
        let scope = board_store::write_scope::capture();
        let admin_grants_only = Arc::clone(&self.admin_grants_only);
        let fence = self.fence.clone();
        let fence_wait = self.fence.clone();
        let clock = Arc::clone(&self.test_clock);
        let lp = Arc::clone(&self.last_pruned);
        let capture = self.capture.clone();
        let read_watches = Arc::clone(&self.read_watches);
        let redaction = Arc::clone(&self.redaction);
        let work: Work = Box::new(move |client, recovery| {
            retried(&fence, || {
                let grants = admin_grants_only.load(Ordering::SeqCst);
                let context = (&ctx, grants, scope.as_ref());
                db::write_once(
                    client,
                    (&schema, store_id, capture.as_deref()),
                    context,
                    (&fence, &lp, &read_watches, &redaction, recovery),
                    || db::clock_override(&clock),
                    wiki_gate,
                    |m| f(m, input.clone()),
                )
            })
        });
        let (reply, receive) = oneshot::channel();
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| StoreError::Unavailable("writer closed".into()))?;
        tokio::select! {
            biased;
            () = fence_wait.wait() => {
                return Err(StoreError::Unavailable(FENCED.into()));
            }
            res = sender.send(Job { work, reply }) => {
                res.map_err(|e| StoreError::Unavailable(e.to_string()))?;
            }
        }
        let outcome = receive
            .await
            .map_err(|_| StoreError::WriteOutcomeUnknown)??;
        let seq = outcome.seq();
        board_store::commit_note::record_at(outcome.generation, outcome.checkpoint, seq);
        Ok(Written {
            erasure: outcome.erasure,
            value: serde_json::from_value(outcome.value).map_err(db::json_error)?,
            events: outcome.events,
            cursor: outcome.cursor,
            inbox_cursor: outcome.inbox_cursor,
            replayed: outcome.replayed,
        })
    }
}

/// Runs one transaction again after a serialization failure or a
/// deadlock (SQLSTATE 40001 or 40P01), at most [`WRITE_ATTEMPTS`] times.
/// A fenced store starts no attempt: the first one (the job start, also
/// after a reconnect) and each retry check the fence.
fn retried<T>(
    fence: &WriteFence,
    mut once: impl FnMut() -> Result<T, JobError>,
) -> Result<T, JobError> {
    let mut attempt = 1;
    loop {
        db::unfenced(fence)?;
        match once() {
            Err(JobError::Known(StoreError::Unavailable(text)))
                if text == RETRY && attempt < WRITE_ATTEMPTS =>
            {
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// A reader slot. A read with no live reader reconnects an empty slot: the
/// slot is `Reconnecting` until the attempt ends or its own deadline
/// passes, then it holds the session or is empty again. A caller's permits
/// never wait on an attempt past that deadline.
enum Slot {
    Live(Box<PgClient>),
    Empty,
    Reconnecting { id: u64, until: Instant },
}

/// Opens reader sessions again, within bounds. An attempt's connect (TCP,
/// TLS, startup and authentication) ends at the attempt's deadline and
/// closes its socket; its statements have the same `statement_timeout`.
/// At most `READERS` attempt threads run at once; past that, a read is
/// `Unavailable`.
struct Reconnect {
    open: Connector,
    /// The deadline of one attempt: `connect_timeout`, or [`RECONNECT_TIMEOUT`].
    attempt: Duration,
    /// Attempt threads that have not ended, expired or not.
    running: AtomicUsize,
    next: AtomicU64,
}

/// Counts one reconnect thread in [`Reconnect::running`] to its drop,
/// also when the thread unwinds from a panic.
struct Running(Arc<Reconnect>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The reader slots in a FIFO queue, `closed` once the store is dropped.
struct Readers {
    slots: VecDeque<Slot>,
    closed: bool,
}

type Pool = Mutex<Readers>;

fn pool(readers: &Pool) -> Result<std::sync::MutexGuard<'_, Readers>> {
    readers
        .lock()
        .map_err(|e| StoreError::Internal(e.to_string()))
}

/// Puts a slot back. After the store is dropped, its session closes
/// instead, off the lock.
fn check_in(readers: &Pool, slot: Slot) -> Result<()> {
    let mut pool = pool(readers)?;
    if pool.closed {
        drop(pool);
        drop(slot);
    } else {
        pool.slots.push_back(slot);
    }
    Ok(())
}

fn busy(budget: Duration) -> StoreError {
    StoreError::QueryBusy(format!(
        "the query waited {} ms for a free read connection and did not start; send the same request again after a short wait",
        budget.as_millis()
    ))
}

/// Takes a live idle reader; with none, opens an empty slot again on its own
/// thread and waits for it until the caller's deadline or the attempt's,
/// whichever comes first. A caller that gives up leaves the connect running:
/// it puts its session (or an empty slot) back itself while its claim holds.
fn checkout(
    readers: &Arc<Pool>,
    reconnect: &Arc<Reconnect>,
    store_id: StoreId,
    deadline: Option<(Duration, Instant)>,
) -> Result<PgClient> {
    loop {
        let now = Instant::now();
        let left = deadline.map(|(_, at)| at.saturating_duration_since(now));
        let mut claim = None;
        let taken = {
            let mut pool = pool(readers)?;
            let pool = &mut pool.slots;
            // An attempt past its own deadline no longer holds its slot.
            for slot in pool.iter_mut() {
                if matches!(slot, Slot::Reconnecting { until, .. } if *until <= now) {
                    *slot = Slot::Empty;
                }
            }
            let live = pool.iter().position(|slot| matches!(slot, Slot::Live(_)));
            let busy = pool
                .iter()
                .filter(|slot| matches!(slot, Slot::Reconnecting { .. }))
                .count();
            // Polls reconnect at most `QUERY_READERS` slots, so ordinary
            // reads always keep one to reconnect.
            let empty = pool
                .iter()
                .position(|slot| matches!(slot, Slot::Empty))
                .filter(|_| deadline.is_none() || busy < QUERY_READERS);
            match (live, busy > 0, empty) {
                (Some(live), ..) => pool.remove(live),
                (None, true, None) => {
                    return Err(StoreError::Unavailable(
                        "a reader session is reconnecting".into(),
                    ));
                }
                (None, _, Some(_)) if left.is_some_and(|left| left.is_zero()) => {
                    return Err(StoreError::QueryBudget(String::new()));
                }
                (None, _, Some(empty)) => {
                    let until = now.checked_add(reconnect.attempt).ok_or_else(|| {
                        StoreError::Unavailable("reader reconnect deadline is out of range".into())
                    })?;
                    if reconnect.running.fetch_add(1, Ordering::SeqCst) >= READERS {
                        reconnect.running.fetch_sub(1, Ordering::SeqCst);
                        return Err(StoreError::Unavailable(
                            "reader reconnects are stalled".into(),
                        ));
                    }
                    let id = reconnect.next.fetch_add(1, Ordering::SeqCst);
                    pool[empty] = Slot::Reconnecting { id, until };
                    claim = Some(id);
                    None
                }
                (None, false, None) => {
                    return Err(StoreError::Internal(
                        "read pool exhausted despite permit".into(),
                    ));
                }
            }
        };
        let Some(id) = claim else {
            match taken {
                Some(Slot::Live(client)) if !client.is_closed() => return Ok(*client),
                _ => check_in(readers, Slot::Empty)?,
            }
            continue;
        };
        let (done, finished) = std::sync::mpsc::sync_channel(1);
        let (shared, attempt) = (Arc::downgrade(readers), Running(Arc::clone(reconnect)));
        let spawned = thread::Builder::new().spawn(move || {
            let opened = attempt.0.open.as_ref()(Some(store_id), Some(attempt.0.attempt));
            let failed = opened.as_ref().err().copied();
            let mut session = opened.ok().map(|(client, _)| client);
            // Only a claim that still holds gets the session; else (expired,
            // or the store is gone) it closes here, off the lock.
            if let Some(readers) = shared.upgrade()
                && let Ok(mut pool) = readers.lock()
                && let Some(slot) = pool
                    .slots
                    .iter_mut()
                    .find(|slot| matches!(slot, Slot::Reconnecting { id: mine, .. } if *mine == id))
            {
                *slot = session
                    .take()
                    .map_or(Slot::Empty, |c| Slot::Live(Box::new(c)));
            }
            drop(session);
            drop(attempt);
            let _ = done.send(failed);
        });
        if spawned.is_err() {
            // No thread: the closure was dropped with its count. The
            // claim goes back to its slot.
            for slot in &mut pool(readers)?.slots {
                if matches!(slot, Slot::Reconnecting { id: mine, .. } if *mine == id) {
                    *slot = Slot::Empty;
                }
            }
            return Err(StoreError::Unavailable("no reconnect thread".into()));
        }
        let wait = left.map_or(reconnect.attempt, |left| left.min(reconnect.attempt));
        let failed = finished
            .recv_timeout(wait)
            .map_err(|_| StoreError::Unavailable("a reader session did not open in time".into()))?;
        if let Some(error) = failed {
            return Err(lost(error));
        }
    }
}

/// Waits for a permit, until the deadline when there is one.
async fn acquire(
    permits: &Arc<Semaphore>,
    deadline: Option<(Duration, Instant)>,
) -> Result<OwnedSemaphorePermit> {
    let wait = Arc::clone(permits).acquire_owned();
    let permit = match deadline {
        Some((budget, at)) => tokio::time::timeout_at(at.into(), wait)
            .await
            .map_err(|_| busy(budget))?,
        None => wait.await,
    };
    permit.map_err(|e| StoreError::Unavailable(e.to_string()))
}

fn read_once<T>(
    client: &mut PgClient,
    (schema, store_id, capture): (&str, StoreId, Option<&db::Capture>),
    timeout_ms: Option<u128>,
    clock: &AtomicI64,
    f: impl FnOnce(&mut Conn<'_, '_>, StoreId) -> Result<T>,
) -> Result<T> {
    let mut tx = client
        .transaction(IsolationLevel::RepeatableRead, true)
        .map_err(db::error)?;
    if let Some(ms) = timeout_ms {
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
            .map_err(db::error)?;
    }
    // Under the bound: a locked `meta` must not hold a budgeted reader.
    let mut conn = Conn::new(&mut tx, schema)
        .with_test_clock(clock)
        .with_capture(capture);
    db::same_workspace(&mut conn, store_id)?;
    let value = f(&mut conn, store_id)?;
    tx.commit().map_err(db::error)?;
    Ok(value)
}

impl PgStore {
    pub(crate) fn grants_only(&self) -> bool {
        self.admin_grants_only.load(Ordering::SeqCst)
    }

    pub(crate) fn set_grants_only(&self, enabled: bool) {
        self.admin_grants_only.store(enabled, Ordering::SeqCst);
    }

    /// The hosted dispatch scope, required in hosted mode.
    pub(crate) fn scope(&self) -> Result<Option<board_store::write_scope::Scope>> {
        if !self.grants_only() {
            return Ok(None);
        }
        board_store::write_scope::capture()
            .ok_or_else(board_store::write_scope::missing_scope)
            .map(Some)
    }
}

#[cfg(feature = "pg-tests")]
impl PgStore {
    /// Uses the same page budget as the SQLite conformance fixture.
    #[must_use]
    pub fn with_conformance_page_budget(mut self) -> Self {
        self.test_page_budget = Some(Duration::from_secs(60));
        self
    }

    /// Empties every reader slot, so the next read opens a session (tests
    /// only; call it off the runtime: a client blocks when it closes).
    pub(crate) fn forget_readers(&self) -> Result<()> {
        let mut closed = Vec::new();
        for slot in &mut pool(&self.readers)?.slots {
            if matches!(slot, Slot::Live(_)) {
                closed.push(std::mem::replace(slot, Slot::Empty));
            }
        }
        drop(closed);
        Ok(())
    }

    /// Holds every budgeted-read permit until the guard drops (tests only).
    pub(crate) async fn hold_query_permits(&self) -> Result<OwnedSemaphorePermit> {
        let all = u32::try_from(QUERY_READERS).map_err(db::invalid)?;
        Arc::clone(&self.query_permits)
            .acquire_many_owned(all)
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))
    }
}

impl PgStore {
    /// Ends the writer after it runs the queued writes, and closes the
    /// readers. Returns after the writer thread has ended, after each
    /// read that a caller dropped has returned its session and after
    /// each reconnect has ended. No session of the store is open then.
    /// It does not block a Tokio worker. It gives up after
    /// [`CLOSE_DEADLINE`]. Dropping the store closes the sessions on a
    /// helper thread and does not wait for the reads.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] with a fixed text after the
    /// deadline: a session can run. [`StoreError::Internal`] when the
    /// writer thread panicked.
    pub async fn close(self) -> Result<()> {
        self.close_within(CLOSE_DEADLINE).await
    }

    /// [`PgStore::close`] with a deadline of `span`.
    async fn close_within(mut self, span: Duration) -> Result<()> {
        let at = Instant::now() + span;
        let (writer, readers) = self.detach();
        let (permits, reconnect) = (Arc::clone(&self.permits), Arc::clone(&self.reconnect));
        let internal = |error: tokio::task::JoinError| StoreError::Internal(error.to_string());
        let closing = async move {
            // A read that returns its session after this call sees a
            // closed pool and closes the session itself.
            tokio::task::spawn_blocking(move || drop(readers))
                .await
                .map_err(internal)?;
            // A read keeps its permits to the return of its session,
            // also after its caller stops waiting. This call owns the
            // store: no new read starts, and all permits mean that no
            // read is open.
            let all = u32::try_from(READERS).map_err(|e| StoreError::Internal(e.to_string()))?;
            let idle = permits
                .acquire_many_owned(all)
                .await
                .map_err(|error| StoreError::Internal(error.to_string()))?;
            tokio::task::spawn_blocking(move || {
                while reconnect.running.load(Ordering::SeqCst) > 0 {
                    if Instant::now() >= at {
                        return Err(StoreError::Unavailable(CLOSE_TIMEOUT.into()));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                drop(idle);
                writer
                    .map_or(Ok(()), thread::JoinHandle::join)
                    .map_err(|_| StoreError::Internal("PostgreSQL writer panicked".into()))
            })
            .await
            .map_err(internal)?
        };
        tokio::time::timeout_at(at.into(), closing)
            .await
            .unwrap_or_else(|_| Err(StoreError::Unavailable(CLOSE_TIMEOUT.into())))
    }

    /// The fence of this store (tests only).
    #[cfg(feature = "pg-tests")]
    pub(crate) fn test_fence(&self) -> WriteFence {
        self.fence.clone()
    }

    #[cfg(feature = "pg-tests")]
    pub(crate) fn writer_capacity(&self) -> usize {
        self.sender.as_ref().map_or(0, mpsc::Sender::capacity)
    }

    /// Takes the writer thread and the reader sessions, and stops new writes.
    fn detach(&mut self) -> (Option<thread::JoinHandle<()>>, VecDeque<Slot>) {
        self.sender.take();
        let mut pool = self
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.closed = true;
        (self.writer.take(), std::mem::take(&mut pool.slots))
    }
}

impl Drop for PgStore {
    fn drop(&mut self) {
        let (writer, readers) = self.detach();
        if writer.is_none() && readers.is_empty() {
            return;
        }
        // A helper drives graceful connection close and joins the writer.
        // The caller retains the clients until the helper starts.
        let pending = Arc::new(Mutex::new(readers));
        let cleanup = Arc::clone(&pending);
        if thread::Builder::new()
            .name("board-postgres-shutdown".into())
            .spawn(move || {
                let slots = std::mem::take(
                    &mut *cleanup
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                drop(slots);
                if let Some(writer) = writer {
                    let _ = writer.join();
                }
            })
            .is_err()
        {
            let slots = std::mem::take(
                &mut *pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            for slot in slots {
                if let Slot::Live(client) = slot {
                    client.shutdown_background();
                }
            }
        }
    }
}
