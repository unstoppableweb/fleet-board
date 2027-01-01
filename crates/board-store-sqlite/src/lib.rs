//! SQLite persistence: a bounded single-writer queue, transactional outbox,
//! group commit, and five read-only snapshot connections ([`READERS`]), of
//! which `query_items` pages can hold at most two ([`QUERY_READERS`]),
//! `stats` reads one ([`STATS_READERS`]), and inbox scoping reads one
//! ([`INBOX_SCOPE_READERS`]).

mod attachments;
mod budget;
mod comment_edits;
mod continuations;
mod db;
mod delivery;
mod event_scope;
mod favorites;
mod group;
mod hosted;
mod inbox;
mod item_redaction;
mod milestones;
mod operations;
mod queries;
mod query;
mod stats;
pub mod token_pass;
mod waits;
mod wiki;

use board_core::{
    AgentId, AttachmentId, BoardId, Cursor, Event, EventBody, ItemId, Seq, StoreId, Timestamp,
};
use board_store::{FeedMessage, StoreError, WriteCtx, Written};
use rusqlite::{Connection, ErrorCode, OpenFlags, ffi};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};

/// The schema version this build migrates a database to; migration files
/// `0001` through this number run in order.
pub const SCHEMA_VERSION: u32 = db::CURRENT_SCHEMA_VERSION;
pub use db::compact_pending;

/// The read connections of the pool.
const READERS: usize = 5;

/// The read connections that budgeted pages (`query_items`) can hold at one
/// time. The other connections stay free for the other reads: the board
/// view, `get_item` and the inbox always get a connection.
const QUERY_READERS: usize = 2;

/// The read connections that `stats` reads can hold at one time. They never
/// take a [`QUERY_READERS`] permit, so a long `stats` read leaves the
/// `query_items` capacity as it is.
const STATS_READERS: usize = 1;

/// Admission permits for inbox scoping reads (`scope_inbox_items`).
/// Separate from [`QUERY_READERS`], so query permits do not block
/// scoping; both draw from the shared [`READERS`] connection pool.
const INBOX_SCOPE_READERS: usize = 1;

/// The time budget of a hosted inbox scoping read (`scope_inbox_items`).
const HOSTED_SCOPE_BUDGET: Duration = Duration::from_secs(5);

pub(crate) type Result<T> = std::result::Result<T, StoreError>;
type Work = Box<dyn FnOnce(&Connection, bool) -> Result<Outcome> + Send>;
struct Job {
    work: Work,
    now: i64,
    reply: oneshot::Sender<Result<Outcome>>,
    /// The job ends the writer batch and commits in a transaction of its
    /// own (a comment delete or revision purge): the jobs queued
    /// before it commit, publish and return first, so no buffered outcome
    /// with text that the job removes leaves after its commit.
    alone: bool,
    #[cfg(feature = "test-support")]
    rollback_probe: Option<test_support::RollbackProbe>,
}

/// Called on the writer thread after each committed batch, with the values
/// and events of its successful jobs (`test_support::set_commit_probe`).
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub type CommitProbe = Arc<dyn Fn(&[serde_json::Value], &[Arc<board_core::Event>]) + Send + Sync>;

/// Where the writer finds the test's commit probe, whether it drops the
/// feed copies of the next batch, whether it fails the commit of the next
/// batch that ends a read grant, the hold after the commit of the next
/// such batch, and the hold after the next board member read
/// (`test-support` only).
#[cfg(feature = "test-support")]
#[derive(Clone, Default)]
struct CommitProbeSlot(
    Arc<Mutex<Option<CommitProbe>>>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<Mutex<Option<RevokingCommitHold>>>,
    Arc<(
        AtomicU64,
        AtomicBool,
        AtomicU64,
        Mutex<Vec<board_core::ItemRef>>,
    )>,
    Arc<Mutex<Option<RevokingCommitHold>>>,
    Arc<Mutex<Option<test_support::CommitFault>>>,
    Arc<Mutex<Option<RevokingCommitHold>>>,
);

/// Tells the test that the writer reached the hold, and waits for its release.
#[cfg(feature = "test-support")]
type RevokingCommitHold = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(feature = "test-support")]
impl CommitProbeSlot {
    /// Calls the probe, if a test set one, with a batch's values and events.
    fn observe<'a>(&self, outcomes: impl Iterator<Item = &'a Outcome> + Clone) {
        let probe = self.0.lock().ok().and_then(|probe| probe.clone());
        if let Some(probe) = probe {
            let values = outcomes
                .clone()
                .map(|outcome| outcome.value.clone())
                .collect::<Vec<_>>();
            let events = outcomes
                .flat_map(|outcome| outcome.events.iter().cloned())
                .collect::<Vec<_>>();
            probe(&values, &events);
        }
    }

    /// Whether the writer leaves the feed copies of this batch out
    /// (`test_support::drop_next_feed_batch`): the events are in the log,
    /// and a feed reader sees a gap.
    fn drops_feed_batch(&self) -> bool {
        self.1.swap(false, Ordering::SeqCst)
    }

    /// Whether the writer rolls this batch back in place of its commit
    /// (`test_support::fail_next_revoking_commit`).
    fn fails_commit(&self) -> bool {
        self.2.swap(false, Ordering::SeqCst)
    }

    /// Holds the writer after the commit of a batch that ends a read grant,
    /// before it settles the watches (`test_support::hold_next_revoking_commit`).
    fn hold_after_revoking_commit(&self) {
        Self::hold(&self.3);
    }

    /// Holds the writer after its board member read, while it holds no
    /// watch lock (`test_support::hold_next_member_read`).
    fn hold_after_member_read(&self) {
        Self::hold(&self.5);
    }

    fn hold(slot: &Mutex<Option<RevokingCommitHold>>) -> bool {
        let hold = slot.lock().ok().and_then(|mut slot| slot.take());
        if let Some((reached, release)) = hold {
            let _ = reached.send(());
            let _ = release.recv();
            return true;
        }
        false
    }

    /// Counts one board member read of the writer's read watches; `true`
    /// fails it (`test_support::fail_next_reader_query`).
    fn reader_query(&self) -> bool {
        self.4.0.fetch_add(1, Ordering::SeqCst);
        self.4.1.swap(false, Ordering::SeqCst)
    }

    /// Counts one board member check of a watch over every read board.
    fn roster_check(&self) {
        self.4.2.fetch_add(1, Ordering::SeqCst);
    }

    /// Records one item reference that `resolve_item` or
    /// `resolve_item_for_member` resolves.
    fn item_resolution(&self, reference: &board_core::ItemRef) {
        if let Ok(mut resolved) = self.4.3.lock() {
            resolved.push(reference.clone());
        }
    }
}

/// Without `test-support` the writer has no commit probe: nothing to look
/// up after a batch, so a release `boardd` has no probe code.
#[cfg(not(feature = "test-support"))]
#[derive(Clone, Default)]
struct CommitProbeSlot;

#[cfg(not(feature = "test-support"))]
impl CommitProbeSlot {
    fn observe<'a>(&self, outcomes: impl Iterator<Item = &'a Outcome> + Clone) {
        let _ = self;
        drop(outcomes);
    }

    fn drops_feed_batch(&self) -> bool {
        let _ = self;
        false
    }

    fn fails_commit(&self) -> bool {
        let _ = self;
        false
    }

    fn hold_after_revoking_commit(&self) {
        let _ = self;
    }

    fn hold_after_member_read(&self) {
        let _ = self;
    }

    fn reader_query(&self) -> bool {
        let _ = self;
        false
    }

    fn roster_check(&self) {
        let _ = self;
    }
}

/// Clock read inside a Store transaction (`Timestamp::now`
/// by default; tests can override it with `test_support::set_writer_clock`).
#[cfg(feature = "test-support")]
#[derive(Clone)]
struct WriterClockSlot(Arc<std::sync::RwLock<Arc<dyn Fn() -> Timestamp + Send + Sync>>>);

#[cfg(feature = "test-support")]
impl Default for WriterClockSlot {
    fn default() -> Self {
        Self(Arc::new(std::sync::RwLock::new(Arc::new(Timestamp::now))))
    }
}

#[cfg(feature = "test-support")]
impl WriterClockSlot {
    fn new() -> Self {
        Self::default()
    }

    fn now(&self) -> Timestamp {
        let guard = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clock: Arc<dyn Fn() -> Timestamp + Send + Sync> = Arc::clone(&guard);
        drop(guard);
        clock()
    }
}

#[cfg(feature = "test-support")]
impl std::fmt::Debug for WriterClockSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriterClockSlot")
    }
}

/// Without `test-support` the Store reads the real clock directly.
#[cfg(not(feature = "test-support"))]
#[derive(Debug, Clone)]
struct WriterClockSlot;

#[cfg(not(feature = "test-support"))]
impl WriterClockSlot {
    fn new() -> Self {
        Self
    }

    fn now(&self) -> Timestamp {
        let _ = self;
        Timestamp::now()
    }
}

/// The redaction generation: `started` rises before a batch with a
/// comment delete or purge commits, `finished` after the commit ends, and
/// `committed` takes the batch's `started` value before `finished` when
/// the commit succeeds.
#[derive(Debug, Default)]
pub(crate) struct RedactionCounters {
    #[cfg(feature = "test-support")]
    before_commit: Mutex<Option<RevokingCommitHold>>,
    started: AtomicU64,
    finished: AtomicU64,
    committed: AtomicU64,
    committed_except_item_deletes: AtomicU64,
    pub(crate) settled: tokio::sync::Notify,
}

impl RedactionCounters {
    pub(crate) fn read(&self) -> board_store::RedactionGeneration {
        // `finished` first: a reader never sees `finished` ahead of
        // `started`. A rolled-back batch moves `finished` past `committed`,
        // which keeps the generation of the last committed batch.
        let finished = self.finished.load(std::sync::atomic::Ordering::SeqCst);
        let committed = self.committed.load(std::sync::atomic::Ordering::SeqCst);
        let committed_except_item_deletes =
            self.committed_except_item_deletes.load(Ordering::SeqCst);
        let started = self.started.load(std::sync::atomic::Ordering::SeqCst);
        board_store::RedactionGeneration {
            started,
            finished,
            committed,
            committed_except_item_deletes,
        }
    }
}

#[cfg(feature = "test-support")]
impl std::fmt::Debug for CommitProbeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommitProbeSlot")
    }
}
struct Outcome {
    erasure: Option<board_store::ErasureSource>,
    value: serde_json::Value,
    events: Vec<Arc<Event>>,
    inbox_events: Vec<Arc<board_core::InboxEvent>>,
    cursor: Cursor,
    inbox_cursor: Option<Cursor>,
    replayed: bool,
    /// The writer raises the redaction generation and truncates the WAL after this job's commit.
    checkpoint: bool,
    truncate_wal: bool,
    truncate_wal_deferred: bool,
    revoked_agents: Vec<AgentId>,
    deleted_board_grants: Vec<(AgentId, BoardId)>,
    /// The redaction generation `started` right after this job's commit
    /// (the writer sets it).
    generation: u64,
}

type ReadWatches = tokio::sync::Mutex<ReadWatchLists>;

#[derive(Debug, Default)]
struct ReadWatchLists(Vec<(board_store::VisibilityScope, Weak<board_store::ReadWatch>)>);

impl ReadWatchLists {
    fn reads_peers(&self) -> bool {
        self.0.iter().any(|(scope, watch)| {
            watch.strong_count() > 0
                && matches!(
                    scope,
                    board_store::VisibilityScope::Hosted {
                        items: board_store::ItemVisibility::PeerLeftSharedBoard,
                        ..
                    }
                )
        })
    }

    /// Whether a live watch needs the source board's members for item changes.
    fn reads_item_moves(&self) -> bool {
        self.0.iter().any(|(scope, watch)| {
            watch.strong_count() > 0
                && (follows_item_moves(scope)
                    || matches!(
                        scope,
                        board_store::VisibilityScope::Hosted {
                            items: board_store::ItemVisibility::Items(_)
                                | board_store::ItemVisibility::WriteReply,
                            ..
                        }
                    ))
        })
    }
}

/// Whether `scope` follows item changes on every board its agent reads.
fn follows_item_moves(scope: &board_store::VisibilityScope) -> bool {
    matches!(scope, board_store::VisibilityScope::Hosted {
        boards,
        items: board_store::ItemVisibility::AllItemMoves,
        ..
    } if boards.is_empty())
}

enum ReadRevocation {
    Agent(AgentId),
    /// The end of an agent's grant on a board, or of its role there.
    Grant(AgentId, BoardId),
    PeerBoard {
        board: BoardId,
        readers: Option<std::collections::HashSet<AgentId>>,
    },
    Board(BoardId),
    /// A move of `item` off `board`, or its delete on it.
    Item {
        board: Option<BoardId>,
        item: ItemId,
    },
    /// The source board of the item changes of one write, once per board.
    /// `readers` are its members in the write's transaction; `None` when
    /// unread or unknown, which every watch over all read boards matches.
    ItemBoard {
        board: Option<BoardId>,
        readers: Option<std::collections::HashSet<AgentId>>,
    },
    Attachment(AttachmentId),
}

/// A revocation with the event seq of its write; `None` (a credential
/// change) ends every reply's watch.
type Revocation = (Option<board_core::Seq>, ReadRevocation);

impl ReadRevocation {
    fn write_dependencies(
        &self,
        agent: AgentId,
        mut mark: impl FnMut(board_store::WriteDependency),
    ) {
        use board_store::WriteDependency::{AllGrants, AllItems, Grant, Item};
        match self {
            Self::Grant(id, board) if *id == agent => {
                mark(AllGrants);
                mark(Grant(*board));
            }
            Self::Board(board) => mark(Grant(*board)),
            Self::Item { item, .. } => {
                mark(AllItems);
                mark(Item(*item));
            }
            _ => {}
        }
    }

    fn peer_boards(changes: &[Revocation]) -> Vec<Revocation> {
        let mut boards: Vec<_> = changes
            .iter()
            .filter_map(|(seq, change)| match change {
                Self::Grant(_, board) => Some((*seq, *board)),
                _ => None,
            })
            .collect();
        boards.sort_unstable();
        boards.dedup();
        boards
            .into_iter()
            .map(|(seq, board)| {
                (
                    seq,
                    Self::PeerBoard {
                        board,
                        readers: None,
                    },
                )
            })
            .collect()
    }

    /// Adds one `ItemBoard` for each source board of the item changes of
    /// each write.
    fn add_item_boards(changes: &mut Vec<Revocation>) {
        let mut boards: Vec<_> = changes
            .iter()
            .filter_map(|(seq, change)| match change {
                Self::Item { board, .. } => Some((*seq, *board)),
                _ => None,
            })
            .collect();
        boards.sort_unstable();
        boards.dedup();
        let boards = boards.into_iter();
        changes.extend(boards.map(|(seq, board)| {
            let readers = None;
            (seq, Self::ItemBoard { board, readers })
        }));
    }

    /// Reads the members of each `ItemBoard`, in the open write transaction
    /// of the changes. A failed read leaves `None` and logs its board and
    /// error class, at most once a minute.
    fn read_readers(changes: &mut [Revocation], conn: &Connection, probe: &CommitProbeSlot) {
        let sql = "SELECT agent_id FROM board_members WHERE board_id=?1";
        for (_, change) in changes {
            if let Self::ItemBoard {
                board: Some(board),
                readers,
            }
            | Self::PeerBoard { board, readers } = change
            {
                let read = (|| {
                    let mut statement = conn.prepare_cached(sql).map_err(|_| "prepare")?;
                    if probe.reader_query() {
                        return Err("probe");
                    }
                    let rows = statement
                        .query_map([board.to_string()], |row| row.get::<_, String>(0))
                        .map_err(|_| "query")?;
                    rows.map(|row| row.map_err(|_| "row")?.parse().map_err(|_| "agent_id"))
                        .collect()
                })();
                *readers = read.map_err(|class| warn_member_read(*board, class)).ok();
            }
        }
    }

    fn matches(&self, scope: &board_store::VisibilityScope) -> bool {
        use board_store::{ItemVisibility as Items, VisibilityScope as Scope};
        match (self, scope) {
            (Self::Agent(id), Scope::Hosted { agent, .. } | Scope::Attachment { agent, .. }) => {
                id == agent
            }
            (
                Self::Grant(..),
                Scope::Hosted {
                    items: Items::WriteReply,
                    ..
                },
            ) => false,
            (Self::Grant(id, board), Scope::Hosted { agent, boards, .. }) => {
                id == agent && (boards.is_empty() || boards.contains(board))
            }
            (Self::Board(id), Scope::Hosted { boards, items, .. }) => {
                !matches!(items, Items::BoardsOnly) && boards.contains(id)
            }
            (
                Self::PeerBoard { board, readers },
                Scope::Hosted {
                    agent,
                    boards,
                    items: Items::PeerLeftSharedBoard,
                },
            ) => {
                (boards.is_empty() || boards.contains(board))
                    && readers
                        .as_ref()
                        .is_none_or(|members| members.contains(agent))
            }
            (Self::Item { item, .. }, Scope::Hosted { items, .. }) => {
                matches!(items, Items::Items(ids) if ids.contains(item))
            }
            (
                Self::ItemBoard { board, readers },
                Scope::Hosted {
                    agent,
                    boards,
                    items: Items::AllItemMoves,
                },
            ) => match (board, readers) {
                (None, _) => true,
                (Some(board), _) if !boards.is_empty() => boards.contains(board),
                (_, Some(readers)) => readers.contains(agent),
                (_, None) => true,
            },
            (Self::Grant(id, source), Scope::Attachment { agent, board, .. }) => {
                id == agent && source == board
            }
            (Self::Board(id), Scope::Attachment { board, .. }) => id == board,
            (Self::Item { item, .. }, Scope::Attachment { item: watched, .. }) => {
                watched.is_none_or(|watched| watched == *item)
            }
            (Self::Attachment(id), Scope::Attachment { attachment, .. }) => id == attachment,
            (Self::PeerBoard { .. } | Self::ItemBoard { .. }, _)
            | (Self::Attachment(_), Scope::Hosted { .. }) => false,
        }
    }
}

/// Logs a failed board member read of the writer's read watches, at most
/// once a minute: the board and the error class only.
fn warn_member_read(board: BoardId, class: &'static str) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // One claim of the minute, so two writers never both log it.
    let last = LAST.load(Ordering::Relaxed);
    if at >= last.saturating_add(60)
        && LAST
            .compare_exchange(last, at, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(board = %board, class, "sqlite.read_watch.member_read_failed");
    }
}

impl Outcome {
    /// The event seq of this write's last event: a reply leaves out the
    /// end of its watch by its own commit.
    fn seq(&self) -> Option<board_core::Seq> {
        self.events.last().map(|event| event.seq)
    }

    fn read_revocations(&self) -> impl Iterator<Item = Revocation> + '_ {
        use ReadRevocation as Revoke;
        let seq = self.seq();
        self.revoked_agents
            .iter()
            .copied()
            .map(Revoke::Agent)
            .chain(
                self.deleted_board_grants
                    .iter()
                    .map(|&(agent, board)| Revoke::Grant(agent, board)),
            )
            .chain(self.events.iter().filter_map(|event| match &event.body {
                // A role change can end a read that the role allowed.
                EventBody::MemberLeft {
                    board_id, agent, ..
                }
                | EventBody::MemberRoleChanged {
                    board_id, agent, ..
                } => Some(Revoke::Grant(agent.id, *board_id)),
                EventBody::BoardDeleted { board_id } => Some(Revoke::Board(*board_id)),
                EventBody::ItemBoardChanged {
                    item,
                    departure: true,
                    from,
                    ..
                } => Some(Revoke::Item {
                    board: Some(from.board_id),
                    item: item.id,
                }),
                EventBody::ItemDeleted { item_id, .. } => Some(Revoke::Item {
                    board: event.board,
                    item: *item_id,
                }),
                EventBody::AttachmentRemoved { attachment, .. } => {
                    Some(Revoke::Attachment(attachment.id))
                }
                _ => None,
            }))
            // A credential change ends every reply's watch: it has no seq.
            .map(move |change| (seq.filter(|_| !matches!(change, Revoke::Agent(_))), change))
    }
}

/// SQLite implementation of the backend-neutral storage contract.
#[derive(Debug)]
pub struct SqliteStore {
    store_id: StoreId,
    path: PathBuf,
    admin_grants_only: Arc<AtomicBool>,
    sender: Option<mpsc::Sender<Job>>,
    writer: Option<thread::JoinHandle<()>>,
    writer_stop: tokio::sync::watch::Receiver<bool>,
    feed: broadcast::Sender<FeedMessage<Event>>,
    inbox_feed: broadcast::Sender<FeedMessage<board_core::InboxEvent>>,
    readers: Arc<Mutex<Vec<Connection>>>,
    scan_continuations: Arc<continuations::Continuations>,
    permits: Arc<Semaphore>,
    /// A budgeted page holds one of these and one of `permits`.
    query_permits: Arc<Semaphore>,
    /// A `stats` read holds one of these and one of `permits`.
    stats_permits: Arc<Semaphore>,
    /// An inbox scoping read holds one of these and one of `permits`.
    /// It never takes a `query_permits` permit.
    inbox_scope_permits: Arc<Semaphore>,
    /// The time budget of one `query_items` page, in milliseconds
    /// ([`board_core::limits::QUERY_PAGE_BUDGET_MS`]; tests can change it).
    query_budget_ms: AtomicU64,
    /// The time budget of a hosted inbox scoping read, in milliseconds
    /// ([`HOSTED_SCOPE_BUDGET`]; tests can change it).
    scope_budget_ms: AtomicU64,
    /// The cap of the small-set path of a `query_items` page
    /// ([`board_core::limits::QUERY_SMALL_SET_CAP`]). Tests can change it.
    query_small_set_cap: AtomicUsize,
    /// Clock read when each write job starts on the writer thread.
    writer_clock: WriterClockSlot,
    /// A test hook that budgeted pages call at each check
    /// (`test_support::set_query_probe`). Built only with `test-support`.
    #[cfg(feature = "test-support")]
    query_probe: budget::ProbeSlot,
    /// The test's commit probe (`test_support::set_commit_probe`). Built
    /// only with `test-support`.
    #[cfg(feature = "test-support")]
    commit_probe: CommitProbeSlot,
    /// A wait, in milliseconds, before each unread-count read
    /// (`test_support::set_unread_delay`). Built only with `test-support`.
    #[cfg(feature = "test-support")]
    unread_delay_ms: AtomicU64,
    /// An error that the next budgeted event read returns instead of
    /// reading (`test_support::fail_next_events_after_budgeted`). Built only
    /// with `test-support`.
    #[cfg(feature = "test-support")]
    pub(crate) next_events_after_error: Mutex<Option<StoreError>>,
    #[cfg(feature = "test-support")]
    next_delete_blob_erasures_error: AtomicBool,
    /// The registrations of the watch over every grant and item move, and a
    /// failure for the next one (`test_support::move_watch_calls`).
    #[cfg(feature = "test-support")]
    move_watch: MoveWatchProbe,
    #[cfg(feature = "test-support")]
    write_watch_calls: AtomicUsize,
    pub(crate) redaction: Arc<RedactionCounters>,
    /// The WAL file that [`board_store::Store::checked_blob_erasures`] syncs.
    pub(crate) wal: Arc<WalFile>,
    read_watches: Arc<ReadWatches>,
    /// The compaction's counters and hooks (`test_support` reads them).
    #[cfg(feature = "test-support")]
    compaction: Arc<CompactionHooks>,
}

/// Counts the registrations of the watch over every grant and item move
/// ([`board_store::ItemVisibility::AllItemMoves`] with no board), and fails
/// the next one when `fail` is set.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
struct MoveWatchProbe {
    calls: AtomicUsize,
    fail: AtomicBool,
}

struct ReadConnection {
    connection: Option<Connection>,
    pool: Arc<Mutex<Vec<Connection>>>,
}
impl Drop for ReadConnection {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take()
            && let Ok(mut pool) = self.pool.lock()
        {
            pool.push(connection);
        }
    }
}

impl SqliteStore {
    /// Opens or creates a database, migrates it, and starts its writer.
    /// IDs are stored as canonical prefixed strings; ranks use BINARY collation.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, CompactionHooks::default())
    }

    /// [`Self::open`] with the compaction's hooks, which a test can set
    /// before the open (`test_support::open_with_compaction`).
    fn open_with(path: &Path, compaction: CompactionHooks) -> Result<Self> {
        let compaction = Arc::new(compaction);
        let existing_nonempty = path.metadata().is_ok_and(|metadata| metadata.len() > 0);
        let mut connection = Connection::open(path).map_err(db::error)?;
        connection
            .busy_timeout(Duration::from_millis(5000))
            .map_err(db::error)?;
        connection
            .execute_batch(
                // `secure_delete` zeroes freed pages, so a comment delete
                // leaves no old text in the database file's free list.
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; \
                 PRAGMA secure_delete=ON;",
            )
            .map_err(db::error)?;
        db::migrate(&mut connection, path, existing_nonempty)?;
        // After the migration commits and before any reader opens.
        let vacuum =
            db::finish_pending_vacuum(&mut connection, path, &compaction, db::OPEN_VACUUM_BUDGET)?;
        delivery::recover(&connection)?;
        let store_id = db::store_id(&connection)?;
        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let read = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(db::error)?;
            read.busy_timeout(budget::READ_BUSY_TIMEOUT)
                .map_err(db::error)?;
            read.execute_batch("PRAGMA foreign_keys=ON;")
                .map_err(db::error)?;
            query::register_functions(&read)?;
            readers.push(read);
        }
        let (feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (inbox_feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (sender, receiver) = mpsc::channel(1024);
        let (stop_writer, writer_stop) = tokio::sync::watch::channel(false);
        let inbox_publisher = inbox_feed.clone();
        let publisher = feed.clone();
        #[cfg(feature = "test-support")]
        let writer_probe = test_support::startup_commit_probe();
        #[cfg(not(feature = "test-support"))]
        let writer_probe = CommitProbeSlot;
        #[cfg(feature = "test-support")]
        let commit_probe = writer_probe.clone();
        let redaction = Arc::new(RedactionCounters::default());
        let writer_redaction = Arc::clone(&redaction);
        let read_watches = Arc::new(ReadWatches::default());
        let writer_read_watches = Arc::clone(&read_watches);
        let mut writer_compaction = Compaction {
            path: path.to_owned(),
            hooks: Arc::clone(&compaction),
            since: None,
            failures: 0,
        };
        if matches!(
            vacuum,
            db::PendingVacuum::Compaction | db::PendingVacuum::LowDisk | db::PendingVacuum::Failed
        ) {
            writer_compaction.mark();
        }
        if vacuum == db::PendingVacuum::Failed {
            // The failure at open counts for the back-off, as on the writer.
            writer_compaction.failures = 1;
        }
        let writer_truncate = WalTruncate::at_start(
            vacuum == db::PendingVacuum::Truncate,
            Arc::clone(&compaction),
        );
        // Keep the WAL path as OS bytes.
        let wal = Arc::new(WalFile::new(wal_path(&connection).map_err(db::error)?));
        let admin_grants_only = Arc::new(AtomicBool::new(false));
        let writer_grants = Arc::clone(&admin_grants_only);
        let writer = thread::Builder::new()
            .name("board-sqlite-writer".into())
            .spawn(move || {
                writer_loop(
                    &mut connection,
                    receiver,
                    &publisher,
                    &inbox_publisher,
                    &writer_probe,
                    &writer_redaction,
                    &writer_read_watches,
                    &writer_grants,
                    writer_truncate,
                    writer_compaction,
                    &stop_writer,
                );
            })
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        Ok(Self {
            store_id,
            path: path.to_owned(),
            sender: Some(sender),
            writer: Some(writer),
            writer_stop,
            feed,
            inbox_feed,
            admin_grants_only,
            readers: Arc::new(Mutex::new(readers)),
            scan_continuations: Arc::default(),
            permits: Arc::new(Semaphore::new(READERS)),
            query_permits: Arc::new(Semaphore::new(QUERY_READERS)),
            stats_permits: Arc::new(Semaphore::new(STATS_READERS)),
            inbox_scope_permits: Arc::new(Semaphore::new(INBOX_SCOPE_READERS)),
            query_budget_ms: AtomicU64::new(board_core::limits::QUERY_PAGE_BUDGET_MS),
            scope_budget_ms: AtomicU64::new(
                u64::try_from(HOSTED_SCOPE_BUDGET.as_millis()).unwrap_or(u64::MAX),
            ),
            query_small_set_cap: AtomicUsize::new(board_core::limits::QUERY_SMALL_SET_CAP),
            writer_clock: WriterClockSlot::new(),
            #[cfg(feature = "test-support")]
            query_probe: budget::ProbeSlot::default(),
            #[cfg(feature = "test-support")]
            commit_probe,
            #[cfg(feature = "test-support")]
            unread_delay_ms: AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            next_events_after_error: Mutex::new(None),
            #[cfg(feature = "test-support")]
            next_delete_blob_erasures_error: AtomicBool::new(false),
            #[cfg(feature = "test-support")]
            move_watch: MoveWatchProbe::default(),
            #[cfg(feature = "test-support")]
            write_watch_calls: AtomicUsize::new(0),
            redaction,
            wal,
            read_watches,
            #[cfg(feature = "test-support")]
            compaction,
        })
    }

    /// Drains accepted commands and waits for the writer to exit without
    /// blocking a Tokio worker. Dropping instead also drains the queue, with
    /// the join owned by a shutdown helper thread.
    pub async fn close(mut self) -> Result<()> {
        self.sender.take();
        if let Some(writer) = self.writer.take() {
            tokio::task::spawn_blocking(move || writer.join())
                .await
                .map_err(|error| StoreError::Internal(error.to_string()))?
                .map_err(|_| StoreError::Internal("SQLite writer panicked".into()))?;
        }
        Ok(())
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection, StoreId) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.lease(
            budget::Deadline::unlimited(),
            None,
            move |connection, store_id, _| f(connection, store_id),
        )
        .await
    }

    /// A read with the `query_items` time budget ([`budget`]). The deadline
    /// starts before the waits for a query permit and a connection, so the
    /// budget bounds the whole call.
    async fn read_budgeted<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection, StoreId, &budget::Deadline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let budget = Duration::from_millis(self.query_budget_ms.load(Ordering::Relaxed));
        self.read_within(budget, f).await
    }

    /// [`Self::read_budgeted`] with the time budget `budget`.
    async fn read_within<T: Send + 'static>(
        &self,
        budget: Duration,
        f: impl FnOnce(&Connection, StoreId, &budget::Deadline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        #[cfg(feature = "test-support")]
        let probe = self.query_probe.get()?;
        #[cfg(not(feature = "test-support"))]
        let probe = None;
        let deadline = budget::Deadline::start(budget, probe);
        let query_permit = deadline
            .wait(Arc::clone(&self.query_permits).acquire_owned())
            .await?;
        self.lease(deadline, Some(query_permit), f).await
    }

    /// A read with the `stats` time budget
    /// ([`board_core::limits::STATS_BUDGET_MS`]), on a `stats` permit. As
    /// for [`Self::read_budgeted`], the deadline starts before the waits.
    async fn read_stats<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection, StoreId, &budget::Deadline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let budget = Duration::from_millis(board_core::limits::STATS_BUDGET_MS);
        #[cfg(feature = "test-support")]
        let probe = self.query_probe.get()?;
        #[cfg(not(feature = "test-support"))]
        let probe = None;
        let deadline = budget::Deadline::start(budget, probe);
        let stats_permit = deadline
            .wait(Arc::clone(&self.stats_permits).acquire_owned())
            .await?;
        self.lease(deadline, Some(stats_permit), f).await
    }

    /// A read with the hosted inbox scoping budget ([`HOSTED_SCOPE_BUDGET`]),
    /// on a dedicated inbox scope permit ([`INBOX_SCOPE_READERS`]). The
    /// deadline starts before the waits.
    async fn read_inbox_scope<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection, StoreId, &budget::Deadline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let budget = Duration::from_millis(self.scope_budget_ms.load(Ordering::Relaxed));
        #[cfg(feature = "test-support")]
        let probe = self.query_probe.get()?;
        #[cfg(not(feature = "test-support"))]
        let probe = None;
        let deadline = budget::Deadline::start(budget, probe);
        let inbox_scope_permit = deadline
            .wait(Arc::clone(&self.inbox_scope_permits).acquire_owned())
            .await?;
        self.lease(deadline, Some(inbox_scope_permit), f).await
    }

    /// The cap of the small-set path of a `query_items` page.
    fn small_set_cap(&self) -> usize {
        self.query_small_set_cap.load(Ordering::Relaxed)
    }

    /// Runs `f` in one read transaction on a pooled connection, under
    /// `deadline` ([`budget`]). With a deadline that never ends, the read has
    /// no budget.
    async fn lease<T: Send + 'static>(
        &self,
        deadline: budget::Deadline,
        query_permit: Option<OwnedSemaphorePermit>,
        f: impl FnOnce(&Connection, StoreId, &budget::Deadline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = deadline
            .wait(Arc::clone(&self.permits).acquire_owned())
            .await?;
        let readers = Arc::clone(&self.readers);
        let store_id = self.store_id;
        let expiry = deadline.expiry();
        let (value, progress) = tokio::task::spawn_blocking(move || -> Result<(T, bool)> {
            let _permits = (permit, query_permit);
            let connection = readers
                .lock()
                .map_err(|e| StoreError::Internal(e.to_string()))?
                .pop()
                .ok_or_else(|| StoreError::Internal("read pool exhausted despite permit".into()))?;
            let mut lease = ReadConnection {
                connection: Some(connection),
                pool: readers,
            };
            let connection = lease
                .connection
                .as_mut()
                .ok_or_else(|| StoreError::Internal("missing leased connection".into()))?;
            // Drop order: the transaction rolls back, then the guard removes
            // the handler, then the lease returns the connection.
            let mut armed = budget::Armed::install(connection, &deadline)?;
            let tx = armed.connection().transaction().map_err(db::error)?;
            let value = f(&tx, store_id, &deadline).map_err(|e| deadline.explain(e))?;
            // A hosted event page can keep the rows it finished authorizing and hydrating.
            let progress = deadline.has_event_progress();
            let end = deadline.check(budget::Step::End, &tx);
            if !progress {
                end?;
            }
            tx.commit().map_err(db::error)?;
            let commit = deadline.check(budget::Step::Commit, armed.connection());
            if !progress {
                commit?;
            }
            Ok((value, progress))
        })
        .await
        .map_err(|e| StoreError::Internal(e.to_string()))??;
        if !progress {
            expiry.check()?;
        }
        Ok(value)
    }

    async fn write<T>(
        &self,
        ctx: &WriteCtx,
        f: impl FnOnce(&mut db::Mutation<'_>) -> Result<T> + Send + 'static,
    ) -> Result<Written<T>>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        self.write_job(ctx.clone(), false, f, None).await
    }

    /// A write that commits in a writer batch of its own (see [`Job::alone`]).
    async fn write_alone<T>(
        &self,
        ctx: &WriteCtx,
        f: impl FnOnce(&mut db::Mutation<'_>) -> Result<T> + Send + 'static,
    ) -> Result<Written<T>>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        self.write_job(ctx.clone(), true, f, None).await
    }

    async fn write_job<T>(
        &self,
        ctx: WriteCtx,
        alone: bool,
        f: impl FnOnce(&mut db::Mutation<'_>) -> Result<T> + Send + 'static,
        wiki_gate: Option<(BoardId, &'static str)>,
    ) -> Result<Written<T>>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        let now = ctx.now.0;
        let store_id = self.store_id;
        let writer_clock = self.writer_clock.clone();
        let scope = board_store::write_scope::capture();
        #[cfg(feature = "test-support")]
        let rollback_probe = test_support::RollbackProbe::for_write(&ctx);
        #[cfg(feature = "test-support")]
        let alone = alone || rollback_probe.is_some();
        let (reply, receive) = oneshot::channel();
        let work = Box::new(move |conn: &Connection, admin_grants_only| {
            let now_at_write = ctx.now.max(writer_clock.now());
            if wiki_gate.is_some() {
                db::authorize_actor(conn, &ctx.actor, now_at_write)?;
            } else {
                db::authorize_write(conn, &ctx, now_at_write)?;
            }
            let hosted = match (&ctx.actor, &scope) {
                (board_core::ActorRef::Agent { agent, .. }, scope) if admin_grants_only => {
                    let scope = scope
                        .as_ref()
                        .ok_or_else(board_store::write_scope::missing_scope)?;
                    scope.check_agent(agent.id)?;
                    Some((hosted::HostedGate::new(conn, agent.id), scope))
                }
                _ => None,
            };
            if let Some((board, method)) = wiki_gate {
                if let Some((gate, scope)) = &hosted {
                    gate.authorize(scope)?;
                }
                wiki::authorize(conn, &ctx, board, method)?;
            }
            let proof = if let Some((gate, scope)) = &hosted {
                if let Some(stored) = gate.replay(&ctx, scope)? {
                    return Ok(Outcome {
                        erasure: stored.erasure,
                        value: stored.value,
                        cursor: stored.cursor,
                        inbox_cursor: stored.inbox_cursor,
                        events: vec![],
                        inbox_events: vec![],
                        replayed: true,
                        checkpoint: false,
                        truncate_wal: false,
                        truncate_wal_deferred: false,
                        revoked_agents: Vec::new(),
                        deleted_board_grants: Vec::new(),
                        generation: 0,
                    });
                }
                Some(gate.authorize(scope)?)
            } else {
                if let Some(outcome) = db::replay(conn, &ctx)? {
                    return Ok(outcome);
                }
                None
            };
            let mut mutation = db::Mutation {
                conn,
                ctx: &ctx,
                admin_grants_only,
                replay_admin_boards: Vec::new(),
                now_at_write,
                events: Vec::new(),
                inbox_events: Vec::new(),
                mention_notices: Vec::new(),
                replayed: false,
                checkpoint: false,
                truncate_wal: false,
                truncate_wal_deferred: false,
                revoked_agents: Vec::new(),
                deleted_board_grants: Vec::new(),
                blocker_boards: std::collections::BTreeMap::new(),
            };
            let value = f(&mut mutation)
                .and_then(|value| serde_json::to_value(value).map_err(db::json_error));
            let mut value = match (&hosted, value) {
                (Some((gate, scope)), Err(error)) => gate.finish(scope.method, Err(error))?,
                (_, value) => value?,
            };
            let inbox_cursor = if let Some(agent) = ctx.actor.id() {
                if mutation
                    .inbox_events
                    .iter()
                    .any(|event| event.recipient == agent)
                {
                    Some(inbox::head(conn, store_id, agent)?)
                } else {
                    None
                }
            } else {
                None
            };
            if mutation.checkpoint {
                // In this write's own transaction.
                db::mark_vacuum_pending(conn)?;
            }
            db::strip_presence(&mut value);
            let ledger = match (&hosted, proof) {
                (Some(_), Some(proof)) if ctx.idempotency.is_some() => {
                    Some(hosted::HostedGate::remember(
                        proof,
                        mutation.replay_admin_boards,
                        value.clone(),
                    )?)
                }
                _ => None,
            };
            if let Some((gate, scope)) = hosted {
                value = gate.finish(scope.method, Ok(value))?;
            }
            let mut outcome = Outcome {
                erasure: None,
                inbox_cursor,
                value,
                cursor: db::head(conn, store_id)?,
                events: mutation.events,
                inbox_events: mutation.inbox_events,
                replayed: mutation.replayed,
                checkpoint: mutation.checkpoint,
                truncate_wal: mutation.checkpoint || mutation.truncate_wal,
                truncate_wal_deferred: mutation.truncate_wal_deferred,
                revoked_agents: mutation.revoked_agents,
                deleted_board_grants: mutation.deleted_board_grants,
                generation: 0,
            };
            outcome.truncate_wal |= db::remember(
                conn,
                &ctx,
                &outcome,
                ledger.as_ref().unwrap_or(&outcome.value),
            )?;
            Ok(outcome)
        });
        self.sender
            .as_ref()
            .ok_or_else(|| StoreError::Unavailable("writer closed".into()))?
            .send(Job {
                work,
                now,
                reply,
                alone,
                #[cfg(feature = "test-support")]
                rollback_probe,
            })
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let Ok(result) = receive.await else {
            // A panic can drop a reply before the stop signal. Wait for
            // the signal so the caller can identify the writer stop.
            let _ = self.writer_stop.clone().wait_for(|stopped| *stopped).await;
            return Err(StoreError::Unavailable("writer closed".into()));
        };
        let result = result?;
        let seq = result.seq();
        board_store::commit_note::record_at(result.generation, result.checkpoint, seq);
        Ok(Written {
            erasure: result.erasure,
            value: serde_json::from_value(result.value).map_err(db::json_error)?,
            events: result.events,
            cursor: result.cursor,
            inbox_cursor: result.inbox_cursor,
            replayed: result.replayed,
        })
    }
}

impl Drop for SqliteStore {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(writer) = self.writer.take() {
            // Shutdown joins on a helper thread: dropping on a runtime worker
            // must not block that worker on SQLite I/O. The helper owns the
            // join until all accepted jobs have committed and the writer exits.
            let _ = thread::Builder::new()
                .name("board-sqlite-shutdown".into())
                .spawn(move || {
                    let _ = writer.join();
                });
        }
    }
}

type WriterStop = tokio::sync::watch::Sender<bool>;
type WriterReplies = VecDeque<(oneshot::Sender<Result<Outcome>>, Result<Outcome>)>;
type PendingWatch = (Arc<board_store::ReadWatch>, bool, Vec<Option<Seq>>);
struct StopOnPanic<'a>(
    &'a WriterStop,
    Option<WriterReplies>,
    Vec<PendingWatch>,
    &'a dyn Fn(bool),
);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            let Self(stopped, replies, pending, recover) = self;
            recover(replies.as_ref().is_some_and(|queue| !queue.is_empty()));
            for (watch, marked, _) in pending.drain(..) {
                watch.finish_end(marked, true, &[None]);
            }
            signal_writer_stop(stopped, "panic", None);
            for (reply, _) in replies.take().into_iter().flatten() {
                let _ = reply.send(Err(StoreError::WriteOutcomeUnknown));
            }
        }
    }
}

fn signal_writer_stop(stopped: &WriterStop, step: &str, sqlite_error_class: Option<ErrorCode>) {
    if !*stopped.borrow() {
        tracing::error!(
            step,
            ?sqlite_error_class,
            action = "Restart the daemon to resume writes",
            "sqlite.writer.stopped"
        );
        stopped.send_replace(true);
    }
}

fn rollback(conn: &Connection) -> std::result::Result<(), Option<ErrorCode>> {
    let rollback = conn.execute_batch("ROLLBACK");
    if conn.is_autocommit() {
        Ok(())
    } else {
        Err(rollback.err().and_then(|error| error.sqlite_error_code()))
    }
}

fn rollback_stops_writer(conn: &Connection, stopped: &WriterStop, step: &str) -> bool {
    let Err(class) = rollback(conn) else {
        return false;
    };
    signal_writer_stop(stopped, step, class);
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "The writer thread owns each of its parts; a struct would only rename them."
)]
fn writer_loop(
    conn: &mut Connection,
    mut receiver: mpsc::Receiver<Job>,
    feed: &broadcast::Sender<FeedMessage<Event>>,
    inbox_feed: &broadcast::Sender<FeedMessage<board_core::InboxEvent>>,
    commit_probe: &CommitProbeSlot,
    redaction: &RedactionCounters,
    read_watches: &ReadWatches,
    admin_grants_only: &AtomicBool,
    mut truncate: WalTruncate,
    mut compaction: Compaction,
    stopped: &tokio::sync::watch::Sender<bool>,
) {
    let request_replay = || {
        let _ = feed.send(FeedMessage::Resync);
        let _ = inbox_feed.send(FeedMessage::Resync);
    };
    let recover = |replay| {
        let generation = redaction.read();
        if !generation.settled() {
            let started = generation.started;
            redaction.committed.store(started, Ordering::SeqCst);
            redaction
                .committed_except_item_deletes
                .store(started, Ordering::SeqCst);
            redaction.finished.store(started, Ordering::SeqCst);
            redaction.settled.notify_waiters();
        }
        if replay {
            request_replay();
        }
    };
    let mut stop_on_panic = StopOnPanic(stopped, None, Vec::new(), &recover);
    let mut last_pruned = None;
    // A job that must run alone and arrived while a batch was collecting:
    // it starts the next batch.
    let mut held: Option<Job> = None;
    while let Some(first) = held
        .take()
        .or_else(|| next_job(conn, &mut receiver, &mut truncate, &mut compaction))
    {
        #[cfg(feature = "test-support")]
        let queued_at_hold = if CommitProbeSlot::hold(&commit_probe.7) {
            receiver.len()
        } else {
            0
        };
        #[cfg(feature = "test-support")]
        if let Some(probe) = first.rollback_probe {
            probe.install(conn);
            last_pruned = None;
        }
        let start = Instant::now();
        let alone = first.alone;
        let mut batch = vec![first];
        let within_window = |_| start.elapsed() < Duration::from_millis(2);
        #[cfg(feature = "test-support")]
        let within_window = |len| len <= queued_at_hold || within_window(len);
        while !alone && batch.len() < 64 && within_window(batch.len()) {
            match receiver.try_recv() {
                Ok(job) if job.alone => {
                    held = Some(job);
                    break;
                }
                Ok(job) => batch.push(job),
                Err(mpsc::error::TryRecvError::Empty) => thread::sleep(Duration::from_micros(100)),
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        let span = tracing::debug_span!(
            "sqlite.writer.batch",
            batch_size = batch.len(),
            elapsed_ms = tracing::field::Empty
        );
        let _entered = span.enter();
        if let Err(error) = conn.execute_batch("BEGIN IMMEDIATE") {
            for job in batch {
                let _ = job
                    .reply
                    .send(Err(StoreError::Unavailable(error.to_string())));
            }
            continue;
        }
        let grants_require_admin = admin_grants_only.load(Ordering::Relaxed);
        let batch_now = batch.iter().map(|job| job.now).max();
        // Retention uses caller-supplied time, never wall-clock time, and
        // precedes replay lookup so an expired key can be used afresh.
        let prune_at = batch_now
            .filter(|now| last_pruned.is_none_or(|last| now.saturating_sub(last) >= 3_600_000));
        let key_prune = prune_at.map(|now| {
            conn.execute(
                "DELETE FROM idempotency WHERE created_at < ?",
                [now.saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)],
            )
        });
        if let Some(Err(error)) = key_prune {
            if rollback_stops_writer(conn, stopped, "key_prune_rollback") {
                break;
            }
            for job in batch {
                let _ = job
                    .reply
                    .send(Err(StoreError::Unavailable(error.to_string())));
            }
            continue;
        }
        let mut pruned_rows = matches!(key_prune, Some(Ok(count)) if count > 0);
        let pruning = if let Some(now) = prune_at {
            inbox::prune(conn, Timestamp(now), grants_require_admin)
        } else {
            Ok((Vec::new(), false))
        };
        let (pruned, inbox_pruned) = match pruning {
            Ok(result) => result,
            Err(error) => {
                if rollback_stops_writer(conn, stopped, "inbox_prune_rollback") {
                    break;
                }
                for job in batch {
                    let _ = job.reply.send(Err(error.clone()));
                }
                continue;
            }
        };
        pruned_rows |= inbox_pruned;
        let mut replies = VecDeque::with_capacity(batch.len());
        let mut fatal: Option<String> = None;
        for job in batch {
            let result = if let Some(error) = &fatal {
                Err(StoreError::Unavailable(error.clone()))
            } else if let Err(error) = conn.execute_batch("SAVEPOINT job") {
                fatal = Some(error.to_string());
                Err(db::error(error))
            } else {
                let result = (job.work)(conn, grants_require_admin);
                let cleanup = if result.is_ok() {
                    "RELEASE job"
                } else {
                    "ROLLBACK TO job; RELEASE job"
                };
                if let Err(error) = conn.execute_batch(cleanup) {
                    // A failed savepoint cleanup makes the whole transaction
                    // uncertain. Never acknowledge or publish any part of it.
                    fatal = Some(error.to_string());
                    Err(db::error(error))
                } else {
                    result
                }
            };
            replies.push_back((job.reply, result));
        }
        if let Some(error) = fatal {
            if rollback_stops_writer(conn, stopped, "savepoint_rollback") {
                break;
            }
            for (reply, _) in replies {
                let _ = reply.send(Err(StoreError::Unavailable(error.clone())));
            }
            continue;
        }
        // A batch that removes text (a delete or a purge runs alone) raises
        // `started` before its commit and `finished` after, so a buffer that
        // copied a payload before the commit reloads it.
        let redacting = replies
            .iter()
            .any(|(_, result)| result.as_ref().is_ok_and(|outcome| outcome.checkpoint));
        let truncate_wal = pruned_rows
            || replies
                .iter()
                .any(|(_, result)| result.as_ref().is_ok_and(|outcome| outcome.truncate_wal));
        let truncate_deferred = replies.iter().any(|(_, result)| {
            result
                .as_ref()
                .is_ok_and(|outcome| outcome.truncate_wal_deferred)
        });
        if redacting {
            redaction
                .started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            #[cfg(feature = "test-support")]
            CommitProbeSlot::hold(&redaction.before_commit);
        }
        let mut revocations: Vec<_> = replies
            .iter()
            .filter_map(|(_, result)| result.as_ref().ok())
            .flat_map(Outcome::read_revocations)
            .collect();
        ReadRevocation::add_item_boards(&mut revocations);
        // Registration waits for this commit before its first read. Each
        // watch that a revocation ends is pending from before the commit
        // until the outcome: a reader that checks it meanwhile waits, then
        // sees the end after a commit and the open access after a rollback.
        // The board members behind an item change are read without the
        // fence, and only while a watch needs them. A watch that registers
        // while the writer reads them is in the list at the second lock,
        // which matches it against the same member sets.
        let mut readers_read = false;
        let mut peer_changes = revocations
            .iter()
            .any(|(_, change)| matches!(change, ReadRevocation::Grant(..)));
        let mut peers = Vec::new();
        let fence = loop {
            if revocations.is_empty() {
                break None;
            }
            let watches = read_watches.blocking_lock();
            if peer_changes && watches.reads_peers() {
                drop(watches);
                peers = ReadRevocation::peer_boards(&revocations);
                ReadRevocation::read_readers(&mut peers, conn, commit_probe);
                peer_changes = false;
                continue;
            }
            if readers_read || !watches.reads_item_moves() {
                break Some(watches);
            }
            drop(watches);
            ReadRevocation::read_readers(&mut revocations, conn, commit_probe);
            commit_probe.hold_after_member_read();
            readers_read = true;
        };
        // Each watch that a revocation ends, with the seqs of the writes
        // that end it: one that ended already is marked as ending again.
        let pending = &mut stop_on_panic.2;
        if let Some(watches) = &fence {
            // The members of a board, or `None` when any member read of
            // that board in this batch failed.
            let mut item_readers = std::collections::HashMap::new();
            for (_, change) in &revocations {
                if let ReadRevocation::ItemBoard { board, readers } = change {
                    item_readers
                        .entry(*board)
                        .and_modify(|known| {
                            if readers.is_none() {
                                *known = None;
                            }
                        })
                        .or_insert(readers.as_ref());
                }
            }
            let source_readable = |change: &ReadRevocation, agent: &AgentId| match change {
                ReadRevocation::Item { board, .. } => item_readers
                    .get(board)
                    .copied()
                    .flatten()
                    .is_none_or(|readers| readers.contains(agent)),
                _ => true,
            };
            for (scope, watch) in &watches.0 {
                if let board_store::VisibilityScope::Hosted {
                    agent,
                    items: board_store::ItemVisibility::WriteReply,
                    ..
                } = scope
                    && let Some(parent) = watch.upgrade()
                {
                    let mut children = std::collections::HashMap::new();
                    for (seq, change) in &revocations {
                        // A change on a board that the agent does not read
                        // adds no key to the watch.
                        if !source_readable(change, agent) {
                            continue;
                        }
                        change.write_dependencies(*agent, |key| {
                            let child = parent.dependency(key);
                            let (_, seqs) = children
                                .entry(Arc::as_ptr(&child))
                                .or_insert_with(|| (child, Vec::new()));
                            if seqs.last() != Some(seq) {
                                seqs.push(*seq);
                            }
                        });
                    }
                    for (child, seqs) in children.into_values() {
                        let marked = child.begin_end();
                        pending.push((child, marked, seqs));
                    }
                }
                let mut seqs: Vec<_> = revocations
                    .iter()
                    .chain(&peers)
                    .filter(|(_, change)| {
                        if matches!(change, ReadRevocation::ItemBoard { .. })
                            && follows_item_moves(scope)
                        {
                            commit_probe.roster_check();
                        }
                        change.matches(scope)
                            && match scope {
                                board_store::VisibilityScope::Hosted { agent, .. } => {
                                    source_readable(change, agent)
                                }
                                board_store::VisibilityScope::Attachment { .. } => true,
                            }
                    })
                    .map(|(seq, _)| *seq)
                    .collect();
                seqs.sort_unstable();
                seqs.dedup();
                if let Some(watch) = watch.upgrade().filter(|_| !seqs.is_empty()) {
                    let marked = watch.begin_end();
                    pending.push((watch, marked, seqs));
                }
            }
        }
        #[cfg(feature = "test-support")]
        let fault = commit_probe.6.lock().ok().and_then(|mut fault| {
            if matches!(*fault, Some(test_support::CommitFault::OpenItemTransaction))
                && !replies.iter().any(|(_, result)| {
                    result.as_ref().is_ok_and(|outcome| {
                        outcome
                            .events
                            .iter()
                            .any(|event| matches!(event.body, EventBody::ItemCreated { .. }))
                    })
                })
            {
                return None;
            }
            fault.take()
        });
        #[cfg(feature = "test-support")]
        if matches!(fault, Some(test_support::CommitFault::PanicBeforeCommit)) {
            commit_probe.hold_after_revoking_commit();
        }
        #[cfg(feature = "test-support")]
        let injected = fault.map(|fault| fault.commit(conn));
        #[cfg(not(feature = "test-support"))]
        let injected = None;
        let committed = if let Some(result) = injected {
            result
        } else if (fence.is_some() || redacting) && commit_probe.fails_commit() {
            Err(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_BUSY),
                None,
            ))
        } else {
            conn.execute_batch("COMMIT")
        };
        // SQLite leaves the transaction active for a busy commit or a
        // deferred foreign key violation. Check its state before rollback.
        let commit_rejected = committed.as_ref().is_err_and(|error| {
            !conn.is_autocommit()
                && matches!(
                    error.sqlite_extended_error_code(),
                    Some(ffi::SQLITE_BUSY | ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
                )
        });
        let transaction_open = committed.is_err() && rollback(conn).is_err();
        let unknown = committed.is_err() && (transaction_open || !commit_rejected);
        let may_have_committed = committed.is_ok() || unknown;
        // On panic, these pending replies require replay on both feeds.
        // The guard reports an unknown outcome for each reply.
        let replies = if may_have_committed {
            stop_on_panic.1.insert(replies)
        } else {
            &mut replies
        };
        #[cfg(feature = "test-support")]
        if matches!(fault, Some(test_support::CommitFault::PanicAfterCommit)) {
            commit_probe.hold_after_revoking_commit();
            panic!("stop before settling the watches");
        }
        // The counters before the watches settle: a reader that a settled
        // watch wakes sees the outcome of this batch's redaction.
        if redacting {
            let started = redaction.started.load(std::sync::atomic::Ordering::SeqCst);
            if may_have_committed {
                let item_delete = replies
                    .iter()
                    .filter_map(|(_, result)| result.as_ref().ok())
                    .flat_map(|outcome| &outcome.events)
                    .any(|event| matches!(event.body, EventBody::ItemDeleted { .. }));
                if !item_delete
                    || revocations
                        .iter()
                        .any(|(_, change)| matches!(change, ReadRevocation::Board(_)))
                {
                    redaction
                        .committed_except_item_deletes
                        .store(started, Ordering::SeqCst);
                }
                redaction
                    .committed
                    .store(started, std::sync::atomic::Ordering::SeqCst);
            }
            redaction
                .finished
                .store(started, std::sync::atomic::Ordering::SeqCst);
            redaction.settled.notify_waiters();
        }
        if !pending.is_empty() {
            commit_probe.hold_after_revoking_commit();
        }
        while let Some((watch, marked, seqs)) = pending.pop() {
            // An uncertain event number can be used by a new write.
            let seqs = if unknown { &[None][..] } else { &seqs };
            watch.finish_end(marked, may_have_committed, seqs);
        }
        drop(fence);
        if redacting && may_have_committed && !transaction_open {
            // The marker waits for a new compaction before a WAL truncate.
            truncate.vacuum_marker = false;
            compaction.mark();
        }
        match committed {
            Ok(()) => {
                if let Some(now) = prune_at {
                    last_pruned = Some(now);
                }
                for event in pruned {
                    let _ = inbox_feed.send(FeedMessage::Event(event));
                }
                compaction.hooks.batches.fetch_add(1, Ordering::Relaxed);
                commit_probe.observe(
                    replies
                        .iter()
                        .filter_map(|(_, result)| result.as_ref().ok()),
                );
                let drop_feed = replies.iter().any(|(_, result)| {
                    result
                        .as_ref()
                        .is_ok_and(|outcome| !outcome.events.is_empty())
                }) && commit_probe.drops_feed_batch();
                // Exact for each job of the batch: only this thread raises
                // `started`, and a redacting job runs alone in its batch.
                let generation = redaction.started.load(std::sync::atomic::Ordering::SeqCst);
                #[cfg(feature = "test-support")]
                let mut sent_reply = false;
                while let Some((_, result)) = replies.front_mut() {
                    #[cfg(feature = "test-support")]
                    if sent_reply
                        && matches!(fault, Some(test_support::CommitFault::PanicBetweenReplies))
                    {
                        panic!("stop between the replies");
                    }
                    if let Ok(outcome) = result {
                        outcome.generation = generation;
                        for event in &outcome.inbox_events {
                            let _ = inbox_feed.send(FeedMessage::Event(Arc::clone(event)));
                        }
                        for event in outcome.events.iter().filter(|_| !drop_feed) {
                            let _ = feed.send(FeedMessage::Event(Arc::clone(event)));
                        }
                    }
                    if let Some((reply, result)) = replies.pop_front() {
                        let _ = reply.send(result);
                    }
                    #[cfg(feature = "test-support")]
                    {
                        sent_reply = true;
                    }
                }
                if truncate_wal {
                    truncate.run(conn);
                } else {
                    if truncate_deferred {
                        truncate.mark_pending();
                    }
                    truncate.retry_due(conn);
                }
            }
            Err(error) => {
                let class = error.sqlite_error_code();
                let error = if unknown {
                    request_replay();
                    StoreError::WriteOutcomeUnknown
                } else {
                    StoreError::Unavailable(error.to_string())
                };
                if transaction_open {
                    signal_writer_stop(stopped, "commit", class);
                }
                while let Some((reply, _)) = replies.pop_front() {
                    let _ = reply.send(Err(error.clone()));
                }
                if transaction_open {
                    // Exit the writer and drop its connection before any more work.
                    break;
                }
            }
        }
        span.record(
            "elapsed_ms",
            start.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        );
    }
    if truncate.pending && !*stopped.borrow() && conn.is_autocommit() {
        truncate.run(conn);
    }
}

fn wal_path(connection: &Connection) -> rusqlite::Result<Option<PathBuf>> {
    let mut statement = connection.prepare("PRAGMA database_list")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get_ref(1)? != rusqlite::types::ValueRef::Text(b"main") {
            continue;
        }
        let file = row.get_ref(2)?.as_bytes().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        return Ok((!file.is_empty()).then(|| wal_path_of(file)));
    }
    Ok(None)
}

fn wal_path_of(file: &[u8]) -> PathBuf {
    let mut path = OsString::from_vec(file.to_vec());
    path.push(OsStr::from_bytes(b"-wal"));
    PathBuf::from(path)
}

/// The WAL file of the store's database.
#[derive(Debug)]
pub(crate) struct WalFile {
    path: Option<PathBuf>,
    /// Makes each sync fail when a test sets the flag.
    #[cfg(feature = "test-support")]
    fail: std::sync::atomic::AtomicBool,
}

impl WalFile {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            #[cfg(feature = "test-support")]
            fail: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Syncs the WAL to make each earlier commit durable.
    /// It opens the WAL on each call. SQLite can truncate the file while
    /// the store is open, but it does not remove it.
    /// If the file is missing, return an error.
    pub(crate) fn sync(&self) -> std::io::Result<()> {
        #[cfg(feature = "test-support")]
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("the WAL sync fails (test)"));
        }
        let path = self.path.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the store has no WAL file name",
            )
        })?;
        std::fs::File::open(path)?.sync_all()
    }
}

/// Waits for the next job. While a WAL truncate or a compaction is pending
/// it waits at most one second at a time: it retries the truncate, and runs
/// a compaction that is due when no job waits, so an idle writer still
/// finishes them; a job that arrives is taken at once. Otherwise it blocks.
fn next_job(
    conn: &mut Connection,
    receiver: &mut mpsc::Receiver<Job>,
    truncate: &mut WalTruncate,
    compaction: &mut Compaction,
) -> Option<Job> {
    loop {
        let compact_in = compaction.due_in();
        // A compaction waits for the truncate after the last one: a new
        // rewrite into a WAL that a reader holds would only grow it.
        if compact_in == Some(Duration::ZERO) && !truncate.pending {
            match receiver.try_recv() {
                Ok(job) => return Some(job),
                Err(mpsc::error::TryRecvError::Disconnected) => return None,
                Err(mpsc::error::TryRecvError::Empty) => {
                    compaction.run(conn, truncate);
                    continue;
                }
            }
        }
        compaction.hooks.idle_after.store(
            compaction.hooks.batches.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        let truncate_in = truncate.due_in();
        if truncate_in.is_none() && compact_in.is_none() {
            return receiver.blocking_recv();
        }
        let limit = truncate_in.unwrap_or(Duration::from_secs(1));
        let wait = match compact_in {
            Some(left) if !left.is_zero() => left.min(limit),
            _ => limit,
        };
        // The writer is a plain thread: a small runtime gives the receive a
        // timeout without a busy poll.
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        else {
            return receiver.blocking_recv();
        };
        match runtime.block_on(async { tokio::time::timeout(wait, receiver.recv()).await }) {
            Ok(job) => return job,
            Err(_) => truncate.retry_due(conn),
        }
    }
}

/// The least time between two compactions.
const COMPACTION_INTERVAL: Duration = Duration::from_secs(30);

/// After each failed `VACUUM` in a row the interval doubles, at most this
/// many times: 30 s, 60 s, 2 min, 4 min, 8 min, then 16 min. A successful
/// `VACUUM` resets it to 30 s. Each try holds the writer while it runs: the
/// rebuild stops after [`db::WRITER_VACUUM_BUDGET`] (a stop at the budget is
/// a failure), plus SQLite's final copy and commit, whose time grows with
/// the store.
const COMPACTION_BACKOFF_STEPS: u32 = 5;

/// The deferred compaction after a write that removed text:
/// such a write records `meta.vacuum_pending` in its transaction, and the
/// writer runs `VACUUM` and a verified WAL truncate when it is idle, at least
/// [`COMPACTION_INTERVAL`] after the first such write since the last pass.
/// So a burst of deletes costs one compaction, and a delete's own latency
/// does not change.
struct Compaction {
    path: PathBuf,
    hooks: Arc<CompactionHooks>,
    /// When the marker became pending; `None` when no marker waits.
    since: Option<Instant>,
    /// Failed `VACUUM`s in a row (the back-off).
    failures: u32,
}

/// The first WAL truncate at open, before the `VACUUM` (a test's fault).
const OPEN_TRUNCATE_FIRST: u8 = 1;
/// The WAL truncate at open after the marker removal (a test's fault).
const OPEN_TRUNCATE_AFTER_MARKER: u8 = 2;

/// The compaction's counters and, with `test-support` only, its test hooks
/// (a release `boardd` has none). Shared with the store.
#[derive(Debug)]
struct CompactionHooks {
    /// Added to the compaction's clock.
    #[cfg(feature = "test-support")]
    clock_ms: AtomicU64,
    /// The free disk that the compaction sees; `u64::MAX` reads the disk.
    #[cfg(feature = "test-support")]
    free_bytes: AtomicU64,
    /// Makes the next `VACUUM` fail.
    #[cfg(feature = "test-support")]
    vacuum_fault: AtomicBool,
    /// Makes a size probe fail: 1 the WAL size, 2 the free disk.
    #[cfg(feature = "test-support")]
    probe_fault: std::sync::atomic::AtomicU8,
    /// The `VACUUM` time budget in milliseconds; `u64::MAX` uses the
    /// production budget.
    #[cfg(feature = "test-support")]
    vacuum_budget_ms: AtomicU64,
    /// Makes one WAL truncate at open fail once, as an I/O error would:
    /// [`OPEN_TRUNCATE_FIRST`] or [`OPEN_TRUNCATE_AFTER_MARKER`] (0: none).
    #[cfg(feature = "test-support")]
    open_checkpoint_fault: std::sync::atomic::AtomicU8,
    /// `VACUUM`s in a row that stopped at their time budget (reset by a
    /// finished `VACUUM`).
    budget_stops: AtomicU64,
    /// `VACUUM` attempts in a row that did not finish: a stop at the time
    /// budget or any other error (reset only by a finished `VACUUM`).
    unfinished: AtomicU64,
    /// Whether this run of unfinished attempts already logged
    /// `sqlite.compaction.over_budget_repeated` (reset by a finished
    /// `VACUUM`).
    over_budget_warned_in_run: AtomicBool,
    /// `sqlite.compaction.over_budget_repeated` warnings.
    #[cfg(feature = "test-support")]
    over_budget_warnings: AtomicU64,
    /// Compactions that ran `VACUUM`.
    runs: AtomicU64,
    /// Compactions that did not run (low disk or an error).
    skips: AtomicU64,
    /// Whether a marker waits for a compaction (`Compaction::since`).
    pending: AtomicBool,
    /// Whether the writer's WAL truncate is pending (`WalTruncate::pending`).
    truncate_pending: AtomicBool,
    /// Committed writer batches, counted before their replies.
    batches: AtomicU64,
    /// The value of `batches` at the writer's last idle pass: the pass came
    /// after that batch, and after any compaction that was due then.
    idle_after: AtomicU64,
    /// Called after a compaction's marker is removed and before the truncate
    /// of that removal.
    #[cfg(feature = "test-support")]
    marker_probe: MarkerProbe,
}

/// A test callback (see [`CompactionHooks::marker_probe`]).
#[cfg(feature = "test-support")]
#[derive(Default)]
struct MarkerProbe(Mutex<Option<Arc<dyn Fn() + Send + Sync>>>);

#[cfg(feature = "test-support")]
impl std::fmt::Debug for MarkerProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MarkerProbe")
    }
}

impl Default for CompactionHooks {
    fn default() -> Self {
        Self {
            #[cfg(feature = "test-support")]
            clock_ms: AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            free_bytes: AtomicU64::new(u64::MAX),
            #[cfg(feature = "test-support")]
            vacuum_fault: AtomicBool::new(false),
            #[cfg(feature = "test-support")]
            probe_fault: std::sync::atomic::AtomicU8::new(0),
            #[cfg(feature = "test-support")]
            vacuum_budget_ms: AtomicU64::new(u64::MAX),
            #[cfg(feature = "test-support")]
            open_checkpoint_fault: std::sync::atomic::AtomicU8::new(0),
            budget_stops: AtomicU64::new(0),
            unfinished: AtomicU64::new(0),
            over_budget_warned_in_run: AtomicBool::new(false),
            #[cfg(feature = "test-support")]
            over_budget_warnings: AtomicU64::new(0),
            runs: AtomicU64::new(0),
            skips: AtomicU64::new(0),
            pending: AtomicBool::new(false),
            truncate_pending: AtomicBool::new(true),
            batches: AtomicU64::new(0),
            idle_after: AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            marker_probe: MarkerProbe::default(),
        }
    }
}

impl CompactionHooks {
    /// The test clock's offset (0 without `test-support`).
    fn clock(&self) -> Duration {
        #[cfg(feature = "test-support")]
        return Duration::from_millis(self.clock_ms.load(Ordering::Relaxed));
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            Duration::ZERO
        }
    }

    /// The free disk that a test sets (`None`: read the disk).
    fn free_disk(&self) -> Option<u64> {
        #[cfg(feature = "test-support")]
        return match self.free_bytes.load(Ordering::Relaxed) {
            u64::MAX => None,
            free => Some(free),
        };
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            None
        }
    }

    /// Whether a test made this `VACUUM` fail (it fails once).
    pub(crate) fn vacuum_fault(&self) -> bool {
        #[cfg(feature = "test-support")]
        return self.vacuum_fault.swap(false, Ordering::Relaxed);
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            false
        }
    }

    /// Whether a test makes the WAL size unreadable.
    fn wal_size_fault(&self) -> bool {
        #[cfg(feature = "test-support")]
        return self.probe_fault.load(Ordering::Relaxed) == 1;
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            false
        }
    }

    /// Whether a test makes the free disk unreadable.
    fn free_disk_fault(&self) -> bool {
        #[cfg(feature = "test-support")]
        return self.probe_fault.load(Ordering::Relaxed) == 2;
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            false
        }
    }

    /// The `VACUUM` time budget: a test's value, else `budget`.
    fn vacuum_budget(&self, budget: Duration) -> Duration {
        #[cfg(feature = "test-support")]
        return match self.vacuum_budget_ms.load(Ordering::Relaxed) {
            u64::MAX => budget,
            ms => Duration::from_millis(ms),
        };
        #[cfg(not(feature = "test-support"))]
        {
            let _ = self;
            budget
        }
    }

    /// Whether a test made the truncate `at` at open fail (it fails once).
    fn open_checkpoint_fault(&self, at: u8) -> bool {
        #[cfg(feature = "test-support")]
        return self
            .open_checkpoint_fault
            .compare_exchange(at, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
        #[cfg(not(feature = "test-support"))]
        {
            let _ = (self, at);
            false
        }
    }

    /// Counts an `over_budget_repeated` warning for the tests.
    fn over_budget_warned(&self) {
        #[cfg(feature = "test-support")]
        self.over_budget_warnings.fetch_add(1, Ordering::Relaxed);
        #[cfg(not(feature = "test-support"))]
        let _ = self;
    }

    /// Calls the test's marker probe, if one is set.
    fn marker_removed(&self) {
        #[cfg(not(feature = "test-support"))]
        let _ = self;
        #[cfg(feature = "test-support")]
        if let Some(probe) = self.marker_probe.0.lock().ok().and_then(|p| p.clone()) {
            probe();
        }
    }
}

/// After this many budget stops without a finished `VACUUM`, the writer stops
/// retrying compaction until the next start.
const WRITER_MAX_BUDGET_STOPS: u64 = 3;

impl Compaction {
    fn now(&self) -> Instant {
        Instant::now() + self.hooks.clock()
    }

    /// A write that removed text committed: the marker waits.
    fn mark(&mut self) {
        if self.since.is_none() {
            self.since = Some(self.now());
        }
        self.hooks.pending.store(true, Ordering::Relaxed);
    }

    /// How long until a compaction is due; `None` when no marker waits or
    /// after [`WRITER_MAX_BUDGET_STOPS`] budget stops.
    fn due_in(&self) -> Option<Duration> {
        if self.hooks.budget_stops.load(Ordering::Relaxed) >= WRITER_MAX_BUDGET_STOPS {
            return None;
        }
        let interval = COMPACTION_INTERVAL * 2_u32.pow(self.failures.min(COMPACTION_BACKOFF_STEPS));
        self.since
            .map(|since| (since + interval).saturating_duration_since(self.now()))
    }

    /// Runs the compaction. The truncate after it removes the marker once
    /// no reader holds the WAL (it logs `sqlite.compaction.done`). A skip
    /// keeps the marker and waits another interval; a failure, also a
    /// `VACUUM` that uses up its time budget, doubles the interval
    /// ([`COMPACTION_BACKOFF_STEPS`]).
    fn run(&mut self, conn: &mut Connection, truncate: &mut WalTruncate) {
        let start = Instant::now();
        let budget = self.hooks.vacuum_budget(db::WRITER_VACUUM_BUDGET);
        let result = db::compact(conn, &self.path, &self.hooks, budget);
        match result {
            Ok(true) => {
                self.since = None;
                self.failures = 0;
                self.hooks.pending.store(false, Ordering::Relaxed);
                tracing::info!(
                    elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "sqlite.compaction.vacuumed"
                );
                truncate.vacuum_marker = true;
                truncate.run(conn);
                self.hooks.runs.fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => self.skipped(),
            Err(error) => {
                tracing::warn!(error = %error, "sqlite.compaction.failed");
                self.failures = self.failures.saturating_add(1);
                // A failed rewrite can leave WAL frames; the marker stays.
                // Before the counter: a test reads the WAL after it.
                truncate.run(conn);
                self.skipped();
            }
        }
    }

    fn skipped(&mut self) {
        self.since = Some(self.now());
        self.hooks.skips.fetch_add(1, Ordering::Relaxed);
    }
}

/// The writer's WAL truncate that a reader kept from finishing. It
/// starts pending at every open: an earlier process may have stopped with a
/// truncate due (a reader held the WAL across its close), and that state is
/// not stored. The writer retries after each commit, at most once a second
/// (a retry waits up to 100 ms for readers, and steady reads must not slow
/// each write), and once a second while idle, until it succeeds.
struct WalTruncate {
    hooks: Arc<CompactionHooks>,
    pending: bool,
    /// The vacuum marker waits for this truncate: after the upgrade's
    /// vacuum or a compaction (`db.rs`).
    vacuum_marker: bool,
    last: Instant,
    /// When the truncate became pending, and whether the warning ran.
    since: Instant,
    warned: bool,
}

/// How long a truncate stays pending before the writer warns, one time.
const TRUNCATE_PENDING_WARNING: Duration = Duration::from_secs(60);

impl WalTruncate {
    fn at_start(vacuum_marker: bool, hooks: Arc<CompactionHooks>) -> Self {
        let now = Instant::now();
        Self {
            hooks,
            pending: true,
            vacuum_marker,
            last: now,
            since: now,
            warned: false,
        }
    }

    fn mark_pending(&mut self) {
        if !self.pending {
            self.pending = true;
            self.since = Instant::now();
            self.hooks.truncate_pending.store(true, Ordering::Relaxed);
        }
    }

    fn due_in(&self) -> Option<Duration> {
        self.pending
            .then(|| Duration::from_secs(1).saturating_sub(self.last.elapsed()))
    }

    /// Retries a pending truncate when the last try is a second old.
    fn retry_due(&mut self, conn: &Connection) {
        if self.pending && self.last.elapsed() >= Duration::from_secs(1) {
            self.run(conn);
        }
    }

    /// Tries the truncate now, and records the result.
    fn run(&mut self, conn: &Connection) {
        let was_pending = self.pending;
        let mut done = truncate_wal(conn);
        if done && self.vacuum_marker {
            match db::clear_vacuum_marker(conn) {
                Ok(()) => {
                    self.vacuum_marker = false;
                    // Only now: the verified truncate left no old page.
                    tracing::info!("sqlite.compaction.done");
                    self.hooks.marker_removed();
                    // The same 100 ms limit: a reader must not stall the writer.
                    done = truncate_wal(conn);
                }
                Err(error) => {
                    tracing::warn!(error = %error, "sqlite.vacuum.marker_failed");
                    done = false;
                }
            }
        }
        self.last = Instant::now();
        self.hooks.truncate_pending.store(!done, Ordering::Relaxed);
        if done {
            self.pending = false;
            self.warned = false;
            return;
        }
        if !was_pending {
            self.since = self.last;
        }
        self.pending = true;
        if !self.warned && self.since.elapsed() >= TRUNCATE_PENDING_WARNING {
            self.warned = true;
            // No path, key or text: only that the WAL keeps old frames.
            tracing::warn!(
                "sqlite.wal_truncate.pending: a reader has held the WAL for over a minute, \
                 so it can keep frames of removed text; the writer keeps retrying"
            );
        }
    }
}

/// Copies the WAL into the database file and truncates it after a write
/// that removed text, so the WAL keeps no frame with that text. It
/// waits at most 100 ms for readers and returns whether it finished; when a
/// reader still holds the WAL, the writer keeps the truncate pending and
/// tries again (`next_job` and after each commit). It never fails the
/// committed write.
fn truncate_wal(conn: &Connection) -> bool {
    match db::truncate_wal_now(conn) {
        Ok(true) => true,
        Ok(false) => {
            tracing::debug!("sqlite.wal_checkpoint.busy");
            false
        }
        Err(error) => {
            tracing::warn!(error = %error, "sqlite.wal_checkpoint.failed");
            false
        }
    }
}

/// Crate internals for this crate's integration tests (`tests/it` holds its
/// unit tests, so the library links no test binary of its own;
/// docs/agents/rust.md "Test binaries"). Not API. Built only with the
/// `test-support` feature, which only dev-dependencies enable, so a release
/// `boardd` has none of these hooks.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    /// Returns the plan of a hosted title search using its production SQL.
    pub fn hosted_title_plan(
        conn: &rusqlite::Connection,
        member: board_core::AgentId,
    ) -> Result<Vec<String>, board_store::StoreError> {
        let query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
            title: Some(board_core::TitleQuery::parse("match").map_err(crate::db::invalid)?),
            ..Default::default()
        });
        find_rank_plan(conn, &query, Some(member), None)
    }

    pub fn find_rank_plan(
        conn: &rusqlite::Connection,
        query: &board_store::FindItemsQuery,
        member: Option<board_core::AgentId>,
        after: Option<(board_core::BoardId, u64)>,
    ) -> Result<Vec<String>, board_store::StoreError> {
        let (mut sql, mut values, rank) = crate::queries::find_source(query, member)?;
        if let Some((board, number)) = after {
            sql.push_str(rank.after());
            values.extend([board.to_string().into(), crate::db::integer(number)?.into()]);
        }
        let order = rank.order();
        values.push(10_i64.into());
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}{order}"))
            .map_err(crate::db::error)?;
        stmt.query_map(rusqlite::params_from_iter(values), |row| row.get(3))
            .map_err(crate::db::error)?
            .collect::<rusqlite::Result<_>>()
            .map_err(crate::db::error)
    }

    pub use crate::budget::{Probe, QueryDeadline, Step};
    pub use crate::queries::activity_sql_without_extra_filters as activity_sql;
    /// The wait lookup statement used by the plan test.
    pub const WAIT_BOUND_SQL: &str = crate::queries::WAIT_BOUND_SQL;
    /// The wait lookup statement used by the plan test.
    pub const ENDED_WAIT_SQL: &str = crate::queries::ENDED_WAIT_SQL;
    pub const MARK_ENDED_SQL: &str = crate::waits::MARK_ENDED_SQL;
    pub const BOARD_ENDED_SOURCE: &str = crate::waits::BOARD_ENDED_SOURCE;

    /// Replaces a non-empty `answers` list on a waiting-on event change with
    /// an empty list, for the redaction idempotency test.
    pub fn clear_event_answers(map: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        crate::comment_edits::clear_event_answers(map)
    }

    /// The statement of a newest-first comment read, for the plan test.
    pub fn comments_newest_first_sql(continuation: bool) -> String {
        crate::queries::comments_newest_first_sql(continuation)
    }

    /// The statement of an item history read, for the plan test.
    pub fn history_sql(newest_first: bool, continuation: bool, since_at: bool) -> String {
        crate::queries::history_sql(newest_first, continuation, since_at)
    }
    pub use rusqlite::Connection;
    pub use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    /// The WAL path of a database file name given as bytes.
    pub fn wal_path_of(file: &[u8]) -> std::path::PathBuf {
        crate::wal_path_of(file)
    }

    use board_store::StoreError;
    use std::sync::Arc;

    /// Projects a stored reply through the hosted gate for integration tests.
    pub fn hosted_reply(
        conn: &Connection,
        method: &str,
        payload: serde_json::Value,
    ) -> crate::Result<serde_json::Value> {
        crate::hosted::HostedGate::new(conn, board_core::AgentId::new()).finish(method, Ok(payload))
    }

    pub use crate::CommitProbe;

    #[derive(Clone, Copy, Debug)]
    pub enum CommitFault {
        OpenTransaction,
        OpenItemTransaction,
        PanicBeforeCommit,
        PanicAfterCommit,
        PanicBetweenReplies,
        IoAfterCommit,
        Full,
        Busy,
        Corrupt,
    }

    impl CommitFault {
        pub(super) fn commit(self, conn: &mut Connection) -> rusqlite::Result<()> {
            use rusqlite::ffi;
            use rusqlite::hooks::TransactionOperation;

            let code = match self {
                Self::OpenTransaction | Self::OpenItemTransaction => {
                    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                        AuthAction::Transaction {
                            operation: TransactionOperation::Rollback,
                        } => Authorization::Deny,
                        _ => Authorization::Allow,
                    }))?;
                    ffi::SQLITE_BUSY
                }
                Self::IoAfterCommit => {
                    conn.execute_batch("COMMIT")?;
                    ffi::SQLITE_IOERR_FSYNC
                }
                Self::PanicBeforeCommit => panic!("stop before the commit"),
                Self::PanicAfterCommit | Self::PanicBetweenReplies => {
                    return conn.execute_batch("COMMIT");
                }
                Self::Full => ffi::SQLITE_FULL,
                Self::Busy => ffi::SQLITE_BUSY,
                Self::Corrupt => ffi::SQLITE_CORRUPT,
            };
            Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
        }
    }

    pub fn set_commit_fault(store: &crate::SqliteStore, fault: CommitFault) {
        if let Ok(mut slot) = store.commit_probe.6.lock() {
            *slot = Some(fault);
        }
    }

    #[derive(Clone, Copy)]
    pub(super) enum RollbackProbe {
        KeyPrune,
        InboxPrune,
        Savepoint,
    }

    impl RollbackProbe {
        pub(super) fn for_write(ctx: &board_store::WriteCtx) -> Option<Self> {
            if ctx.actor.name() != "writer" {
                return None;
            }
            match std::env::var("BOARD_TEST_SQLITE_COMMIT_MODE").as_deref() {
                Ok("key-prune") => Some(Self::KeyPrune),
                Ok("inbox-prune") => Some(Self::InboxPrune),
                Ok("savepoint") => Some(Self::Savepoint),
                _ => None,
            }
        }

        pub(super) fn install(self, conn: &mut Connection) {
            use rusqlite::hooks::TransactionOperation;

            let installed =
                conn.authorizer(Some(move |ctx: AuthContext<'_>| match (self, ctx.action) {
                    (
                        _,
                        AuthAction::Transaction {
                            operation: TransactionOperation::Rollback,
                        },
                    )
                    | (
                        Self::KeyPrune,
                        AuthAction::Delete {
                            table_name: "idempotency",
                        },
                    )
                    | (
                        Self::InboxPrune,
                        AuthAction::Read {
                            table_name: "settings",
                            ..
                        },
                    )
                    | (
                        Self::Savepoint,
                        AuthAction::Savepoint {
                            operation: TransactionOperation::Release,
                            savepoint_name: "job",
                        },
                    ) => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
            assert!(installed.is_ok(), "install the writer probe");
        }
    }

    pub(super) fn startup_commit_probe() -> crate::CommitProbeSlot {
        let probe = crate::CommitProbeSlot::default();
        match std::env::var("BOARD_TEST_SQLITE_COMMIT_MODE").as_deref() {
            Ok("open") => {
                if let Ok(mut slot) = probe.6.lock() {
                    *slot = Some(CommitFault::OpenItemTransaction);
                }
            }
            Ok("panic") => {
                if let Ok(mut slot) = probe.0.lock() {
                    *slot = Some(Arc::new(|_, events| {
                        if events.iter().any(|event| {
                            matches!(event.body, board_core::EventBody::ItemCreated { .. })
                        }) {
                            panic!("end the writer thread");
                        }
                    }));
                }
            }
            _ => {}
        }
        probe
    }

    pub fn hold_next_batch(store: &crate::SqliteStore) -> crate::RevokingCommitHold {
        let (reached, at_hold) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        if let Ok(mut slot) = store.commit_probe.7.lock() {
            *slot = Some((reached, wait));
        }
        (release, at_hold)
    }

    pub fn queued_jobs(store: &crate::SqliteStore) -> usize {
        store
            .sender
            .as_ref()
            .map_or(0, |sender| sender.max_capacity() - sender.capacity())
    }

    pub async fn latest_watch(
        store: &crate::SqliteStore,
    ) -> Option<std::sync::Arc<board_store::ReadWatch>> {
        store.read_watches.lock().await.0.last()?.1.upgrade()
    }

    /// Makes each WAL sync of `store` fail while `fail` is set.
    pub fn fail_wal_sync(store: &crate::SqliteStore, fail: bool) {
        store
            .wal
            .fail
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Makes the next registration of the watch over every grant and item
    /// move return a store error, once.
    pub fn fail_next_move_watch(store: &crate::SqliteStore) {
        store
            .move_watch
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many registrations of the watch over every grant and item move
    /// the store has seen, those that failed too.
    pub fn move_watch_calls(store: &crate::SqliteStore) -> usize {
        store
            .move_watch
            .calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn write_watch_calls(store: &crate::SqliteStore) -> usize {
        store
            .write_watch_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Sets or clears a failure for the next delete erasure lookup.
    pub fn fail_next_delete_blob_erasures(store: &crate::SqliteStore, fail: bool) {
        store
            .next_delete_blob_erasures_error
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    tokio::task_local! {
        pub(crate) static MEMBER_READ_PROBE: Arc<dyn Fn() + Send + Sync>;
    }

    /// Installs a per-call hook between named-board resolution and scoped projection.
    pub async fn interleave_member_read<F: std::future::Future>(
        probe: Arc<dyn Fn() + Send + Sync>,
        read: F,
    ) -> F::Output {
        MEMBER_READ_PROBE.scope(probe, read).await
    }

    /// Sets (or clears) a callback that the writer thread calls after each
    /// committed batch, before it publishes the batch's events and returns
    /// its results, with the values and events of the batch's successful
    /// jobs. A test can pause the writer in it to make jobs queue into one
    /// batch, and can check how the writer cut the batches.
    pub fn set_commit_probe(store: &crate::SqliteStore, probe: Option<CommitProbe>) {
        if let Ok(mut slot) = store.commit_probe.0.lock() {
            *slot = probe;
        }
    }

    /// Rolls back the next writer batch that ends a read grant (a revoked
    /// credential, a removed membership or a removed attachment) or that
    /// redacts text (a comment delete or purge) in place of its commit, and
    /// fails its jobs.
    pub fn fail_next_revoking_commit(store: &crate::SqliteStore) {
        store
            .commit_probe
            .2
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many board member reads the writer made for item watches.
    pub fn reader_queries(store: &crate::SqliteStore) -> u64 {
        store
            .commit_probe
            .4
            .0
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many board member checks the writer made for watches over every
    /// read board.
    pub fn roster_checks(store: &crate::SqliteStore) -> u64 {
        store
            .commit_probe
            .4
            .2
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many times `resolve_item` and `resolve_item_for_member`
    /// resolved `reference`.
    pub fn item_resolutions(store: &crate::SqliteStore, reference: &board_core::ItemRef) -> usize {
        store.commit_probe.4.3.lock().map_or(0, |resolved| {
            resolved.iter().filter(|r| *r == reference).count()
        })
    }

    /// Fails the next board member read of the writer for item watches.
    pub fn fail_next_reader_query(store: &crate::SqliteStore) {
        let probe = &store.commit_probe.4;
        probe.1.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Raises the redaction generation as a delete that begins and
    /// commits at once: readers that noted the generation before see a
    /// committed change.
    pub fn advance_redaction_generation(store: &crate::SqliteStore) {
        let started = store
            .redaction
            .started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        store
            .redaction
            .committed_except_item_deletes
            .store(started, std::sync::atomic::Ordering::SeqCst);
        store
            .redaction
            .committed
            .store(started, std::sync::atomic::Ordering::SeqCst);
        store
            .redaction
            .finished
            .store(started, std::sync::atomic::Ordering::SeqCst);
        store.redaction.settled.notify_waiters();
    }

    /// Holds the next redaction after `started` rises and before the commit.
    /// Drop the sender to let the writer continue.
    pub fn hold_next_redaction(
        store: &crate::SqliteStore,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, at_hold) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        if let Ok(mut slot) = store.redaction.before_commit.lock() {
            *slot = Some((reached, released));
        }
        (at_hold, release)
    }

    /// Holds the writer after the commit of the next batch that ends a read
    /// grant, before it settles that batch's read watches. The first
    /// receiver gets a message when the writer holds; a message on the
    /// returned sender (or its drop) releases it.
    pub fn hold_next_revoking_commit(
        store: &crate::SqliteStore,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, at_hold) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        if let Ok(mut slot) = store.commit_probe.3.lock() {
            *slot = Some((reached, released));
        }
        (at_hold, release)
    }

    /// Holds the writer after its next board member read for item watches,
    /// while it holds no watch lock. The first receiver gets a message when
    /// the writer holds; a message on the returned sender (or its drop)
    /// releases it.
    pub fn hold_next_member_read(
        store: &crate::SqliteStore,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, at_hold) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        if let Ok(mut slot) = store.commit_probe.5.lock() {
            *slot = Some((reached, released));
        }
        (at_hold, release)
    }

    /// Whether a move off `board` (`None`: an unknown board), or a delete
    /// on it, of `item` ends a watch on `scope`, before any member read.
    pub fn item_change_ends(
        scope: &board_store::VisibilityScope,
        board: Option<board_core::BoardId>,
        item: board_core::ItemId,
    ) -> bool {
        let mut changes = vec![(None, crate::ReadRevocation::Item { board, item })];
        crate::ReadRevocation::add_item_boards(&mut changes);
        changes.iter().any(|(_, change)| change.matches(scope))
    }

    /// Leaves the feed copies of the next committed batch with events out
    /// of the store feed. The events are in the log, and the next batch is
    /// published again, so a feed reader sees a gap.
    pub fn drop_next_feed_batch(store: &crate::SqliteStore) {
        store
            .commit_probe
            .1
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Moves the compaction's clock forward by `offset` from the real time,
    /// so a test reaches the interval without sleeping.
    /// The writer sees it at its next idle pass, at most a second later or
    /// right after its next job.
    pub fn set_compaction_clock(store: &crate::SqliteStore, offset: std::time::Duration) {
        store.compaction.clock_ms.store(
            u64::try_from(offset.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Sets the free disk that the compaction sees (`None` reads the disk).
    pub fn set_compaction_free_disk(store: &crate::SqliteStore, free: Option<u64>) {
        store.compaction.free_bytes.store(
            free.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Makes the writer's next `VACUUM` fail once, as a full disk or an I/O
    /// error would.
    pub fn fail_next_vacuum(store: &crate::SqliteStore) {
        store
            .compaction
            .vacuum_fault
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A size probe of the compaction that a test makes fail.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProbeFault {
        /// The WAL size cannot be read.
        WalSize,
        /// The free disk (`statvfs`) cannot be read.
        FreeDisk,
    }

    /// A WAL truncate at open that a test makes fail once.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum OpenCheckpointFault {
        /// The first truncate, before the `VACUUM`.
        First,
        /// The truncate after the marker removal.
        AfterMarker,
    }

    /// What the compaction sees from the open on.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct CompactionSetup {
        /// The free disk (`None` reads the disk).
        pub free_disk: Option<u64>,
        /// A size probe that fails until a test clears it.
        pub probe_fault: Option<ProbeFault>,
        /// The `VACUUM` time budget (`None` uses the production budgets).
        pub vacuum_budget: Option<std::time::Duration>,
        /// Makes one WAL truncate at open fail once with an error.
        pub open_checkpoint_fault: Option<OpenCheckpointFault>,
    }

    /// Opens a store whose compaction sees `setup` already at open, before
    /// the open's own compaction.
    pub fn open_with_compaction(
        path: &std::path::Path,
        setup: CompactionSetup,
    ) -> Result<crate::SqliteStore, StoreError> {
        let hooks = crate::CompactionHooks::default();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        hooks
            .free_bytes
            .store(setup.free_disk.unwrap_or(u64::MAX), relaxed);
        let at = match setup.open_checkpoint_fault {
            None => 0,
            Some(OpenCheckpointFault::First) => crate::OPEN_TRUNCATE_FIRST,
            Some(OpenCheckpointFault::AfterMarker) => crate::OPEN_TRUNCATE_AFTER_MARKER,
        };
        hooks.open_checkpoint_fault.store(at, relaxed);
        set_probe_fault(&hooks, setup.probe_fault);
        set_vacuum_budget(&hooks, setup.vacuum_budget);
        crate::SqliteStore::open_with(path, hooks)
    }

    /// Makes a size probe of the compaction fail, or clears it (`None`).
    pub fn set_compaction_probe_fault(store: &crate::SqliteStore, fault: Option<ProbeFault>) {
        set_probe_fault(&store.compaction, fault);
    }

    /// Sets the `VACUUM` time budget of the writer and of a later open
    /// (`None` uses the production budgets).
    pub fn set_compaction_vacuum_budget(
        store: &crate::SqliteStore,
        budget: Option<std::time::Duration>,
    ) {
        set_vacuum_budget(&store.compaction, budget);
    }

    fn set_probe_fault(hooks: &crate::CompactionHooks, fault: Option<ProbeFault>) {
        let code = match fault {
            None => 0,
            Some(ProbeFault::WalSize) => 1,
            Some(ProbeFault::FreeDisk) => 2,
        };
        hooks
            .probe_fault
            .store(code, std::sync::atomic::Ordering::Relaxed);
    }

    fn set_vacuum_budget(hooks: &crate::CompactionHooks, budget: Option<std::time::Duration>) {
        let ms = budget.map_or(u64::MAX, |budget| {
            u64::try_from(budget.as_millis()).unwrap_or(u64::MAX - 1)
        });
        hooks
            .vacuum_budget_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// The compaction counters.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CompactionCounts {
        /// Passes that ran `VACUUM`.
        pub runs: u64,
        /// Passes that skipped (low disk or an error).
        pub skips: u64,
        /// Whether a marker waits for a compaction.
        pub pending: bool,
        /// Whether the writer's WAL truncate is pending (it is at each open
        /// until the writer's first truncate).
        pub truncate_pending: bool,
        /// Committed writer batches, counted before their replies: a write
        /// that returned is counted.
        pub batches: u64,
        /// `batches` at the writer's last idle pass. When it is at least the
        /// count after a write, the writer has been idle after that write,
        /// and has run any compaction that was due by then.
        pub idle_after: u64,
        /// `VACUUM`s in a row that stopped at their time budget.
        pub budget_stops: u64,
        /// `VACUUM` attempts in a row that did not finish (a budget stop or
        /// any other error).
        pub unfinished: u64,
        /// `sqlite.compaction.over_budget_repeated` warnings logged.
        pub over_budget_warnings: u64,
    }

    /// Reads the compaction counters.
    pub fn compaction_counts(store: &crate::SqliteStore) -> CompactionCounts {
        let hooks = &store.compaction;
        let load = |counter: &std::sync::atomic::AtomicU64| {
            counter.load(std::sync::atomic::Ordering::Relaxed)
        };
        CompactionCounts {
            runs: load(&hooks.runs),
            skips: load(&hooks.skips),
            pending: hooks.pending.load(std::sync::atomic::Ordering::Relaxed),
            truncate_pending: hooks
                .truncate_pending
                .load(std::sync::atomic::Ordering::Relaxed),
            batches: load(&hooks.batches),
            idle_after: load(&hooks.idle_after),
            budget_stops: load(&hooks.budget_stops),
            unfinished: load(&hooks.unfinished),
            over_budget_warnings: load(&hooks.over_budget_warnings),
        }
    }

    /// Sets (or clears) a callback that the writer calls after it removes a
    /// compaction's marker and before the WAL truncate of that removal. A
    /// test can start a reader there.
    pub fn set_compaction_marker_probe(
        store: &crate::SqliteStore,
        probe: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let Ok(mut slot) = store.compaction.marker_probe.0.lock() {
            *slot = probe;
        }
    }

    /// Sets the time budget of a `query_items` page (production uses
    /// [`board_core::limits::QUERY_PAGE_BUDGET_MS`]). The budget tests set a
    /// short or a spent budget to stop a page on the production path.
    pub fn set_query_budget(store: &crate::SqliteStore, budget: std::time::Duration) {
        store.query_budget_ms.store(
            u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Sets the time budget of a hosted inbox scoping read (production uses
    /// 5 seconds).
    pub fn set_scope_budget(store: &crate::SqliteStore, budget: std::time::Duration) {
        store.scope_budget_ms.store(
            u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Sets the cap of the small-set path of a `query_items` page
    /// (production uses [`board_core::limits::QUERY_SMALL_SET_CAP`]). The
    /// cap tests set a small cap to force the boundary between the paths.
    pub fn set_query_small_set_cap(store: &crate::SqliteStore, cap: usize) {
        store
            .query_small_set_cap
            .store(cap, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a frozen delivery of a notice leaves out the item title (the
    /// notice of an expired wait target), read on a connection to the store.
    pub fn hides_item_title(
        conn: &rusqlite::Connection,
        topic: Option<board_core::Topic>,
        seq: Option<board_core::Seq>,
    ) -> Result<bool, board_store::StoreError> {
        crate::delivery::hides_item_title(conn, topic, seq)
    }

    /// Sets the transaction clock for writes and wiki reads.
    pub fn set_writer_clock(
        store: &crate::SqliteStore,
        clock: Arc<dyn Fn() -> board_core::Timestamp + Send + Sync>,
    ) {
        if let Ok(mut slot) = store.writer_clock.0.write() {
            *slot = clock;
        }
    }

    /// For each small-set candidate of `query`, in the filter's order,
    /// whether its read stays inside the bound-value limit. The probe skips
    /// a candidate that does not fit, and the page uses the present path.
    pub fn small_set_candidates_fit(query: &board_store::FilterQuery) -> Vec<bool> {
        crate::query::small_set_candidates_fit(query)
    }

    /// The `EXPLAIN QUERY PLAN` detail lines of the first statement of a
    /// keyed `query_items` page for `query`, on `conn` (a connection to a
    /// store's database), through the page's own driver choice with a
    /// small-set cap of `small_set_cap`. With `after` (the values of the
    /// order's key, as a page token holds them), the statement continues
    /// after that key, as a later page does. A plan check asserts the access
    /// path of a page shape, not the exact plan text.
    pub fn keyed_page_plan(
        conn: &rusqlite::Connection,
        query: &board_store::FilterQuery,
        small_set_cap: usize,
        after: Option<Vec<rusqlite::types::Value>>,
    ) -> Result<Vec<String>, board_store::StoreError> {
        crate::query::keyed_page_plan(conn, query, small_set_cap, after)
    }

    /// Sets the probe that budgeted pages call at each check of their
    /// deadline ([`Step`]), or removes it (`None`). A probe can wait, so that
    /// the deadline passes at a step that the test chooses.
    pub fn set_query_probe(store: &crate::SqliteStore, probe: Option<Probe>) {
        store.query_probe.set(probe);
    }

    /// Sets the deadline mode that each new budgeted read uses.
    pub fn set_query_deadline(store: &crate::SqliteStore, deadline: QueryDeadline) {
        store.query_probe.set_deadline(deadline);
    }

    /// Makes each unread-count read wait `delay` before it reads, or
    /// removes the wait (`None`). A test makes the count slow this way.
    pub fn set_unread_delay(store: &crate::SqliteStore, delay: Option<std::time::Duration>) {
        let millis = delay.map_or(0, |delay| {
            u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)
        });
        store
            .unread_delay_ms
            .store(millis, std::sync::atomic::Ordering::Relaxed);
    }

    /// Makes the next budgeted event read (`events_after_budgeted`) return
    /// `error` instead of reading, once. A test drives a task wait into a
    /// `snapshot_required` this way.
    pub fn fail_next_events_after_budgeted(
        store: &crate::SqliteStore,
        error: board_store::StoreError,
    ) {
        if let Ok(mut next) = store.next_events_after_error.lock() {
            *next = Some(error);
        }
    }

    /// The private scan positions that the store's continuation cache holds.
    pub fn scan_continuations(store: &crate::SqliteStore) -> usize {
        store.scan_continuations.len()
    }

    /// Drops every private scan position from the continuation cache, as
    /// eviction does.
    pub fn evict_scan_continuations(store: &crate::SqliteStore) {
        store.scan_continuations.clear();
    }

    /// The open receivers of the store's event feed. A task wait that
    /// waits for the next event holds one, so a test
    /// waits for the count to grow, to know that the waits are open.
    pub fn feed_receivers(store: &crate::SqliteStore) -> usize {
        store.feed.receiver_count()
    }

    /// The holders of the query permits' semaphore other than the store:
    /// each budgeted read that waits for a permit (its pending acquire holds
    /// one), and each result of [`hold_query_permits`] or read that holds
    /// permits. A test waits for it to grow, to know that a read reached the
    /// permit wait.
    pub fn query_permit_users(store: &crate::SqliteStore) -> usize {
        Arc::strong_count(&store.query_permits) - 1
    }

    /// Takes every query permit, bounded by a 5 s timeout so a leaked
    /// permit fails cleanly. Drop the result to give the permits back.
    pub async fn hold_query_permits(
        store: &crate::SqliteStore,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StoreError> {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Arc::clone(&store.query_permits)
                .acquire_many_owned(u32::try_from(crate::QUERY_READERS).unwrap_or(u32::MAX)),
        )
        .await
        .map_err(|_| StoreError::Unavailable("timed out waiting for query permits".into()))?
        .map_err(|e| StoreError::Unavailable(e.to_string()))
    }

    /// The holders of the inbox scope permits' semaphore other than the store.
    pub fn inbox_scope_permit_users(store: &crate::SqliteStore) -> usize {
        Arc::strong_count(&store.inbox_scope_permits) - 1
    }

    /// Takes every inbox scope permit, bounded by a 5 s timeout so a
    /// leaked permit fails cleanly. Drop the result to give them back.
    pub async fn hold_inbox_scope_permits(
        store: &crate::SqliteStore,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StoreError> {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Arc::clone(&store.inbox_scope_permits)
                .acquire_many_owned(u32::try_from(crate::INBOX_SCOPE_READERS).unwrap_or(u32::MAX)),
        )
        .await
        .map_err(|_| StoreError::Unavailable("timed out waiting for inbox scope permits".into()))?
        .map_err(|e| StoreError::Unavailable(e.to_string()))
    }

    /// Runs `f` on every pooled read connection, with every read permit
    /// held, so no read uses a connection at that time. A test reaches the
    /// connection of a stopped page this way, whatever the order of the pool.
    pub async fn on_every_reader<T: Send + 'static>(
        store: &crate::SqliteStore,
        mut f: impl FnMut(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<Vec<T>, StoreError> {
        let permits = hold_read_permits(store).await?;
        let readers = Arc::clone(&store.readers);
        tokio::task::spawn_blocking(move || {
            let _permits = permits;
            let mut pool = readers
                .lock()
                .map_err(|e| StoreError::Internal(e.to_string()))?;
            if pool.len() != crate::READERS {
                return Err(StoreError::Internal(format!(
                    "{} of {} read connections are in the pool",
                    pool.len(),
                    crate::READERS
                )));
            }
            pool.iter_mut().map(&mut f).collect()
        })
        .await
        .map_err(|e| StoreError::Internal(e.to_string()))?
    }

    /// Holds all permits of the regular reader pool until the guard drops.
    pub async fn hold_read_permits(
        store: &crate::SqliteStore,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StoreError> {
        Arc::clone(&store.permits)
            .acquire_many_owned(u32::try_from(crate::READERS).unwrap_or(u32::MAX))
            .await
            .map_err(|error| StoreError::Unavailable(error.to_string()))
    }
}
