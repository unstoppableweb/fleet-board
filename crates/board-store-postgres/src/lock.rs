//! The workspace lock: one boardd for each workspace schema.
//!
//! The lock is a session-level PostgreSQL advisory lock on a key
//! that comes from the schema name. A dedicated session has it. The
//! lock is per database and not per role: `boardd migrate` meets a
//! running daemon. The server frees the lock when the session ends,
//! also after a crash.
//!
//! The session thread checks the lock row in `pg_locks` every [`TICK`]
//! and reports the end of the lock on a watch of the [`WorkspaceLock`].
//! Every call of the session has a deadline on the client, and the
//! client closes the socket at the deadline: no call blocks the thread
//! for longer.
//!
//! When the lock ends, the lock thread trips the write fence and
//! arms the exit watchdog. A store that is paired with this lock
//! also checks the lock session's `pg_locks` row on the write's own
//! transaction connection, in each write before COMMIT. At commit:
//!
//! - A missing row, or a failed check, trips the fence and rolls back
//!   with no COMMIT sent.
//! - A fence trip that the local check after the `pg_locks` check
//!   sees rolls back with no COMMIT sent.
//! - A loss after the last check, and before the server ends COMMIT,
//!   can apply on the server. `settings.postgres_write_lock` orders
//!   that write before the first write of a successor.
//! - A COMMIT with a disrupted reply leaves the caller without a
//!   result.

use std::{
    fmt,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch};

use crate::{
    connect::Connector,
    migrate::valid_schema_name,
    open::{RuntimeOpenError, SetupError},
    store::{
        RECONNECT_TIMEOUT,
        client::{self, PgClient},
    },
};

/// The PID, backend start time, and advisory key of the workspace lock session.
/// Carried by the write fence when a workspace lock is paired
/// with the store; absent for direct-open stores.
pub(crate) struct LockIdentity {
    pub(crate) pid: i32,
    pub(crate) backend_start: SystemTime,
    pub(crate) key: i64,
}

/// Channels stored in the fence for the pre-commit barrier hook.
/// The writer sends on `signal` to announce it is at the barrier,
/// then blocks on `gate` for the test to release it.
#[cfg(feature = "pg-tests")]
struct BarrierSlot {
    signal: mpsc::SyncSender<()>,
    gate: mpsc::Receiver<()>,
}

/// The test side of a barrier. `signal` receives the announcement
/// from the writer; `gate` releases it. A dropped guard releases it.
#[cfg(feature = "pg-tests")]
pub(crate) struct BarrierGuard {
    pub(crate) signal: mpsc::Receiver<()>,
    pub(crate) gate: mpsc::SyncSender<()>,
}

/// Puts a new barrier in `slot`.
#[cfg(feature = "pg-tests")]
fn arm_slot(slot: &Mutex<Option<BarrierSlot>>) -> BarrierGuard {
    let (sig_tx, sig_rx) = mpsc::sync_channel(1);
    let (gate_tx, gate_rx) = mpsc::sync_channel(1);
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(BarrierSlot {
            signal: sig_tx,
            gate: gate_rx,
        });
    }
    BarrierGuard {
        signal: sig_rx,
        gate: gate_tx,
    }
}

/// Takes the barrier out of `slot`, if one is armed. The mutex is free
/// before the wait.
#[cfg(feature = "pg-tests")]
fn pause_slot(slot: &Mutex<Option<BarrierSlot>>) {
    let slot = slot.lock().ok().and_then(|mut g| g.take());
    if let Some(slot) = slot {
        let _ = slot.signal.send(());
        let _ = slot.gate.recv();
    }
}

/// The time between two checks of the lock row.
pub(crate) const TICK: Duration = Duration::from_secs(5);

/// The `statement_timeout` of the lock session, in milliseconds.
const STATEMENT_TIMEOUT_MS: u64 = 3000;

/// How many failed checks in a row end the lock.
const FAILURES: u32 = 2;

/// The SQL of check number `n` (from 1). Production sends the same
/// text each time; a test can make some checks fail.
pub(crate) type Probe = Arc<dyn Fn(u32) -> String + Send + Sync>;

/// The time that boardd gives itself to stop after it sees the end of
/// the lock, or after a PostgreSQL start fails. Then it exits with
/// code 1.
pub const FAILSAFE: Duration = Duration::from_secs(10);

/// The deadline of one call on the lock session: twice the server's
/// timeout. A check is one round trip. The server ends a slow check at
/// [`STATEMENT_TIMEOUT_MS`] with an error on an open session: one
/// failed check. A peer that never answers reaches this deadline. Then
/// the client closes the socket, and the session and the lock end.
const CALL: Duration = Duration::from_millis(2 * STATEMENT_TIMEOUT_MS);

/// The check of the lock row, as one text statement: 1 when this
/// session has the lock. Every name is qualified: no search path
/// changes it.
#[doc(hidden)]
#[must_use]
pub fn lock_probe_sql(key: i64) -> String {
    format!(
        "SELECT pg_catalog.count(*) FROM pg_catalog.pg_locks \
         WHERE locktype OPERATOR(pg_catalog.=) 'advisory' AND granted \
         AND objsubid OPERATOR(pg_catalog.=) 1 \
         AND pid OPERATOR(pg_catalog.=) pg_catalog.pg_backend_pid() \
         AND ((classid::pg_catalog.int8 OPERATOR(pg_catalog.<<) 32) \
              OPERATOR(pg_catalog.|) objid::pg_catalog.int8) \
             OPERATOR(pg_catalog.=) {key}"
    )
}

/// The text that starts the hash of every key.
const KEY_DOMAIN: &[u8] = b"fleet-board workspace lock v1\0";

/// The key of the lock of `schema`: the first 8 bytes of the SHA-256
/// hash of the domain text and the name, as a big-endian number with
/// the top bit cleared. It has 63 bits and is never negative.
///
/// The lock uses the one-number form of the advisory lock functions
/// (`pg_try_advisory_lock(bigint)`). The domain text and the values of
/// that form are reserved in the database: another program that uses
/// that form there must not use them.
///
/// In `pg_locks` the row has `locktype = 'advisory'` and `objsubid =
/// 1`. `classid` has the high 32 bits of the key and `objid` has the
/// low 32 bits. To find the row of a key:
///
/// ```sql
/// SELECT * FROM pg_locks
/// WHERE locktype = 'advisory' AND objsubid = 1
///   AND (classid::bigint << 32) | objid::bigint = 5190153455420183273;
/// ```
#[doc(hidden)]
#[must_use]
pub fn lock_key(schema: &str) -> i64 {
    let mut hash = Sha256::new();
    hash.update(KEY_DOMAIN);
    hash.update(schema.as_bytes());
    let digest = hash.finalize();
    let Some(bytes) = digest.as_slice().first_chunk::<8>() else {
        return 0;
    };
    i64::from_be_bytes(*bytes) & i64::MAX
}

/// Why the lock was not taken. The text is fixed: it has no part of the
/// URL and no driver text, and the error has no `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// The schema name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// Another session has the lock.
    Held,
    /// The client could not connect or authenticate.
    Connect(RuntimeOpenError),
    /// The server or the lock operation failed. A
    /// server that is read-only is also this error.
    Database,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidSchemaName => "the workspace schema name is not valid",
            Self::Held => "the workspace lock is held",
            Self::Connect(error) => return fmt::Display::fmt(error, f),
            Self::Database => "database error",
        })
    }
}

impl std::error::Error for LockError {}

/// Trips on lock loss, stopping writes in the paired store.
/// One fence is shared between a workspace lock and its store.
#[derive(Clone)]
pub struct WriteFence(Arc<WriteFenceInner>);

impl fmt::Debug for WriteFence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteFence")
            .field("tripped", &self.is_tripped())
            .finish()
    }
}

struct ArmState {
    tripped: bool,
    write_check_failed: bool,
    arm: Option<mpsc::Sender<()>>,
}

struct WriteFenceInner {
    tripped: AtomicBool,
    notify: tokio::sync::watch::Sender<bool>,
    arm_state: Mutex<ArmState>,
    identity: Option<LockIdentity>,
    discovery_guard: Arc<Mutex<()>>,
    // The lock thread owns the sender. Its exit closes the watch.
    lock_signal: Weak<watch::Sender<bool>>,
    #[cfg(feature = "pg-tests")]
    barrier: Mutex<Option<BarrierSlot>>,
    /// Pauses a write after its lock check and before the last local
    /// fence check.
    #[cfg(feature = "pg-tests")]
    post_probe: Mutex<Option<BarrierSlot>>,
    /// Makes the next lock check of a write fail with a database error.
    #[cfg(feature = "pg-tests")]
    fail_probe: AtomicBool,
}

impl WriteFence {
    /// Creates an untripped write fence.
    #[must_use]
    pub fn new() -> Self {
        Self::with_identity(None, Weak::new())
    }

    pub(crate) fn with_identity(
        identity: Option<LockIdentity>,
        lock_signal: Weak<watch::Sender<bool>>,
    ) -> Self {
        let (notify, _) = tokio::sync::watch::channel(false);
        Self(Arc::new(WriteFenceInner {
            tripped: AtomicBool::new(false),
            notify,
            arm_state: Mutex::new(ArmState {
                tripped: false,
                write_check_failed: false,
                arm: None,
            }),
            identity,
            discovery_guard: Arc::default(),
            lock_signal,
            #[cfg(feature = "pg-tests")]
            barrier: Mutex::new(None),
            #[cfg(feature = "pg-tests")]
            post_probe: Mutex::new(None),
            #[cfg(feature = "pg-tests")]
            fail_probe: AtomicBool::new(false),
        }))
    }

    /// The lock session identity; `None` for a fence with no workspace lock.
    pub(crate) fn identity(&self) -> Option<&LockIdentity> {
        self.0.identity.as_ref()
    }

    /// Returns true when the fence is tripped.
    pub fn is_tripped(&self) -> bool {
        self.0.tripped.load(Ordering::SeqCst)
    }

    /// Waits for the fence to be tripped.
    pub async fn wait(&self) {
        if self.is_tripped() {
            return;
        }
        let mut rx = self.0.notify.subscribe();
        if self.is_tripped() {
            return;
        }
        let _ = rx.wait_for(|v| *v).await;
    }

    /// Trips the fence, wakes waiters, and fires any attached arm. Only
    /// the first call does this: a second call changes nothing and
    /// sends nothing.
    pub fn trip(&self) {
        self.trip_inner(false);
    }

    pub(crate) fn trip_from_writer(&self) {
        self.trip_inner(true);
    }

    /// Returns true if the writer's lock check tripped the fence.
    pub fn write_check_failed(&self) -> bool {
        self.0
            .arm_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_check_failed
    }

    fn trip_inner(&self, write_check_failed: bool) {
        let arm = {
            let _guard = self
                .0
                .discovery_guard
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut state = self
                .0
                .arm_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.tripped {
                return;
            }
            state.tripped = true;
            state.write_check_failed = write_check_failed;
            self.0.tripped.store(true, Ordering::SeqCst);
            self.0.notify.send_replace(true);
            state.arm.clone()
        };
        if let Some(tx) = arm {
            let _ = tx.send(());
        }
        if let Some(signal) = self.0.lock_signal.upgrade() {
            signal.send_replace(true);
        }
    }

    /// Arms `arm` to fire on trip; fires immediately if already tripped.
    pub fn attach_arm(&self, arm: mpsc::Sender<()>) {
        let fire = {
            let mut state = self
                .0
                .arm_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let send = state.tripped.then(|| arm.clone());
            state.arm = Some(arm);
            send
        };
        if let Some(tx) = fire {
            let _ = tx.send(());
        }
    }

    /// The lock session PID; `None` for a fence with no workspace lock.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn lock_pid(&self) -> Option<i32> {
        self.0.identity.as_ref().map(|id| id.pid)
    }

    /// Arms the pre-commit barrier. The next write that reaches the
    /// barrier sends on the guard's `signal`, then waits on `gate`.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn arm_barrier(&self) -> BarrierGuard {
        arm_slot(&self.0.barrier)
    }

    /// Pauses at the pre-commit barrier if one is armed. The write
    /// thread sends a notification and waits for release.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn pause_at_barrier(&self) {
        pause_slot(&self.0.barrier);
    }

    /// Arms the barrier after the lock check. The next write that
    /// passes the lock check sends on the guard's `signal`, then waits
    /// on `gate`, before its last local fence check.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn arm_post_probe(&self) -> BarrierGuard {
        arm_slot(&self.0.post_probe)
    }

    /// Pauses at the barrier after the lock check if one is armed.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn pause_post_probe(&self) {
        pause_slot(&self.0.post_probe);
    }

    /// Makes the lock check of the next write fail with a database
    /// error. The first check that reads the flag clears it.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn arm_probe_failure(&self) {
        self.0.fail_probe.store(true, Ordering::SeqCst);
    }

    /// Whether a test armed a failed lock check. Clears the flag.
    #[cfg(feature = "pg-tests")]
    pub(crate) fn take_probe_failure(&self) -> bool {
        self.0.fail_probe.swap(false, Ordering::AcqRel)
    }
}

impl Default for WriteFence {
    fn default() -> Self {
        Self::new()
    }
}

/// A taken workspace lock. Dropping it ends the session, which frees the
/// lock, with no wait: an error path can drop it. A clean stop calls
/// [`WorkspaceLock::release`], which also waits for the end.
pub struct WorkspaceLock {
    stop: mpsc::Sender<()>,
    /// The session thread sends on it after the session is closed: true
    /// when the session ended by the loss of the lock.
    closed: oneshot::Receiver<bool>,
    gone: watch::Receiver<bool>,
    /// The fence shared with the store opened on this lock.
    fence: WriteFence,
}

impl fmt::Debug for WorkspaceLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkspaceLock")
    }
}

impl WorkspaceLock {
    #[must_use]
    pub fn fence(&self) -> &WriteFence {
        &self.fence
    }

    /// Serializes lock-loss fence trip against discovery commit.
    #[must_use]
    pub fn discovery_guard(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.fence.0.discovery_guard)
    }

    /// Arms `arm` to fire on lock loss; fires immediately if already gone.
    pub fn attach_arm(&self, arm: mpsc::Sender<()>) {
        self.fence.attach_arm(arm);
    }

    /// Takes the lock of `schema` on a new session of `config`, and
    /// checks it every `tick`. Blocks, for at most the connect budget
    /// of the config.
    pub(crate) fn take(
        config: &postgres::Config,
        connector: &Connector,
        schema: &str,
        tick: Duration,
        probe: Option<Probe>,
    ) -> Result<Self, LockError> {
        if !valid_schema_name(schema) {
            return Err(LockError::InvalidSchemaName);
        }
        let mut config = config.clone();
        crate::connect::with_keepalives(&mut config);
        let configs = client::async_configs(&config).ok_or(LockError::Database)?;
        let per_address = config
            .get_connect_timeout()
            .copied()
            .unwrap_or(RECONNECT_TIMEOUT);
        let deadline = Instant::now()
            .checked_add(client::budget(configs.len(), per_address))
            .ok_or(LockError::Database)?;
        let key = lock_key(schema);
        // The connect checks that the server is writable (a lock on a
        // standby does not exclude a boardd on the primary).
        let (client, (taken, identity)) = PgClient::connect(
            &configs,
            connector,
            per_address,
            deadline,
            &client::resolve,
            |client| {
                client
                    .batch_execute(&format!(
                        "SET statement_timeout = {STATEMENT_TIMEOUT_MS}; \
                         SET idle_session_timeout = 0"
                    ))
                    .map_err(SetupError::initialize)?;
                let rows = client
                    .query(
                        "SELECT pg_catalog.pg_try_advisory_lock($1), \
                         pg_catalog.pg_backend_pid(), backend_start \
                         FROM pg_catalog.pg_stat_get_activity(pg_catalog.pg_backend_pid())",
                        &[&key],
                    )
                    .map_err(SetupError::initialize)?;
                let row = rows
                    .first()
                    .ok_or(SetupError::Terminal(RuntimeOpenError::Database))?;
                let taken = row.try_get::<_, bool>(0).map_err(SetupError::initialize)?;
                let pid = row.try_get::<_, i32>(1).map_err(SetupError::initialize)?;
                let backend_start = row.try_get(2).map_err(SetupError::initialize)?;
                Ok((
                    taken,
                    LockIdentity {
                        pid,
                        backend_start,
                        key,
                    },
                ))
            },
        )
        .map_err(|error| match error {
            RuntimeOpenError::Unreachable | RuntimeOpenError::AuthenticationFailed => {
                LockError::Connect(error)
            }
            _ => LockError::Database,
        })?;
        if !taken {
            client.abort();
            return Err(LockError::Held);
        }
        let (stop, wait) = mpsc::channel();
        let (done, closed) = oneshot::channel();
        let (sender, gone) = watch::channel(false);
        let sender = Arc::new(sender);
        let fence = WriteFence::with_identity(Some(identity), Arc::downgrade(&sender));
        let sql = lock_probe_sql(key);
        let probe = probe.unwrap_or_else(|| Arc::new(move |_| sql.clone()));
        let fence_th = fence.clone();
        thread::Builder::new()
            .name("board-postgres-lock".into())
            .spawn(move || {
                let ended = watch_session(client, &wait, (key, &probe), tick, &fence_th);
                drop(sender);
                let _ = done.send(ended);
            })
            .map_err(|_| LockError::Database)?;
        Ok(Self {
            stop,
            closed,
            gone,
            fence,
        })
    }

    /// A watch of the lock. Its value turns true when the writer trips
    /// the fence, when the session check finds
    /// that the session has no lock row, or that the session is closed,
    /// or after [`FAILURES`] failed checks in a row. If the session
    /// thread ends with no stop message (a panic), the sender drops
    /// with the value false: treat that as the same end.
    #[must_use]
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.gone.clone()
    }

    /// Frees the lock and closes the session. Returns after the session
    /// is closed, or after the session thread ended with no signal (a
    /// panic), and says whether the lock was gone: true when the checks
    /// ended it before this call, when the thread panicked, or when the
    /// unlock fails or says that the session did not have the lock (a
    /// loss that no check saw). It uses no blocking thread of the
    /// runtime: a cancelled blocking task does not end the wait early.
    /// The unlock has a deadline on the client: this does not wait for
    /// a server that never answers.
    pub async fn release(mut self) -> bool {
        let _ = self.stop.send(());
        (&mut self.closed).await.unwrap_or(true)
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // The thread frees the lock and ends on its own.
        let _ = self.stop.send(());
    }
}

/// The count of failed checks in a row after one check, or `None` when
/// the check ends the lock. `rows` is the count that the check read
/// (`None` for a statement error, including the server's timeout),
/// `closed` says that the session is closed and `failures` is the count
/// before this check. No row, or a closed session, ends the lock in
/// one check. A failed check is one failure, and [`FAILURES`] in a row
/// end the lock. A check that reads a row resets the count.
fn verdict(rows: Option<i64>, closed: bool, failures: u32) -> Option<u32> {
    match rows {
        _ if closed => None,
        Some(count) if count > 0 => Some(0),
        Some(_) => None,
        None if failures.saturating_add(1) >= FAILURES => None,
        None => Some(failures + 1),
    }
}

/// Checks the lock row at each tick, up to a stop message (or a dropped
/// lock) or the end of the lock. A stop frees the lock and closes the
/// session. Lock end trips `fence` and closes the socket. Each call
/// has deadline [`CALL`] on the client.
/// Returns true when the lock ended, or when the unlock fails or says
/// that the session did not have the lock.
fn watch_session(
    mut client: PgClient,
    wait: &mpsc::Receiver<()>,
    (key, probe): (i64, &Probe),
    tick: Duration,
    fence: &WriteFence,
) -> bool {
    let mut failures = 0;
    let mut checks = 0;
    let mut next = Instant::now() + tick;
    while wait.recv_timeout(next.saturating_duration_since(Instant::now()))
        == Err(mpsc::RecvTimeoutError::Timeout)
    {
        next = (next + tick).max(Instant::now());
        checks += 1;
        client.arm(Instant::now() + CALL);
        let rows = client
            .first_text(&probe(checks))
            .ok()
            .flatten()
            .and_then(|text| text.parse::<i64>().ok());
        client.ready();
        let Some(count) = verdict(rows, client.is_closed(), failures) else {
            fence.trip();
            client.abort();
            return true;
        };
        failures = count;
    }
    client.arm(Instant::now() + CALL);
    let unlocked = client
        .query("SELECT pg_catalog.pg_advisory_unlock($1)", &[&key])
        .ok()
        .and_then(|rows| rows.first()?.try_get::<_, bool>(0).ok());
    unlocked != Some(true)
}

#[cfg(test)]
mod tests {
    use super::{FAILURES, WriteFence, verdict};
    use std::future::Future;
    use std::sync::{Arc, Barrier, mpsc};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    #[test]
    fn write_fence_wakes_pending_waiter_and_late_subscriber() {
        let fence = WriteFence::new();
        let mut fut = Box::pin(fence.wait());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        fence.trip();
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(())));
        // A subscriber arriving after trip resolves on the first poll.
        let mut late = Box::pin(fence.wait());
        assert!(matches!(late.as_mut().poll(&mut cx), Poll::Ready(())));
        // Tripping with zero receivers retains true in the watch channel.
        let zero_rx = WriteFence::new();
        zero_rx.trip();
        assert!(
            *zero_rx.0.notify.borrow(),
            "zero-receiver trip must retain true in watch channel"
        );
    }

    #[test]
    fn write_fence_attach_arm_before_after_and_concurrent() -> Result<(), Box<dyn std::error::Error>>
    {
        // Attach before trip fires when tripped.
        let f1 = WriteFence::new();
        let (tx1, rx1) = mpsc::channel();
        f1.attach_arm(tx1);
        assert!(rx1.try_recv().is_err());
        f1.trip();
        assert!(rx1.recv_timeout(Duration::from_secs(1)).is_ok());

        // Attach after trip fires immediately.
        let f2 = WriteFence::new();
        f2.trip();
        let (tx2, rx2) = mpsc::channel();
        f2.attach_arm(tx2);
        assert!(rx2.try_recv().is_ok());

        // Concurrent attach and trip always fires the arm.
        for _ in 0..64 {
            let f = WriteFence::new();
            let f_trip = f.clone();
            let b = Arc::new(Barrier::new(2));
            let b2 = Arc::clone(&b);
            let (tx, rx) = mpsc::channel();
            let t = std::thread::spawn(move || {
                b2.wait();
                f_trip.trip();
            });
            b.wait();
            f.attach_arm(tx);
            t.join().map_err(|_| "trip thread panicked")?;
            assert!(rx.recv_timeout(Duration::from_secs(1)).is_ok());
        }
        Ok(())
    }

    #[test]
    fn trip_sends_one_message_to_the_arm() {
        let fence = WriteFence::new();
        let (tx, rx) = mpsc::channel();
        fence.attach_arm(tx);
        fence.trip();
        fence.trip();
        assert_eq!(rx.try_recv(), Ok(()));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert!(fence.is_tripped());

        // An arm that comes after the trip gets its one message.
        let tripped = WriteFence::new();
        tripped.trip();
        tripped.trip();
        let (tx, rx) = mpsc::channel();
        tripped.attach_arm(tx);
        assert_eq!(rx.try_recv(), Ok(()));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn the_verdict_follows_the_probe_and_the_failure_count() {
        // A row means the session has the lock, and ends the count.
        assert_eq!(verdict(Some(1), false, 1), Some(0));
        // No row ends the lock in one check. A closed session does too.
        assert_eq!(verdict(Some(0), false, 0), None);
        assert_eq!(verdict(Some(1), true, 0), None);
        assert_eq!(verdict(None, true, 0), None);
        // A failed probe is one failure; `FAILURES` in a row end it.
        assert_eq!(verdict(None, false, 0), Some(1));
        assert_eq!(verdict(None, false, FAILURES - 1), None);
        // The count resets on a success: failure, success, failure is
        // not a loss, and two failures in a row are.
        let mut failures = 0;
        for (rows, ended) in [(None, false), (Some(1), false), (None, false), (None, true)] {
            match verdict(rows, false, failures) {
                Some(count) => {
                    assert!(!ended);
                    failures = count;
                }
                None => assert!(ended),
            }
        }
    }
}
