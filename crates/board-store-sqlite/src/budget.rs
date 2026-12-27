//! The time budget of a `query_items` page.
//!
//! A page holds a read connection while it runs. Without a bound, a few
//! slow pages can make every other read wait. So the store gives each page
//! a deadline. The deadline starts when the call starts, before the waits
//! for a permit and a connection:
//!
//! - A budgeted page first gets one of [`crate::QUERY_READERS`] query
//!   permits, then a read connection. The waits for both count against the
//!   budget ([`Deadline::wait`]).
//! - SQLite calls a progress handler every [`CHECK_OPS`] virtual-machine
//!   steps. After the deadline, the handler stops the statement
//!   (`SQLITE_INTERRUPT`).
//! - The page checks the deadline before each statement and after its work
//!   ([`Deadline::check`] at each [`Step`]). So many short statements, or a
//!   slow card decode, cannot go past it either. The small-set probe and
//!   the small-set read ([`crate::query`]) have their own steps.
//! - SQLite waits for a lock at most until the deadline. A busy handler
//!   checks the absolute deadline before each short sleep. So a lock wait
//!   that starts late in the page stops at the deadline too.
//! - The page checks the deadline again after the commit, and the caller
//!   checks it when the result comes back. A page that ends after its
//!   deadline never gives a result.
//! - A stop during the page's work is [`StoreError::QueryBudget`], with a
//!   message that tells the caller to narrow the filter or the scope.
//! - A stop in the wait for a permit is [`StoreError::QueryBusy`]: the page
//!   never ran, so the caller sends the same request again after a short
//!   wait.
//!
//! [`Armed`] installs the progress handler and the busy handler. Drop
//! removes them and puts the usual busy timeout back, also after an error or
//! a panic. A pooled connection never keeps a handler.

use std::{
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use board_store::StoreError;
use rusqlite::Connection;

use crate::{Result, db};

/// SQLite calls the handler after this many virtual-machine steps. A clock
/// read per 1,000 steps costs much less than the steps themselves.
const CHECK_OPS: std::ffi::c_int = 1_000;

/// The busy timeout of a read connection outside a budgeted page.
pub(crate) const READ_BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// The sleeps of the busy handler of a budgeted page, by the number of
/// earlier calls for the same lock. After the last, each sleep is the last.
/// The handler never sleeps past the deadline.
const BUSY_SLEEPS: [Duration; 5] = [
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(20),
];

/// A place where a page checks its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "test-support"),
    expect(unreachable_pub, reason = "pub for test_support's re-export")
)]
pub enum Step {
    /// After the catalog read of a scoped read: `query_items_in_scope`,
    /// `query_groups_in_scope` and `facet_counts_in_scope`.
    Catalog,
    /// Before the statement of a keyed order (not `completed` or `estimate`).
    Keyed,
    /// Before the first range of `completed` (the complete cards) or of
    /// `estimate` (the estimated cards).
    CompletedDone,
    /// Before the second range of `completed` (the cards that are not
    /// complete) or of `estimate` (the cards with no estimate).
    CompletedOpen,
    /// Before each segment statement of `rank` and `unified`.
    Segment,
    /// Before each count statement of a grouped read: the groups, then the
    /// pairs of a sub-grouping.
    GroupCount,
    /// Before the first page of each group (or sub-group) of a grouped read.
    GroupPage,
    /// Before each count statement of `facet_counts`: the values, the total
    /// of the filter and the total of the scope.
    FacetCount,
    /// Before each count of the small-set probe: one count for each filter
    /// condition that has an index, until one count is at or below the cap.
    SmallSetProbe,
    /// Before each statement of the small-set read (one, or two for
    /// `completed` and `estimate`).
    SmallSet,
    /// Before each statement of a `stats` read.
    Stats,
    /// Before each statement and each row of a hosted event scan.
    EventScan,
    /// After the page's work: its statements and its card decode.
    End,
    /// After the commit, before the result goes back to the caller.
    Commit,
}

/// A test hook that a budgeted page calls at each [`Step`], on the page's
/// connection, before the check of the deadline
/// (`test_support::set_query_probe`). Production has no probe.
#[cfg(feature = "test-support")]
pub type Probe = Arc<dyn Fn(Step, &Connection) + Send + Sync>;

/// Controls deadline checks in budgeted reads on the test store.
#[cfg(feature = "test-support")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum QueryDeadline {
    /// Use the configured time budget.
    #[default]
    RealTime,
    /// Stop at the given occurrence of a step, counting from one in each read.
    AtCheck(Step, usize),
    /// Complete the read without a time budget.
    Disabled,
}

#[cfg(feature = "test-support")]
#[derive(Default, Clone)]
pub(crate) struct ProbeConfig {
    callback: Option<Probe>,
    deadline: QueryDeadline,
}

#[cfg(feature = "test-support")]
impl ProbeConfig {
    fn active(&self) -> bool {
        self.callback.is_some() || self.deadline != QueryDeadline::RealTime
    }
}

#[cfg(not(feature = "test-support"))]
#[derive(Clone)]
pub(crate) enum ProbeConfig {}

/// Where the store keeps its deadline test settings.
#[cfg(feature = "test-support")]
#[derive(Default)]
pub(crate) struct ProbeSlot(std::sync::Mutex<ProbeConfig>);

#[cfg(feature = "test-support")]
impl fmt::Debug for ProbeSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set = self.0.lock().is_ok_and(|probe| probe.active());
        f.debug_tuple("ProbeSlot").field(&set).finish()
    }
}

#[cfg(feature = "test-support")]
impl ProbeSlot {
    /// Copies the settings for one read.
    pub(crate) fn get(&self) -> Result<Option<ProbeConfig>> {
        let probe = self
            .0
            .lock()
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        Ok(probe.active().then(|| probe.clone()))
    }

    /// Sets or removes the callback.
    pub(crate) fn set(&self, probe: Option<Probe>) {
        if let Ok(mut slot) = self.0.lock() {
            slot.callback = probe;
        }
    }

    pub(crate) fn set_deadline(&self, deadline: QueryDeadline) {
        if let Ok(mut slot) = self.0.lock() {
            slot.deadline = deadline;
        }
    }
}

/// When a page's time ends: the budget and the absolute deadline. The caller
/// keeps a copy to check the deadline when the result comes back.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Expiry {
    budget: Duration,
    /// `None`: the deadline never ends (a read without a budget).
    at: Option<Instant>,
}

impl Expiry {
    fn passed(self) -> bool {
        self.at.is_some_and(|at| Instant::now() >= at)
    }

    /// [`StoreError::QueryBudget`] when the deadline passed. The caller
    /// checks this when the result of the page comes back.
    pub(crate) fn check(self) -> Result<()> {
        if self.passed() {
            return Err(self.spent());
        }
        Ok(())
    }

    /// The stop of a page during its work.
    fn spent(self) -> StoreError {
        StoreError::QueryBudget(format!(
            "the query used all of its time budget ({} ms); narrow the filter or the scope before you send it again",
            self.budget.as_millis()
        ))
    }

    /// The stop of a page in the wait for a permit: the page never ran.
    fn busy(self) -> StoreError {
        StoreError::QueryBusy(format!(
            "the query waited {} ms for a free read connection and did not start; send the same request again after a short wait",
            self.budget.as_millis()
        ))
    }
}

/// The deadline of one page.
pub(crate) struct Deadline {
    expiry: Expiry,
    /// Set when the handler stopped a statement.
    stopped: Arc<AtomicBool>,
    event_progress: AtomicBool,
    probe: Option<ProbeConfig>,
    #[cfg(feature = "test-support")]
    checks: std::sync::atomic::AtomicUsize,
}

impl fmt::Debug for Deadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Deadline");
        debug
            .field("expiry", &self.expiry)
            .field("stopped", &self.stopped)
            .field("event_progress", &self.has_event_progress())
            .field("probe", &self.probe.is_some());
        #[cfg(feature = "test-support")]
        debug.field("checks", &self.checks);
        debug.finish()
    }
}

impl Deadline {
    /// A deadline `budget` from now. A budget too large for the clock gives
    /// a deadline that never ends.
    pub(crate) fn start(budget: Duration, probe: Option<ProbeConfig>) -> Self {
        let at = Instant::now().checked_add(budget);
        #[cfg(feature = "test-support")]
        let at = at.filter(|_| {
            probe
                .as_ref()
                .is_none_or(|probe| probe.deadline == QueryDeadline::RealTime)
        });
        Self {
            expiry: Expiry { budget, at },
            stopped: Arc::new(AtomicBool::new(false)),
            event_progress: AtomicBool::new(false),
            probe,
            #[cfg(feature = "test-support")]
            checks: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// A deadline that never ends.
    pub(crate) fn unlimited() -> Self {
        Self {
            expiry: Expiry {
                budget: Duration::MAX,
                at: None,
            },
            stopped: Arc::new(AtomicBool::new(false)),
            event_progress: AtomicBool::new(false),
            probe: None,
            #[cfg(feature = "test-support")]
            checks: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The budget and the deadline, for the check when the result comes
    /// back.
    pub(crate) fn expiry(&self) -> Expiry {
        self.expiry
    }

    /// A hosted event scan can return the authorized rows it finished.
    pub(crate) fn retain_event_progress(&self) {
        self.event_progress.store(true, Ordering::Relaxed);
    }

    pub(crate) fn has_event_progress(&self) -> bool {
        self.event_progress.load(Ordering::Relaxed)
    }

    /// Waits for `acquire` (a permit). The wait stops at the deadline with
    /// [`StoreError::QueryBusy`]: the page did not start. A permit that comes
    /// after the deadline goes back at once, also as `QueryBusy`. A closed
    /// semaphore is `Unavailable`.
    pub(crate) async fn wait<T, E: fmt::Display>(
        &self,
        acquire: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T> {
        let acquired = match self.expiry.at {
            None => acquire.await,
            Some(at) => tokio::time::timeout_at(at.into(), acquire)
                .await
                .map_err(|_| self.expiry.busy())?,
        };
        let acquired = acquired.map_err(|error| StoreError::Unavailable(error.to_string()))?;
        // `timeout_at` polls the acquisition first. When the capacity and
        // the deadline are both ready at the same time, the acquisition wins
        // after the deadline. Give the capacity back at once: the page never
        // ran, so it is a busy stop, not a budget stop.
        if self.expiry.passed() {
            drop(acquired);
            return Err(self.expiry.busy());
        }
        Ok(acquired)
    }

    /// [`StoreError::QueryBudget`] when the budget is spent. The probe (a
    /// test hook) sees `step` first.
    pub(crate) fn check(&self, step: Step, connection: &Connection) -> Result<()> {
        #[cfg(feature = "test-support")]
        if let Some(probe) = &self.probe {
            if let Some(callback) = &probe.callback {
                callback(step, connection);
            }
            if let QueryDeadline::AtCheck(target, occurrence) = probe.deadline {
                let checks = if step == target {
                    self.checks.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    self.checks.load(Ordering::Relaxed)
                };
                if checks >= occurrence {
                    return Err(self.expiry.spent());
                }
            }
        }
        #[cfg(not(feature = "test-support"))]
        let _ = (step, connection);
        self.expiry.check()
    }

    /// The error of a statement that the handler stopped is
    /// [`StoreError::QueryBudget`]. So is a busy wait that ended at the
    /// deadline. Any other error stays as it is.
    pub(crate) fn explain(&self, error: StoreError) -> StoreError {
        let stopped = self.stopped.load(Ordering::Acquire);
        let busy_at_deadline = matches!(error, StoreError::Unavailable(_)) && self.expiry.passed();
        if stopped || busy_at_deadline {
            self.expiry.spent()
        } else {
            error
        }
    }
}

/// The busy handler of a budgeted page: SQLite calls it while a lock is
/// held, with the number of earlier calls for the same lock. It sleeps one
/// short step, never past `at`, and tells SQLite to try again. At the
/// deadline it stops the wait (`SQLITE_BUSY`).
fn wait_for_lock(at: Instant, count: i32) -> bool {
    let left = at.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return false;
    }
    let step = usize::try_from(count)
        .unwrap_or(0)
        .min(BUSY_SLEEPS.len() - 1);
    std::thread::sleep(BUSY_SLEEPS[step].min(left));
    true
}

/// A read connection with the progress handler and the busy handler of a
/// [`Deadline`]. Drop disarms the progress handler, removes it and puts the
/// usual busy timeout back. A deadline that never ends changes nothing.
pub(crate) struct Armed<'c> {
    connection: &'c mut Connection,
    armed: Option<Arc<AtomicBool>>,
}

impl<'c> Armed<'c> {
    /// Installs the progress handler and the busy handler of `deadline` on
    /// `connection`.
    pub(crate) fn install(connection: &'c mut Connection, deadline: &Deadline) -> Result<Self> {
        let Some(at) = deadline.expiry.at else {
            return Ok(Self {
                connection,
                armed: None,
            });
        };
        let armed = Arc::new(AtomicBool::new(true));
        // The guard exists before the first change, so drop undoes a part
        // that an error leaves.
        let guard = Self {
            connection,
            armed: Some(Arc::clone(&armed)),
        };
        let stopped = Arc::clone(&deadline.stopped);
        guard
            .connection
            .progress_handler(
                CHECK_OPS,
                Some(move || {
                    let stop = armed.load(Ordering::Acquire) && Instant::now() >= at;
                    if stop {
                        stopped.store(true, Ordering::Release);
                    }
                    stop
                }),
            )
            .map_err(db::error)?;
        // A lock wait also ends at the deadline. The handler reads the clock
        // at each call, so a wait that starts late in the page cannot go
        // past the deadline. After the deadline, SQLite does not wait.
        guard
            .connection
            .busy_handler(Some(move |count: i32| wait_for_lock(at, count)))
            .map_err(db::error)?;
        Ok(guard)
    }

    /// The connection, to start the page's read transaction.
    pub(crate) fn connection(&mut self) -> &mut Connection {
        self.connection
    }
}

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        let Some(armed) = &self.armed else {
            return;
        };
        // Disarm first: this cannot fail. A handler that stays after a failed
        // removal then never stops a statement. The busy timeout replaces the
        // busy handler.
        armed.store(false, Ordering::Release);
        if let Err(error) = self.connection.progress_handler(0, None::<fn() -> bool>) {
            tracing::warn!(error = %error, "sqlite.read.budget_handler_not_removed");
        }
        if let Err(error) = self.connection.busy_timeout(READ_BUSY_TIMEOUT) {
            tracing::warn!(error = %error, "sqlite.read.busy_timeout_not_restored");
        }
    }
}
