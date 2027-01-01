//! The shared daemon service that validates requests and dispatches them to a
//! backend-neutral [`Store`](board_store::Store).

use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(all(test, feature = "test-support"))]
tokio::task_local! {
    pub(crate) static SWEEP_HOLD: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

use board_core::{
    ActivityQuery, ActivityScope, ActorRef, Agent, AgentId, AgentKind, AgentLookup, AgentPatch,
    AgentState, Attachment, AttachmentId, BoardRef, BoardWatchLevel, CommentKind, Cursor,
    DeliveryChannelRegistration, DeliveryReach, Description, Event, Fingerprint, ItemRef, Link,
    LinkKind, NewAgent, PageRequest, Presence, PresenceState, Priority, StatusCategory, Timestamp,
    TokenDigest, WikiLimits,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, MarkDuplicate, MoveTo, NewBoard,
        NewItem, NewStatus, Position, Precondition, ReleaseItem, SetOwner, SetSubscriptionLevel,
        SetWaiting, StatusPatch,
    },
    limits,
};
use board_core::{BoardId, ItemId, ItemKind, OwnerFilter, ProjectId, StatusId, StatusRef, TaskId};
use board_protocol::{
    ApiError, Manifest, ManifestLimits,
    event::EventEnvelope,
    feature,
    rpc::{
        self, AttachmentDeleted, AttachmentResult, BackupResult, BoardColumn, BoardView,
        BoardWritten, Claimed, CommentWritten, DaemonStatus, Deleted, DuplicateWritten, EventBatch,
        EventPage, ItemInfo, ItemWritten, RelationWritten, Request, RequestBody, ShutdownAck,
        StatusDeleted, StatusList, StatusWritten, StatusesWritten,
    },
};
use board_store::{
    AgentListQuery, DeliveryReader, EventFilter, HostedActivityRequest, Idempotency, LedgerRow,
    MemberListQuery, Store, StoreError, StoreGaps, StoredResult, WriteCtx, Written,
};
use serde::Serialize;
use serde_json::Value;

use crate::attachments::{AttachmentLimits, AttachmentService, EraseGuard, ErasePassError};
use crate::hub::EventHub;
use crate::presence::{PresenceRegistry, PresenceStreamGuard};
use board_blob::{BlobLock, BlobObject, BlobStore};

// Four permits let one delete write while another erases.
const DELETE_WORKERS: usize = 4;
const DELETE_PERMIT_WAIT: Duration = Duration::from_secs(10);

/// TTL for each cached unread count entry.
const UNREAD_CACHE_TTL: Duration = Duration::from_secs(5);
/// Maximum tracked agents in the unread count cache.
const UNREAD_CACHE_MAX: usize = 10_000;
/// Maximum buffered feed events drained synchronously per cache access.
const UNREAD_FEED_DRAIN_CAP: usize = 256;

#[derive(Debug)]
struct UnreadCacheState {
    entries: HashMap<AgentId, (u64, Instant)>,
    inbox: board_store::InboxFeed,
    events: board_store::EventFeed,
}

/// In-memory cache of per-agent unread counts.
///
/// A single mutex protects both the committed-event feeds and the cached
/// entries so a concurrent reader never observes drained feeds before
/// invalidation completes. A generation counter (`AtomicU64`) guards
/// against stale fills from reads that overlap a concurrent commit.
#[derive(Debug)]
struct UnreadCache {
    generation: AtomicU64,
    state: Mutex<UnreadCacheState>,
}

impl UnreadCache {
    fn new(inbox: board_store::InboxFeed, events: board_store::EventFeed) -> Self {
        Self {
            generation: AtomicU64::new(0),
            state: Mutex::new(UnreadCacheState {
                entries: HashMap::new(),
                inbox,
                events,
            }),
        }
    }

    /// Drains up to `UNREAD_FEED_DRAIN_CAP` buffered events from each
    /// committed store feed while holding the cache lock, invalidating
    /// entries on any change or overflow. Returns `true` when both feeds
    /// are caught up (safe to serve or populate cache).
    fn sync_locked(&self, state: &mut UnreadCacheState) -> bool {
        let inbox = state.inbox.drain_ready(UNREAD_FEED_DRAIN_CAP);
        let events = state.events.drain_ready(UNREAD_FEED_DRAIN_CAP);
        let overflow = inbox == board_store::DrainStatus::Overflow
            || events == board_store::DrainStatus::Overflow;
        let changed = overflow
            || inbox == board_store::DrainStatus::Changed
            || events == board_store::DrainStatus::Changed;
        if changed {
            self.generation.fetch_add(1, Ordering::Release);
            state.entries.clear();
        }
        !overflow
    }

    fn get(&self, agent: AgentId) -> Option<u64> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.sync_locked(&mut state) {
            return None;
        }
        state
            .entries
            .get(&agent)
            .and_then(|(count, at)| (at.elapsed() < UNREAD_CACHE_TTL).then_some(*count))
    }

    fn generation(&self) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = self.sync_locked(&mut state);
        self.generation.load(Ordering::Acquire)
    }

    /// Inserts `count` for `agent` only when both feeds are caught up and
    /// the generation matches `expected_gen`.
    fn set_if_gen(&self, agent: AgentId, count: u64, expected_gen: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.sync_locked(&mut state) {
            return;
        }
        // The generation bump in `invalidate_on_mutation` happens BEFORE
        // the mutex is acquired there, so we see the new value here.
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return;
        }
        if state.entries.len() >= UNREAD_CACHE_MAX && !state.entries.contains_key(&agent) {
            state
                .entries
                .retain(|_, (_, at)| at.elapsed() < UNREAD_CACHE_TTL);
        }
        if state.entries.len() < UNREAD_CACHE_MAX || state.entries.contains_key(&agent) {
            state.entries.insert(agent, (count, Instant::now()));
        }
    }

    /// Bumps the generation and clears all entries.
    ///
    /// The generation is incremented with `Release` ordering BEFORE the
    /// mutex is acquired, so any concurrent `set_if_gen` that holds the
    /// mutex will load the new generation and reject its write.
    fn invalidate_on_mutation(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.clear();
    }
}

/// Calls `invalidate_on_mutation` when dropped.
///
/// Wrap a mutating dispatch with this guard to ensure cache invalidation
/// fires even when the dispatch returns an error after the write commits.
struct MutateGuard<'a>(&'a UnreadCache, bool);

impl Drop for MutateGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.invalidate_on_mutation();
        }
    }
}

/// Metadata shared by the daemon status endpoint and discovery record.
#[derive(Debug, Clone)]
pub struct DaemonMeta {
    /// Daemon package version.
    pub version: String,
    /// Build identifier.
    pub build: String,
    /// Process identifier.
    pub pid: u32,
    /// When the daemon started.
    pub started_at: Timestamp,
    /// Optional loopback HTTP URL.
    pub http_url: Option<String>,
    /// Resolved fleet executable used for fleet delivery, if one was found.
    pub fleet_bin: Option<String>,
}

/// The validated request dispatcher and daemon lifecycle signals.
#[derive(Debug, Clone)]
pub struct Board {
    store: Arc<dyn Store>,
    /// The methods and features the store never serves (`Store::gaps`).
    pub(crate) gaps: StoreGaps,
    meta: DaemonMeta,
    hub: Arc<EventHub>,
    presence: PresenceRegistry,
    presence_window: Duration,
    shutdown: tokio::sync::watch::Sender<bool>,
    identities: Arc<Mutex<HashMap<AgentId, IdentityState>>>,
    /// The agents' disable epochs, read by the delivery worker.
    pub(crate) disables: crate::delivery::Disables,
    pub(crate) delivery:
        Arc<std::sync::OnceLock<tokio::sync::mpsc::Sender<crate::delivery::Probe>>>,
    pub(crate) delivery_nudges: Arc<std::sync::OnceLock<tokio::sync::mpsc::Sender<AgentId>>>,
    pub(crate) delivery_counts: Arc<crate::delivery::DeliveryCounts>,
    pub(crate) message_rate: Arc<Mutex<crate::message_rate::MessageRate>>,
    attachments: Option<Arc<AttachmentService>>,
    delete_workers: Arc<tokio::sync::Semaphore>,
    delete_wait: Duration,
    /// Pauses a delete after its write and before its erase.
    #[cfg(feature = "test-support")]
    delete_committed_hook: Option<crate::attachments::HookSlot>,
    wiki_limits: WikiLimits,
    unread_cache: Arc<UnreadCache>,
    /// Whether `/mcp` is served (`boardd --mcp-http`).
    mcp_http: bool,
    /// Whether MCP Events are served (`boardd --mcp-events`).
    mcp_events: bool,
    /// The test hooks (`crate::test_support`); built only with
    /// `test-support`.
    #[cfg(feature = "test-support")]
    hooks: Arc<crate::test_support::Hooks>,
}

#[derive(Debug, Default)]
struct IdentityState {
    /// One revocation signal per credential (token digest), so revoking one
    /// token never trips a newer, still-current one of the same agent.
    tokens: HashMap<TokenDigest, TokenSignal>,
    harness_ref: Option<String>,
    last_touch: Option<Instant>,
    /// Last delivery recovery nudge sent to the worker.
    last_probe_nudge: Option<Instant>,
    /// The agent's credential lock ([`Authenticated::credential`]).
    credential: Arc<CredentialLock>,
    /// Credential changes of this agent that set their revocation flags
    /// before their commit and have not ended yet ([`PendingRevocation`]).
    /// While one is in flight, every tracked credential reads as revoked,
    /// also one first tracked meanwhile.
    changing: usize,
}

/// The revocation signal of one tracked credential.
#[derive(Debug)]
struct TokenSignal {
    /// True while the credential must not be trusted: a change of the agent
    /// is in flight, a change ended with an unknown outcome, or the store
    /// confirmed the revocation. Streams of the credential end when it rises.
    flag: tokio::sync::watch::Sender<bool>,
    /// Set (before `flag`) only when the store confirmed that the credential
    /// is revoked ([`Board::revoke_stale`]). A set `flag` without it is not
    /// a revocation: the answer is a retryable `unavailable`, never 401, so
    /// a client keeps a token that stays valid.
    confirmed: Arc<std::sync::atomic::AtomicBool>,
}

impl TokenSignal {
    fn new(flag: bool) -> Self {
        Self {
            flag: tokio::sync::watch::channel(flag).0,
            confirmed: Arc::default(),
        }
    }
}

/// The answer to a request whose credential has a pending change: the same
/// for every token, and it says nothing about which token the change
/// revokes. Retryable: the client sends the request again with its token.
pub fn credential_change_pending() -> ApiError {
    ApiError::credential_change_pending()
}

/// One credential change (a rotation or a disable) from before its store
/// commit to its outcome. It sets the revocation flag of every tracked
/// credential of the agent before the commit, so a check after the commit
/// never reads a stale "not revoked" (fail closed: while the change is in
/// flight, a check answers the retryable [`credential_change_pending`], not
/// 401, so a client keeps a token that a refused change leaves valid; only
/// `revoke_stale` makes a flag a confirmed revocation). When it ends known (the
/// store refused it before any commit, or it committed and `revoke_stale`
/// ran) and no other change is in flight, the credentials still tracked are
/// current, and their flags clear. When it ends unknown (an error after the
/// commit, or a panic), it retires every tracked flag (set, and dropped from
/// the map), so a later authentication reads the store again.
struct PendingRevocation {
    board: Board,
    agent: AgentId,
    known: bool,
    /// False only under the test hook `skip_precommit_revocation`: then
    /// this change sets and clears no flag. Release builds have no field.
    #[cfg(feature = "test-support")]
    active: bool,
}

impl PendingRevocation {
    fn begin(board: &Board, agent: AgentId) -> Result<Self, ApiError> {
        #[cfg(feature = "test-support")]
        if board.hooks().take_skip_precommit_revocation() {
            return Ok(Self {
                board: board.clone(),
                agent,
                known: false,
                active: false,
            });
        }
        let mut identities = board
            .identities
            .lock()
            .map_err(|_| ApiError::internal("identity lock poisoned"))?;
        let state = identities.entry(agent).or_default();
        state.changing += 1;
        for signal in state.tokens.values() {
            signal.flag.send_replace(true);
        }
        Ok(Self {
            board: board.clone(),
            agent,
            known: false,
            #[cfg(feature = "test-support")]
            active: true,
        })
    }
}

impl Drop for PendingRevocation {
    fn drop(&mut self) {
        #[cfg(feature = "test-support")]
        if !self.active {
            return;
        }
        let Ok(mut identities) = self.board.identities.lock() else {
            return;
        };
        let Some(state) = identities.get_mut(&self.agent) else {
            return;
        };
        state.changing = state.changing.saturating_sub(1);
        if !self.known {
            for (_, signal) in state.tokens.drain() {
                signal.flag.send_replace(true);
            }
        } else if state.changing == 0 {
            for signal in state.tokens.values() {
                signal.flag.send_replace(false);
            }
        }
    }
}

#[derive(Debug)]
enum CredentialChange {
    Rotate(TokenDigest),
    Disable,
}

/// Authenticated public identity and a stream cancellation signal.
#[derive(Debug, Clone)]
pub struct Authenticated {
    /// Current public agent row.
    pub agent: Agent,
    token_digest: TokenDigest,
    /// Becomes true when this credential must not be trusted: a change of
    /// the agent is in flight or ended unknown, or it is revoked
    /// ([`Self::refusal`] tells them apart).
    pub revoked: tokio::sync::watch::Receiver<bool>,
    /// Whether the store confirmed the revocation ([`TokenSignal`]).
    confirmed: Arc<std::sync::atomic::AtomicBool>,
    /// The agent's credential lock (#174 Table E): a rotation or a disable
    /// holds it (shared) from before its store commit until `revoked`
    /// flips, and an egress decides each frame while it holds it alone.
    pub credential: Arc<CredentialLock>,
    /// The credential lock's unknown count when this credential was
    /// authenticated, noted before the recheck read (#174 re-check, item 2):
    /// a change whose state became unknown after that read is seen by every
    /// later check of this request, also one that starts after the upload.
    pub unknowns: u64,
}

/// The credential lock of one agent (#174 gate, Table E). The rule: a frame
/// release and a credential change never overlap.
///
/// - A credential change (a rotation or a disable) holds the SHARED side
///   from before its store commit until its revocation signal is sent, so
///   two changes of one agent do not wait for each other directly (an admin
///   change can go through while a self-change waits in the store). The
///   lock is fair, so a frame that waits behind a held change also holds
///   back a later change, for at most the frame's wait cap (10 s by
///   default); then the frame ends its response. A change that
///   cannot get there (its post-commit read fails, its task panics, or the
///   store fails it in an unknown state) marks the state unknown before it
///   releases the lock. A change that the store refuses before any commit
///   leaves the state known.
/// - An egress decides each frame while it holds the EXCLUSIVE side, and
///   drops it before the frame goes to the client: a frame never holds the
///   lock across an await on the client, so a slow client never delays a
///   credential change. Frames of one agent take turns for their decision
///   only. The lock is fair: a waiting frame stops new changes from going
///   ahead of it.
///
/// So a response that started before an unknown outcome never sends again.
#[derive(Debug, Default)]
pub struct CredentialLock {
    lock: Arc<tokio::sync::RwLock<()>>,
    unknown: std::sync::atomic::AtomicU64,
    #[cfg(feature = "test-support")]
    pub(crate) refusal_reads: std::sync::atomic::AtomicUsize,
    /// Wakes [`Self::unknown_past`] when the unknown count rises.
    unknown_rose: tokio::sync::Notify,
}

impl CredentialLock {
    /// The exclusive side for one frame decision, waited for at most
    /// `limit` (a change in progress holds the shared side); `None` past
    /// it. Hold it only to decide, never across an await on the client.
    pub async fn decide(&self, limit: Duration) -> Option<tokio::sync::RwLockWriteGuard<'_, ()>> {
        tokio::time::timeout(limit, self.lock.write()).await.ok()
    }

    /// The exclusive side for one decision, only when it is free now (no
    /// wait): `None` while a change (or another decision) holds the lock.
    pub fn try_decide(&self) -> Option<tokio::sync::RwLockWriteGuard<'_, ()>> {
        self.lock.try_write().ok()
    }

    /// How many changes of this agent ended in an unknown state. A response
    /// notes it when it starts; a change in the count closes the response.
    pub fn unknowns(&self) -> u64 {
        self.unknown.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Returns once the unknown count is no longer `baseline` (the count
    /// that [`Authenticated::unknowns`] noted): an open stream of this
    /// credential, such as the inbox stream that `board mcp`'s revocation
    /// watch follows, ends then (#174 r4, R4-D02).
    pub async fn unknown_past(&self, baseline: u64) {
        loop {
            let rose = self.unknown_rose.notified();
            tokio::pin!(rose);
            // Registered before the check, so a rise between the check and
            // the wait still wakes it.
            rose.as_mut().enable();
            if self.unknowns() != baseline {
                return;
            }
            rose.await;
        }
    }

    /// Takes the shared side for one change.
    async fn change(self: &Arc<Self>) -> CredentialChangeGuard {
        CredentialChangeGuard {
            shared: Some(Arc::clone(&self.lock).read_owned().await),
            lock: Arc::clone(self),
            known: false,
        }
    }
}

/// One credential change, holding the shared side. Dropping it before it is
/// known ([`Self::signalled`], [`Self::refused`]) marks the state unknown
/// (an error after the commit, or a panic), and only then releases the
/// lock.
struct CredentialChangeGuard {
    lock: Arc<CredentialLock>,
    shared: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    known: bool,
}

impl CredentialChangeGuard {
    /// The revocation signal is sent: the state is known.
    fn signalled(mut self) {
        self.known = true;
    }

    /// The store refused the change before any commit: nothing changed.
    fn refused(mut self) {
        self.known = true;
    }
}

impl Drop for CredentialChangeGuard {
    fn drop(&mut self) {
        if !self.known {
            self.lock
                .unknown
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.lock.unknown_rose.notify_waiters();
        }
        drop(self.shared.take());
    }
}

impl Authenticated {
    /// Compares a reported session with this request's registration.
    pub fn check_session_mismatch(&self, method: &str, client_session: Option<&str>) {
        if let Some(session) =
            client_session.filter(|value| board_core::is_valid_client_session(value))
            && let Some(expected) = self.agent.harness_ref.as_deref()
        {
            log_session_mismatch(self.agent.id, method, session, expected);
        }
    }

    /// Carries the exact authenticated credential into transactional writes.
    pub fn actor(&self) -> ActorRef {
        ActorRef::Agent {
            agent: board_core::AgentRef::from(&self.agent),
            token_digest: self.token_digest,
        }
    }

    /// The refusal of this credential when its revocation flag is set, with
    /// no await: 401 `credential revoked` only when the store confirmed the
    /// revocation, else [`credential_change_pending`] (a change is in flight
    /// or ended unknown, and the token can stay valid).
    pub fn refusal(&self) -> Option<ApiError> {
        #[cfg(feature = "test-support")]
        self.credential
            .refusal_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (*self.revoked.borrow()).then(|| flag_refusal(&self.confirmed))
    }
}

fn flag_refusal(confirmed: &std::sync::atomic::AtomicBool) -> ApiError {
    if confirmed.load(std::sync::atomic::Ordering::Acquire) {
        ApiError::unauthorized("credential revoked")
    } else {
        credential_change_pending()
    }
}

fn credential_active(agent: &Agent, now: Timestamp) -> bool {
    agent.state == AgentState::Active && agent.expires_at.is_none_or(|expires_at| expires_at > now)
}

impl Board {
    /// Creates a board service over a backend-neutral store.
    pub fn new(store: Arc<dyn Store>, meta: DaemonMeta) -> Self {
        Self::with_presence_window(store, meta, Duration::from_mins(5))
    }

    /// Creates a board service with the configured agent presence window.
    pub fn with_presence_window(
        store: Arc<dyn Store>,
        meta: DaemonMeta,
        presence_window: Duration,
    ) -> Self {
        let hub = Arc::new(EventHub::new(Arc::clone(&store)));
        let unread_cache = Arc::new(UnreadCache::new(store.inbox_feed(), store.feed()));
        let (shutdown, _) = tokio::sync::watch::channel(false);
        Self {
            gaps: store.gaps(),
            store,
            meta,
            hub,
            presence: PresenceRegistry::new(presence_window),
            presence_window,
            shutdown,
            identities: Arc::new(Mutex::new(HashMap::new())),
            disables: crate::delivery::Disables::default(),
            delivery: Arc::new(std::sync::OnceLock::new()),
            delivery_nudges: Arc::new(std::sync::OnceLock::new()),
            delivery_counts: Arc::default(),
            message_rate: Arc::new(Mutex::new(crate::message_rate::MessageRate::default())),
            attachments: None,
            delete_workers: Arc::new(tokio::sync::Semaphore::new(DELETE_WORKERS)),
            delete_wait: DELETE_PERMIT_WAIT,
            #[cfg(feature = "test-support")]
            delete_committed_hook: None,
            wiki_limits: WikiLimits::default(),
            unread_cache,
            mcp_http: false,
            mcp_events: false,
            #[cfg(feature = "test-support")]
            hooks: Arc::default(),
        }
    }

    /// The test hooks.
    #[cfg(feature = "test-support")]
    pub(crate) fn hooks(&self) -> &crate::test_support::Hooks {
        &self.hooks
    }

    /// Returns the cache's current generation counter.
    ///
    /// Callers read this BEFORE the store read and pass it to
    /// [`unread_cache_set_if_gen`] so a concurrent mutation can be detected.
    pub fn unread_cache_generation(&self) -> u64 {
        self.unread_cache.generation()
    }

    /// Returns the cached unread count for `agent`, or `None` on a miss.
    pub fn unread_cache_get(&self, agent: AgentId) -> Option<u64> {
        self.unread_cache.get(agent)
    }

    /// Stores a freshly read count for `agent`, provided the cache's
    /// generation still matches `expected_gen`. Silently discards the write
    /// when a mutation invalidated the cache during the store read.
    pub fn unread_cache_set_if_gen(&self, agent: AgentId, count: u64, expected_gen: u64) {
        self.unread_cache.set_if_gen(agent, count, expected_gen);
    }

    /// Clears the unread count cache so tests can exercise a cold store read.
    #[cfg(feature = "test-support")]
    pub fn clear_unread_cache(&self) {
        self.unread_cache.invalidate_on_mutation();
    }

    /// Loads last-seen profiles into the daemon's in-memory presence registry.
    pub async fn initialize_presence(&self) -> Result<(), ApiError> {
        let mut after = None;
        loop {
            let page = self
                .store
                .list_agents(PageRequest {
                    limit: board_core::limits::MAX_PAGE_LIMIT,
                    after,
                })
                .await
                .map_err(map_store_error)?;
            let next = page.next;
            self.presence.seed(page.items);
            let Some(next_page) = next else {
                return Ok(());
            };
            after = Some(next_page);
        }
    }

    /// Starts the bounded once-a-minute lapse sweep until daemon shutdown.
    pub fn start_presence_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let presence = self.presence.clone();
        let mut shutdown = self.shutdown_receiver();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.tick().await;
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow_and_update() {
                            break;
                        }
                    }
                    _ = interval.tick() => presence.sweep(Timestamp::now()),
                }
            }
        })
    }

    /// Starts the attachment collector. It tries pending erasures first.
    /// It runs collector passes on demand and on a timer until shutdown.
    /// It stops at once if attachment storage is not configured.
    pub fn start_attachment_collector(&self) -> tokio::task::JoinHandle<()> {
        let attachments = self.attachments.clone();
        let mut shutdown = self.shutdown_receiver();
        tokio::spawn(async move {
            let Some(attachments) = attachments else {
                return;
            };
            match attachments.erase_pending_blobs().await {
                Ok(report) if report.failed > 0 => {
                    tracing::warn!(failed = report.failed, "attachment.erase.incomplete");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(error_class = ?error.code, "attachment.erase.failed"),
            }
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_mins(10),
                Duration::from_hours(1),
            );
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow_and_update() {
                            break;
                        }
                    }
                    () = attachments.wait_for_collection() => {
                        if collect_or_shutdown(&mut shutdown, &attachments).await {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        if collect_or_shutdown(&mut shutdown, &attachments).await {
                            break;
                        }
                    }
                }
            }
        })
    }

    /// Presence window in seconds, advertised in the protocol manifest.
    pub fn presence_window_secs(&self) -> u64 {
        self.presence_window.as_secs()
    }

    /// Current in-memory presence for a known agent, with minute-rounded last-seen time.
    pub fn presence_for(&self, agent: AgentId, now: Timestamp) -> Option<Presence> {
        self.presence.get(agent, now)
    }

    /// Current presence transition revision.
    pub fn presence_revision(&self) -> board_core::PresenceRev {
        self.presence.revision()
    }

    /// Current connection and recent-request sets used for presence filters.
    fn presence_query_parts(&self, now: Timestamp) -> (Vec<AgentId>, Vec<AgentId>) {
        self.presence.query_sets(now)
    }

    /// Registers one stream and subscribes to global presence transitions.
    pub fn presence_stream(
        &self,
        agent: &Agent,
        now: Timestamp,
    ) -> (
        PresenceStreamGuard,
        tokio::sync::broadcast::Receiver<board_protocol::sse::PresenceFrame>,
    ) {
        self.presence.stream(agent, now)
    }

    /// Enables attachment operations over a backend-neutral blob store.
    #[must_use]
    pub fn with_attachments(
        mut self,
        blobs: Arc<dyn BlobStore>,
        lock: BlobLock,
        limits: AttachmentLimits,
    ) -> Self {
        self.attachments = Some(Arc::new(AttachmentService::new(
            Arc::clone(&self.store),
            blobs,
            lock,
            limits,
        )));
        self
    }

    /// Test only: a hook that each upload awaits after its admission and
    /// before it takes the publication lock. Call it right after
    /// [`Self::with_attachments`]; it does nothing without attachments.
    #[doc(hidden)]
    #[must_use]
    pub fn with_upload_admitted_hook(mut self, hook: crate::attachments::UploadHook) -> Self {
        if let Some(service) = self.attachments.as_mut().and_then(Arc::get_mut) {
            service.set_admitted_hook(hook);
        }
        self
    }

    /// Sets a hook that runs after a delete commits and before its erase starts.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_delete_committed_hook(mut self, hook: crate::attachments::UploadHook) -> Self {
        self.delete_committed_hook = Some(crate::attachments::HookSlot(hook));
        self
    }

    /// Sets the delete worker limit for tests.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_delete_workers_for_testing(mut self, workers: usize) -> Self {
        self.delete_workers = Arc::new(tokio::sync::Semaphore::new(workers));
        self
    }

    /// Sets how long a delete waits for a permit, for tests.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub const fn with_delete_wait_for_testing(mut self, wait: Duration) -> Self {
        self.delete_wait = wait;
        self
    }

    /// Serves MCP over Streamable HTTP at `/mcp` (ADR 0002) and announces the
    /// `mcp.http` feature.
    #[must_use]
    pub fn with_mcp_http(mut self, enabled: bool) -> Self {
        self.mcp_http = enabled;
        self
    }

    /// Restricts hosted reads of board and item data to the agent's boards.
    /// The global agent directory, service metadata and recipient-private
    /// inbox retain their existing access rules. Hosted statistics and HTTP MCP
    /// task waits remain unavailable. Hosted event reads require board grants.
    /// Requires administrator grants for hosted board membership.
    /// Disabled by default. Local administrator access rules do not change.
    /// Configure once before serving requests. All users of this store share
    /// the same policy.
    ///
    /// # Panics
    /// Panics if the store does not support hosted membership grants.
    #[must_use]
    pub fn with_hosted_read_scope(self, enabled: bool) -> Self {
        self.store.set_admin_grants_only(enabled);
        self
    }

    /// Returns the actor whose board membership limits a hosted read.
    #[must_use]
    pub fn hosted_read_member(&self, actor: &ActorRef) -> Option<AgentId> {
        match actor {
            ActorRef::Agent { agent, .. } if self.store.admin_grants_only() => Some(agent.id),
            ActorRef::Agent { .. }
            | ActorRef::LocalAdmin
            | ActorRef::LocalAdminOnBehalfOf { .. } => None,
        }
    }

    async fn resolve_read_board(
        &self,
        board: &BoardRef,
        member: Option<AgentId>,
    ) -> Result<BoardId, ApiError> {
        match member {
            Some(member) => self.store.resolve_board_for_member(board, member).await,
            None => self.store.resolve_board(board).await,
        }
        .map_err(|error| map_read_error(member, error, "board"))
    }

    /// Refuses a read whose board data is not yet scoped for hosted agents.
    pub fn require_unscoped_read(&self, actor: &ActorRef) -> Result<(), ApiError> {
        if self.hosted_read_member(actor).is_some() {
            return Err(ApiError::not_found("read not available"));
        }
        Ok(())
    }

    /// Resolves event board selectors, then checks their grants together.
    pub async fn event_filter_refs(
        &self,
        boards: &[BoardRef],
        actor: &ActorRef,
    ) -> Result<EventFilter, ApiError> {
        let selectors = event_board_selectors(boards)?;
        let member = self.hosted_read_member(actor);
        let mut ids = Vec::with_capacity(boards.len());
        for board in selectors {
            ids.push(match board {
                BoardRef::Id(id) => *id,
                BoardRef::Slug(_) => self.resolve_read_board(board, member).await?,
            });
        }
        self.event_filter(ids, actor).await
    }

    /// Builds an event filter and checks all explicitly requested boards.
    pub async fn event_filter(
        &self,
        mut boards: Vec<BoardId>,
        actor: &ActorRef,
    ) -> Result<EventFilter, ApiError> {
        boards.sort_unstable();
        boards.dedup();
        let member = self.hosted_read_member(actor);
        if let Some(member) = member
            && !boards.is_empty()
            && self
                .store
                .board_memberships(member, &boards)
                .await
                .map_err(|error| map_hosted_read_error(error, "board"))?
                .len()
                != boards.len()
        {
            return Err(ApiError::not_found("board not found"));
        }
        Ok(EventFilter {
            boards,
            item: None,
            member,
        })
    }

    /// Resolves an event item selector without looking up a board-local
    /// reference on an ungranted board.
    pub async fn resolve_event_item(
        &self,
        item: &ItemRef,
        actor: &ActorRef,
    ) -> Result<ItemId, ApiError> {
        if let Some(member) = self.hosted_read_member(actor) {
            return self
                .store
                .resolve_item_for_member(item, member)
                .await
                .map_err(|error| map_hosted_read_error(error, "item"));
        }
        self.store.resolve_item(item).await.map_err(map_store_error)
    }

    async fn activity_project(
        &self,
        reference: &ItemRef,
        actor: &ActorRef,
    ) -> Result<ProjectId, ApiError> {
        match self.resolve_event_item(reference, actor).await? {
            ItemId::Project(id) => Ok(id),
            ItemId::Task(_) => Err(ApiError::invalid_request(
                "expected a project item reference",
            )),
        }
    }

    /// Checks activity feature fields and bounds before any hosted read scope is opened.
    pub fn check_activity_filters(&self, params: &rpc::ActivityParams) -> Result<(), ApiError> {
        if (params.all_boards.is_some()
            || params.source.is_some()
            || params.boards.is_some()
            || params.projects.is_some())
            && !self.store.supports_activity_filters()
        {
            return Err(ApiError::unsupported("activity filters are unavailable"));
        }
        board_core::ActivityFilters::validate_counts(
            params.boards.as_ref().map(Vec::len),
            params.projects.as_ref().map(Vec::len),
        )
        .map_err(|e| ApiError::invalid_request(e.to_string()))?;
        page_request(params.limit, params.after.clone())?;
        Ok(())
    }

    async fn activity_filters(
        &self,
        params: &rpc::ActivityParams,
        actor: &ActorRef,
    ) -> Result<board_core::ActivityFilters, ApiError> {
        let member = self.hosted_read_member(actor);
        let mut filters = board_core::ActivityFilters {
            viewer: actor.id(),
            ..board_core::ActivityFilters::default()
        };
        if let Some(source) = &params.source {
            let lookup = activity_source(source, filters.viewer)?;
            let id = self.store.get_agent(&lookup).await.map(|agent| agent.id);
            filters.source = Some(id.map_err(|error| map_read_error(member, error, "agent"))?);
        }
        if let Some(boards) = &params.boards {
            let mut ids = Vec::with_capacity(boards.len());
            for board in boards {
                ids.push(self.resolve_read_board(board, member).await?);
            }
            filters.boards = Some(ids);
        }
        if let Some(projects) = &params.projects {
            let mut ids = Vec::with_capacity(projects.len());
            for project in projects {
                ids.push(self.activity_project(project, actor).await?);
            }
            filters.projects = Some(ids);
        }
        Ok(filters)
    }

    async fn event_envelopes<'a>(
        &self,
        events: impl IntoIterator<Item = &'a Event>,
        filter: &EventFilter,
    ) -> Result<(Vec<EventEnvelope>, Option<bool>), ApiError> {
        let store_id = self.store.store_id();
        let envelope = |event| EventEnvelope::from_event(store_id, event);
        let Some(member) = filter.member else {
            return Ok((events.into_iter().map(envelope).collect(), None));
        };
        let scoped: Vec<_> = events
            .into_iter()
            .filter_map(|event| {
                let scope = event.board_scope();
                (!scope.is_empty()).then_some((event, scope))
            })
            .collect();
        let mut boards: Vec<_> = scoped
            .iter()
            .flat_map(|(_, scope)| scope.iter().copied())
            .chain(filter.boards.iter().copied())
            .collect();
        boards.sort_unstable();
        boards.dedup();
        if boards.is_empty() {
            return Ok((Vec::new(), None));
        }
        let granted = self
            .store
            .board_memberships(member, &boards)
            .await
            .map_err(map_store_error)?;
        if !filter.boards.iter().all(|board| granted.contains(board)) {
            return Err(ApiError::not_found("board not found"));
        }
        let mut snapshot_required = false;
        let mut envelopes = Vec::new();
        for (event, scope) in scoped {
            if scope.iter().all(|board| granted.contains(board)) {
                envelopes.push(EventEnvelope::from_hosted_event(store_id, event));
            } else if !event.body.is_dependency_recount()
                && event.board.is_some_and(|board| granted.contains(&board))
            {
                snapshot_required = true;
            }
        }
        Ok((envelopes, snapshot_required.then_some(true)))
    }

    fn event_page(&self, page: board_core::Page<Event>, hosted: bool) -> Result<Value, ApiError> {
        let envelope = if hosted {
            EventEnvelope::from_hosted_event
        } else {
            EventEnvelope::from_event
        };
        let store = self.store.store_id();
        value_capped(&EventPage {
            items: page
                .items
                .iter()
                .map(|event| envelope(store, event))
                .collect(),
            next: page.next,
            cursor: page.cursor,
        })
    }

    /// Reads attachment metadata for an RPC or the final HTTP download check.
    pub async fn read_attachment(
        &self,
        id: AttachmentId,
        actor: &ActorRef,
    ) -> Result<board_store::Snapshot<Attachment>, ApiError> {
        if let Some(member) = self.hosted_read_member(actor) {
            self.store
                .get_attachment_for_member(id, member)
                .await
                .map_err(|error| map_hosted_read_error(error, "attachment"))
        } else {
            self.store.get_attachment(id).await.map_err(map_store_error)
        }
    }

    /// Checks access to the attachment before opening its stored content.
    pub async fn download_attachment(
        &self,
        id: AttachmentId,
        actor: &ActorRef,
    ) -> Result<(Attachment, BlobObject), ApiError> {
        let attachments = self
            .attachments
            .as_ref()
            .ok_or_else(|| ApiError::unsupported("attachment storage is not configured"))?;
        let (attachment, key) = if let Some(member) = self.hosted_read_member(actor) {
            self.store
                .attachment_blob_for_member(id, member)
                .await
                .map_err(|error| map_hosted_read_error(error, "attachment"))?
        } else {
            self.store
                .attachment_blob(id)
                .await
                .map_err(map_store_error)?
        }
        .value;
        attachments.download(attachment, &key).await
    }

    /// Gives hosted agents the same membership guidance for RPC and uploads.
    pub fn membership_error(&self, actor: &ActorRef, mut error: ApiError) -> ApiError {
        if self.hosted_read_member(actor).is_some()
            && matches!(
                error.conflict_reason(),
                Some(board_core::ConflictReason::NotAMember { .. })
            )
        {
            error.message =
                "agent is not a member of the board; ask a board administrator for access".into();
            if let Some(Value::Object(details)) = &mut error.details {
                details.insert("self_join_allowed".into(), Value::Bool(false));
            }
        }
        error
    }

    /// Whether `/mcp` is served.
    pub fn mcp_http(&self) -> bool {
        self.mcp_http
    }

    /// Serves experimental MCP Events and announces the `mcp.events`
    /// feature (ADR 0002, M2), on stdio and on `/mcp`.
    #[must_use]
    pub fn with_mcp_events(mut self, enabled: bool) -> Self {
        self.mcp_events = enabled;
        self
    }

    /// Returns the configured attachment service, when enabled.
    pub fn attachments(&self) -> Option<&Arc<AttachmentService>> {
        self.attachments.as_ref()
    }

    /// Sets the validated limits for the paired wiki vaults.
    #[must_use]
    pub fn with_wiki_limits(mut self, limits: WikiLimits) -> Self {
        self.wiki_limits = limits;
        self
    }

    /// Limits shared by the raw write route and the Store transaction.
    pub fn wiki_limits(&self) -> WikiLimits {
        self.wiki_limits
    }

    /// Builds the manifest for this daemon's configured features.
    pub fn manifest(&self) -> Manifest {
        let mut manifest = Manifest::current_with_presence_window(self.presence_window_secs());
        if let Some(attachments) = &self.attachments {
            let limits = attachments.limits();
            manifest.limits = Some(ManifestLimits {
                wiki_max_page_bytes: None,
                attachment_max_bytes: Some(limits.max_bytes),
                attachment_board_quota_bytes: Some(limits.quota_bytes),
                attachment_total_bytes: Some(limits.total_quota_bytes),
                presence_window_secs: Some(self.presence_window_secs()),
                wait_questions_max: Some(board_core::limits::MAX_WAIT_QUESTIONS as u64),
                wait_question_id_max_bytes: Some(
                    board_core::limits::MAX_WAIT_QUESTION_ID_BYTES as u64,
                ),
                wait_question_header_max_chars: Some(
                    board_core::limits::MAX_WAIT_QUESTION_HEADER_CHARS as u64,
                ),
                wait_question_prompt_max_chars: Some(
                    board_core::limits::MAX_WAIT_QUESTION_PROMPT_CHARS as u64,
                ),
                wait_options_max: Some(board_core::limits::MAX_WAIT_OPTIONS as u64),
                wait_option_label_max_chars: Some(
                    board_core::limits::MAX_WAIT_OPTION_LABEL_CHARS as u64,
                ),
                wait_option_description_max_chars: Some(
                    board_core::limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS as u64,
                ),
                wait_context_max_bytes: Some(board_core::limits::MAX_WAIT_CONTEXT_BYTES as u64),
                wait_rendered_max_bytes: Some(
                    board_core::limits::MAX_WAITING_QUESTION_BYTES as u64,
                ),
                wait_answer_freeform_max_bytes: Some(
                    board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES as u64,
                ),
                wait_answer_comment_max_bytes: Some(board_core::limits::MAX_COMMENT_BYTES as u64),
                filter_max_conditions: Some(board_core::limits::MAX_FILTER_CONDITIONS as u64),
                filter_max_values: Some(board_core::limits::MAX_FILTER_VALUES as u64),
                filter_max_text_bytes: Some(board_core::limits::MAX_FILTER_TEXT_BYTES as u64),
                query_page_budget_ms: Some(board_core::limits::QUERY_PAGE_BUDGET_MS),
                query_max_groups: Some(board_core::limits::MAX_QUERY_GROUPS as u64),
                query_max_sub_groups: Some(board_core::limits::MAX_QUERY_SUB_GROUPS as u64),
            });
        } else {
            manifest
                .features
                .retain(|name| *name != feature::ATTACHMENTS);
            manifest.methods.retain(|name| {
                !matches!(
                    name.as_str(),
                    "list_attachments" | "get_attachment" | "delete_attachment" | "backup"
                )
            });
        }
        if let Some(limits) = &mut manifest.limits {
            limits.wiki_max_page_bytes = Some(self.wiki_limits.max_page_bytes());
        }
        if self.mcp_http {
            manifest.features.push(feature::MCP_HTTP.to_owned());
        }
        if self.mcp_events {
            manifest.features.push(feature::MCP_EVENTS.to_owned());
        }
        if self.store.admin_grants_only() {
            manifest
                .features
                .push(feature::BOARD_JOIN_REQUIRES_GRANT.to_owned());
            manifest.events.push("board_access_ended".to_owned());
        }
        if !self.store.supports_activity_filters() {
            manifest
                .features
                .retain(|name| *name != feature::ACTIVITY_FILTERS);
        }
        if !self.store.supports_resolve_items() {
            manifest
                .features
                .retain(|name| *name != feature::ITEM_RESOLVE_REFS);
            manifest.methods.retain(|name| name != "resolve_items");
        }
        if !self.store.supports_favorites() {
            manifest.features.retain(|name| name != feature::FAVORITES);
            manifest.methods.retain(|name| {
                !matches!(name.as_str(), "favorite" | "unfavorite" | "list_favorites")
            });
        }
        if !self.store.supports_board_order() {
            manifest
                .features
                .retain(|name| name != feature::BOARD_ORDER);
            manifest
                .methods
                .retain(|name| !matches!(name.as_str(), "get_board_order" | "set_board_order"));
            manifest
                .conflict_reasons
                .retain(|name| name != "board_order_changed");
        }
        if !self.store.supports_milestones() {
            manifest
                .features
                .retain(|n| n != feature::PROJECT_MILESTONES);
            manifest
                .methods
                .retain(|n| !MILESTONE_METHODS.contains(&n.as_str()));
            manifest
                .conflict_reasons
                .retain(|r| !MILESTONE_CONFLICTS.contains(&r.as_str()));
        }
        manifest
            .methods
            .retain(|name| !self.gaps.methods.contains(&name.as_str()));
        manifest
            .features
            .retain(|name| !self.gaps.features.contains(&name.as_str()));
        if !manifest.has_feature(feature::FAVORITES) {
            manifest.events.retain(|kind| kind != "favorites_changed");
        }
        if !manifest.has_feature(feature::PROJECT_MILESTONES) {
            manifest
                .events
                .retain(|k| !MILESTONE_EVENTS.contains(&k.as_str()));
        }
        if !manifest.has_feature(feature::ATTACHMENTS) {
            manifest
                .features
                .retain(|name| name != feature::ATTACHMENT_PATHS);
        }
        if self.gaps.features.contains(&feature::ATTACHMENTS)
            && let Some(limits) = &mut manifest.limits
        {
            limits.attachment_max_bytes = None;
            limits.attachment_board_quota_bytes = None;
            limits.attachment_total_bytes = None;
        }
        if self.gaps.features.contains(&feature::COMMENT_REACTIONS) {
            manifest.reactions.clear();
        }
        manifest
    }

    /// Authenticates a bearer credential; digest resolution uses a unique index.
    pub async fn authenticate(&self, token: &str) -> Result<Authenticated, ApiError> {
        self.authenticate_mode(token, true).await
    }

    /// Authenticates a bearer credential, optionally recording activity and nudging probes.
    pub async fn authenticate_mode(
        &self,
        token: &str,
        record: bool,
    ) -> Result<Authenticated, ApiError> {
        let digest = TokenDigest::new(Sha256::digest(token.as_bytes()).into());
        let agent = self
            .store
            .agent_by_token(&digest)
            .await
            .map_err(map_store_error)?
            .filter(|agent| credential_active(agent, Timestamp::now()))
            .ok_or_else(|| ApiError::unauthorized("a valid agent token is required"))?;
        let (revoked, confirmed, touch, credential, unknowns) = {
            let mut identities = self
                .identities
                .lock()
                .map_err(|_| ApiError::internal("identity lock poisoned"))?;
            let state = identities.entry(agent.id).or_default();
            state.harness_ref.clone_from(&agent.harness_ref);
            let touch = state
                .last_touch
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                && record;
            if touch {
                state.last_touch = Some(Instant::now());
            }
            // A credential first tracked during a change starts revoked, as
            // the change set every tracked one ([`PendingRevocation`]).
            let changing = state.changing > 0;
            let signal = state
                .tokens
                .entry(digest)
                .or_insert_with(|| TokenSignal::new(changing));
            let (revoked, confirmed) = (signal.flag.subscribe(), Arc::clone(&signal.confirmed));
            // Noted before the recheck below: a change that commits after
            // that read either fails it or is counted after this note.
            let unknowns = state.credential.unknowns();
            (
                revoked,
                confirmed,
                touch,
                Arc::clone(&state.credential),
                unknowns,
            )
        };
        // Subscribe before rechecking so rotation between lookup and stream
        // creation either invalidates this lookup or trips this receiver.
        let mut agent = self
            .store
            .agent_by_token(&digest)
            .await
            .map_err(map_store_error)?
            .filter(|agent| credential_active(agent, Timestamp::now()))
            .ok_or_else(|| ApiError::unauthorized("a valid agent token is required"))?;
        if *revoked.borrow() {
            return Err(flag_refusal(&confirmed));
        }
        let previous_seen = agent.last_seen_at;
        let now = Timestamp::now();
        if touch {
            if let Err(error) = self.store.touch_agent(agent.id, now).await {
                tracing::warn!(
                    error_class = store_error_class(&error),
                    "agent.touch.failed"
                );
            }
            agent.last_seen_at = Some(agent.last_seen_at.map_or(now, |seen| seen.max(now)));
        }
        if *revoked.borrow() {
            return Err(flag_refusal(&confirmed));
        }
        if record {
            self.presence.touch_agent(&agent, previous_seen, now);
        }
        if agent
            .delivery_channels
            .iter()
            .any(|channel| channel.state == board_core::DeliveryChannelState::Degraded)
            && let Some(sender) = self.delivery_nudges.get().filter(|_| record)
        {
            let should_nudge = {
                let mut identities = self
                    .identities
                    .lock()
                    .map_err(|_| ApiError::internal("identity lock poisoned"))?;
                let state = identities.entry(agent.id).or_default();
                let should_nudge = state
                    .last_probe_nudge
                    .is_none_or(|sent| sent.elapsed() >= Duration::from_secs(60));
                if should_nudge {
                    state.last_probe_nudge = Some(Instant::now());
                }
                should_nudge
            };
            if should_nudge {
                let _ = sender.try_send(agent.id);
            }
        }
        Ok(Authenticated {
            agent,
            token_digest: digest,
            revoked,
            confirmed,
            credential,
            unknowns,
        })
    }

    /// Confirms that a credential authenticated earlier is still current.
    ///
    /// Called after an authenticated call completes and before its answer is
    /// sent. Revocation is permanent (a rotated or disabled token never becomes
    /// valid again), so a credential that is still current now was current for
    /// the whole call: a read or a replay that raced a rotation or a disable
    /// cannot return data under the revoked token.
    pub async fn still_valid(&self, auth: &Authenticated) -> Result<(), ApiError> {
        if let Some(refusal) = auth.refusal() {
            return Err(refusal);
        }
        #[cfg(feature = "test-support")]
        if let Some(error) = self.hooks().take_credential_check_error() {
            return Err(map_store_error(error));
        }
        let current = self
            .store
            .agent_by_token(&auth.token_digest)
            .await
            .map_err(map_store_error)?
            .filter(|agent| {
                agent.id == auth.agent.id && credential_active(agent, Timestamp::now())
            });
        if current.is_none() {
            return Err(ApiError::unauthorized("credential revoked"));
        }
        Ok(())
    }

    /// Trips the revocation signal of every tracked credential of `id` that is
    /// no longer current in the store. Deciding by the committed state, not by
    /// which change ran last, keeps two rotations that finish out of commit
    /// order from revoking the newer token.
    async fn revoke_stale(&self, id: AgentId) -> Result<(), ApiError> {
        #[cfg(feature = "test-support")]
        if self.hooks().take_fail_revocation_read() {
            return Err(ApiError::internal("test hook: the revocation read failed"));
        }
        let tracked: Vec<TokenDigest> = {
            let identities = self
                .identities
                .lock()
                .map_err(|_| ApiError::internal("identity lock poisoned"))?;
            identities
                .get(&id)
                .map(|state| state.tokens.keys().copied().collect())
                .unwrap_or_default()
        };
        let mut stale = Vec::new();
        for digest in tracked {
            let current = self
                .store
                .agent_by_token(&digest)
                .await
                .map_err(map_store_error)?
                .is_some_and(|agent| agent.id == id && credential_active(&agent, Timestamp::now()));
            if !current {
                stale.push(digest);
            }
        }
        let mut identities = self
            .identities
            .lock()
            .map_err(|_| ApiError::internal("identity lock poisoned"))?;
        if let Some(state) = identities.get_mut(&id) {
            for digest in stale {
                if let Some(signal) = state.tokens.remove(&digest) {
                    signal
                        .confirmed
                        .store(true, std::sync::atomic::Ordering::Release);
                    signal.flag.send_replace(true);
                }
            }
        }
        Ok(())
    }

    async fn change_credential(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        change: CredentialChange,
    ) -> Result<Written<Agent>, ApiError> {
        let board = self.clone();
        let ctx = ctx.clone();
        // A store job can commit even when its caller drops the reply future.
        // Keep revocation attached to that job, independent of HTTP cancellation.
        // Dropping this JoinHandle detaches the item instead of cancelling it.
        let credential = {
            let mut identities = self
                .identities
                .lock()
                .map_err(|_| ApiError::internal("identity lock poisoned"))?;
            Arc::clone(&identities.entry(agent).or_default().credential)
        };
        let disabling = matches!(&change, CredentialChange::Disable);
        let scope = board_store::write_scope::capture();
        tokio::spawn(board_store::write_scope::resume(scope, async move {
            // The shared side, from before the commit until the signal; an
            // error after the commit or a panic marks the state unknown
            // (#174 Table E).
            let guard = credential.change().await;
            // Flags set before the commit, so a check after it never passes.
            let mut pending = PendingRevocation::begin(&board, agent)?;
            // Raise the receiver epoch before the store call.
            let delivery_stop = disabling.then(|| board.disables.begin(agent));
            #[cfg(feature = "test-support")]
            if let Some((held, release)) = board.hooks().take_change_hold() {
                let _ = held.send(());
                let _ = release.await;
            }
            #[cfg(feature = "test-support")]
            let refused_by_hook = board.hooks().take_refuse_credential_change();
            #[cfg(not(feature = "test-support"))]
            let refused_by_hook: Option<StoreError> = None;
            let written = if let Some(error) = refused_by_hook {
                Err(error)
            } else {
                match change {
                    CredentialChange::Rotate(digest) => {
                        board.store.rotate_agent_token(&ctx, agent, digest).await
                    }
                    CredentialChange::Disable => board.store.disable_agent(&ctx, agent).await,
                }
            };
            // The store call returned (committed, refused or failed): a
            // retry reads the outcome in the store, so it does not wait for
            // the post-commit reads below.
            drop(delivery_stop);
            let written = match written {
                Ok(written) => written,
                // A refusal rolls the transaction back: nothing committed.
                Err(
                    error @ (StoreError::Unauthorized
                    | StoreError::NotFound { .. }
                    | StoreError::Conflict(_)
                    | StoreError::Invalid(_)
                    | StoreError::Forbidden(_)
                    | StoreError::Unsupported(_)
                    | StoreError::SchemaMismatch(_)
                    | StoreError::LocalAdminRequired),
                ) => {
                    // Flags clear before the lock goes, so no frame decides
                    // on a flag of a change that never committed.
                    pending.known = true;
                    drop(pending);
                    guard.refused();
                    return Err(map_store_error(error));
                }
                // Any other failure may follow a commit: unknown (fail closed).
                Err(error) => return Err(map_store_error(error)),
            };
            #[cfg(feature = "test-support")]
            if let Some((committed, release)) = board.hooks().take_commit_hold() {
                let _ = committed.send(());
                let _ = release.await;
            }
            #[cfg(feature = "test-support")]
            assert!(
                !board.hooks().take_panic_after_commit(),
                "test hook: a panic after the credential commit"
            );
            if disabling {
                board
                    .presence
                    .update_agent(&written.value, Timestamp::now());
            }
            board.revoke_stale(agent).await.map_err(|error| {
                if disabling || error.code == board_protocol::ErrorCode::Unauthorized {
                    error
                } else {
                    tracing::warn!(
                        error_class = ?error.code,
                        "daemon.credential.revocation_read_failed"
                    );
                    ApiError::write_outcome_unknown(false)
                }
            })?;
            pending.known = true;
            drop(pending);
            guard.signalled();
            Ok(written)
        }))
        .await
        .map_err(|_| {
            if disabling {
                ApiError::internal("credential operation interrupted")
            } else {
                ApiError::write_outcome_unknown(false)
            }
        })?
    }

    /// Runs an `update_agent` channel change on a detached task, keeping the
    /// agent's delivery stop guard held until the store write returns.
    async fn update_agent_with_delivery_stop(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        patch: AgentPatch,
    ) -> Result<Written<Agent>, ApiError> {
        let board = self.clone();
        let ctx = ctx.clone();
        let scope = board_store::write_scope::capture();
        let delivery_stop = self.disables.begin(agent);
        // Keep the delivery stop guard attached until the store call returns,
        // even when the caller drops this reply future.
        tokio::spawn(board_store::write_scope::resume(scope, async move {
            let written = board.store.update_agent(&ctx, agent, patch).await;
            drop(delivery_stop);
            written.map_err(map_store_error)
        }))
        .await
        .map_err(|_| ApiError::internal("agent update interrupted"))?
    }

    pub(crate) async fn expire_due_agents(&self, limit: u32) -> Result<Vec<AgentId>, ApiError> {
        #[cfg(feature = "test-support")]
        let now = Timestamp(
            Timestamp::now()
                .0
                .saturating_add(self.hooks().sweep_clock_ms()),
        );
        #[cfg(not(feature = "test-support"))]
        let now = Timestamp::now();
        let ctx = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now,
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let mut raised = HashSet::new();
        let mut guards = Vec::new();
        for agent_id in self.disables.live_agents() {
            if self
                .store
                .get_agent(&AgentLookup::Id(agent_id))
                .await
                .is_ok_and(|agent| {
                    agent.state == AgentState::Active
                        && agent.expires_at.is_some_and(|at| at <= now)
                })
            {
                guards.push(self.disables.begin(agent_id));
                raised.insert(agent_id);
            }
        }
        #[cfg(all(test, feature = "test-support"))]
        if let Ok(release) = SWEEP_HOLD.try_with(|(ready, release)| {
            ready.notify_one();
            Arc::clone(release)
        }) {
            release.notified().await;
        }
        // Expiring an agent may write waiting_on notices to other agents'
        // inboxes; invalidate on drop even if the call errors or cancels.
        let _invalidate = MutateGuard(&self.unread_cache, true);
        let expired = self.store.expire_agents(&ctx, limit).await;
        drop(guards);
        let report = |error| {
            tracing::error!("agent.expiry_sweep.failed");
            error
        };
        let expired = expired
            .map_err(|error| {
                let stopped = is_stopped_write(self.store.as_ref(), &error);
                let error = map_store_error(error);
                if stopped { error } else { report(error) }
            })?
            .value;
        for agent_id in &expired {
            if !raised.contains(agent_id) {
                self.disables.raise(*agent_id);
            }
        }
        for agent_id in &expired {
            let agent = self
                .store
                .get_agent(&AgentLookup::Id(*agent_id))
                .await
                .map_err(map_store_error)
                .map_err(report)?;
            self.presence.update_agent(&agent, Timestamp::now());
            self.revoke_stale(*agent_id).await.map_err(report)?;
        }
        Ok(expired)
    }

    pub(crate) fn start_expiry_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let board = self.clone();
        let mut shutdown = self.shutdown_receiver();
        tokio::spawn(async move {
            while !*shutdown.borrow() {
                let mut failed = false;
                loop {
                    match board.expire_due_agents(128).await {
                        Ok(expired) if !expired.is_empty() => {}
                        Ok(_) => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                let now = Timestamp::now();
                let poll_at = Timestamp(now.0.saturating_add(60_000));
                let next_due = if failed {
                    Timestamp(now.0.saturating_add(1_000))
                } else {
                    board
                        .store
                        .next_agent_expiry()
                        .await
                        .ok()
                        .flatten()
                        .map_or(poll_at, |expiry| expiry.min(poll_at))
                };
                let delay = Duration::from_millis(
                    u64::try_from(next_due.0.saturating_sub(now.0)).unwrap_or(0),
                );
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {},
                    () = tokio::time::sleep(delay) => {},
                }
            }
        })
    }

    /// Returns the backend-neutral store handle.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// Returns immutable daemon metadata.
    pub fn meta(&self) -> &DaemonMeta {
        &self.meta
    }

    /// Returns the live event hub.
    pub fn hub(&self) -> &EventHub {
        &self.hub
    }

    /// Follows only this authenticated agent's private inbox.
    pub fn inbox_stream(
        &self,
        agent: AgentId,
        resume: Option<Cursor>,
    ) -> impl futures::Stream<Item = crate::InboxHubItem> + Send + 'static + use<> {
        use futures::StreamExt as _;
        self.inbox_stream_tagged(agent, resume)
            .map(|(_, item)| item)
    }

    /// [`Self::inbox_stream`], with each item paired with the redaction
    /// generation checked at its handoff (see `EventHub::subscribe_tagged`).
    pub fn inbox_stream_tagged(
        &self,
        agent: AgentId,
        resume: Option<Cursor>,
    ) -> impl futures::Stream<Item = (u64, crate::InboxHubItem)> + Send + 'static + use<> {
        crate::inbox_hub::subscribe(Arc::clone(&self.store), agent, resume)
    }

    /// Returns a receiver that observes a requested graceful shutdown.
    pub fn shutdown_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Signals the daemon to begin graceful shutdown.
    pub fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Dispatches a typed protocol request and returns its JSON result value.
    ///
    /// Identity comes exclusively from the authenticated transport. Mutations
    /// receive a single timestamp and, when supplied, an idempotency identity
    /// based on the protocol request fingerprint.
    ///
    /// Its writes record the surface `api` (a client that did not name
    /// itself). A transport that knows its client calls `dispatch_from`
    /// with that surface (`/mcp` passes `Surface::Mcp`).
    pub async fn dispatch(&self, request: Request, actor: &ActorRef) -> Result<Value, ApiError> {
        // Boxed: `dispatch_from`'s future is large, and callers hold this one.
        Box::pin(self.dispatch_from(request, actor, Some(board_core::Surface::Api))).await
    }

    /// `dispatch`, recording the client surface the request came through
    /// on the events and comments it writes.
    pub async fn dispatch_from(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
    ) -> Result<Value, ApiError> {
        Box::pin(self.dispatch_inner(request, actor, surface, None, None)).await
    }

    /// `dispatch`, recording the client surface and caller session reported
    /// through `Board-Session` on the events and comments it writes.
    pub async fn dispatch_from_session(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
    ) -> Result<Value, ApiError> {
        Box::pin(self.dispatch_inner(request, actor, surface, client_session, None)).await
    }

    /// Reads the stored result of a keyed mutation again, after `first`
    /// replayed it, and never runs the mutation: a transport sends a replay
    /// again when a delete or purge began while it prepared the reply
    /// (ARCHITECTURE §5 "Buffered copies"). The result is the stored result
    /// that the delete rewrote. When the stored result is gone or replaced
    /// (an expired key, a removed `create_item` key), the result is the
    /// read-first `unavailable` ([`ApiError::read_first`]): `retryable: false`
    /// and `details.read_first: true`, with a message that tells the client to
    /// read the current state before it sends the request again. `row` is
    /// the ledger row of the first answer ([`board_store::commit_note`]):
    /// the read again answers only that row.
    pub async fn replay_stored(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
        first: &Value,
        row: Option<LedgerRow>,
    ) -> Result<Value, ApiError> {
        Box::pin(self.replay_stored_session(request, actor, surface, None, first, row)).await
    }

    /// [`Self::replay_stored`] with the request's reported caller session.
    pub async fn replay_stored_session(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
        first: &Value,
        row: Option<LedgerRow>,
    ) -> Result<Value, ApiError> {
        if !request.body.mutates() {
            return Err(ApiError::internal("only a mutation has a stored result"));
        }
        let again = Some((first, row));
        Box::pin(self.dispatch_inner(request, actor, surface, client_session, again)).await
    }

    async fn dispatch_inner(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
        again: Option<(&Value, Option<LedgerRow>)>,
    ) -> Result<Value, ApiError> {
        let member = self
            .hosted_read_member(actor)
            .filter(|_| request.body.mutates());
        let method = request.body.name();
        if self.gaps.methods.contains(&method) {
            return Err(ApiError::store_unsupported(gap_label(method)));
        }
        // Capture before the request is moved into the dispatch future.
        let is_mutating = request.body.mutates();
        // Any mutation may change inbox counts for any agent. The guard
        // fires invalidation on drop so it also covers the case where the
        // write commits but the dispatch then returns an error.
        let _invalidate = MutateGuard(&self.unread_cache, is_mutating);
        let target = member.map(|_| hosted_write_target(&request.body));
        let dispatch =
            Box::pin(self.dispatch_checked(request, actor, surface, client_session, again));
        let mut result = if let Some((member, target)) = member.zip(target) {
            board_store::write_scope::run(member, method, target, dispatch).await
        } else {
            dispatch.await
        }?;
        if matches!(
            method,
            "list_inbox" | "read_messages" | "inbox_hook" | "inbox_after"
        ) {
            // A first run has marked its messages read: a failed scoping
            // asks the caller to read the same ids again.
            let first_read = method == "read_messages"
                && again.is_none()
                && result.get("replayed") != Some(&Value::Bool(true));
            self.scope_inbox_result(actor, method, &mut result)
                .await
                .map_err(|error| {
                    if first_read {
                        first_run_messages_unreleased()
                    } else {
                        error
                    }
                })?;
        }
        Ok(result)
    }

    async fn dispatch_checked(
        &self,
        request: Request,
        actor: &ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
        again: Option<(&Value, Option<LedgerRow>)>,
    ) -> Result<Value, ApiError> {
        // The write-time token guard on the request's meta:
        // the idempotency key is stored with the result, so it is checked
        // before any lookup. (`on_behalf_of` is an agent id, no caller text.)
        if let Some(key) = &request.meta.idempotency_key
            && board_core::holds_token(key.as_str())
        {
            return Err(token_refused(request.body.name(), "meta.idempotency_key"));
        }
        if request.meta.on_behalf_of.is_some() && !actor.is_local_admin() {
            return Err(ApiError::forbidden(
                "on_behalf_of is only accepted for local-administrator requests",
            ));
        }
        self.authorize(&request.body, actor).await?;
        let effective_actor = if let Some(agent_id) = request.meta.on_behalf_of {
            let agent = self
                .store
                .get_agent(&AgentLookup::Id(agent_id))
                .await
                .map_err(map_store_error)?;
            if !credential_active(&agent, Timestamp::now()) {
                return Err(ApiError::forbidden(
                    "on_behalf_of must identify an active agent",
                ));
            }
            ActorRef::LocalAdminOnBehalfOf {
                agent: board_core::AgentRef::from(&agent),
            }
        } else {
            actor.clone()
        };
        self.check_session_write(&request.body, &effective_actor, client_session.as_deref())
            .await?;
        if request.meta.idempotency_key.is_some()
            && (matches!(
                request.body,
                RequestBody::RegisterAgent(_)
                    | RequestBody::RotateAgentToken(_)
                    | RequestBody::TestDelivery(_)
            ) || actor.is_local_admin())
        {
            return Err(ApiError::invalid_request(
                "token issuance, delivery probes and local administration cannot use idempotency keys",
            ));
        }
        let is_mutating = request.body.mutates();
        let keyed_create = matches!(
            &request.body,
            RequestBody::CreateItem(params) if params.key.is_some()
        );
        let fingerprint = (is_mutating && (request.meta.idempotency_key.is_some() || keyed_create))
            .then(|| request.fingerprint());
        let method = request.body.name().to_owned();
        // A keyed replay also runs the delete's erase. For a number, key or
        // slug, it gets the deleted object's id from the delete event.
        let deleted = match &request.body {
            RequestBody::DeleteComment(params) => Some(ReplayedDelete::Named(
                board_store::ErasureSource::Comment(params.comment),
            )),
            RequestBody::DeleteItem(params) => Some(match params.item {
                board_core::ItemRef::Id(item) => {
                    ReplayedDelete::Named(board_store::ErasureSource::Item(item))
                }
                _ => ReplayedDelete::FromEvent(board_store::DeletedKind::Item),
            }),
            RequestBody::DeleteBoard(params) => Some(match params.board {
                board_core::BoardRef::Id(board) => {
                    ReplayedDelete::Named(board_store::ErasureSource::Board(board))
                }
                board_core::BoardRef::Slug(_) => {
                    ReplayedDelete::FromEvent(board_store::DeletedKind::Board)
                }
            }),
            RequestBody::DeleteAttachment(params) => Some(ReplayedDelete::Named(
                board_store::ErasureSource::Attachment(params.attachment),
            )),
            _ => None,
        };
        let rpc::Request { mut body, meta } = request;
        let idempotency = if is_mutating {
            meta.idempotency_key
                .zip(fingerprint.clone())
                .map(|(key, fingerprint)| Idempotency {
                    key,
                    method: method.clone(),
                    fingerprint,
                })
        } else {
            None
        };
        let key_fingerprint = keyed_create.then_some(fingerprint).flatten();
        let ctx = WriteCtx {
            actor: effective_actor,
            now: Timestamp::now(),
            idempotency,
            surface,
            client_session: client_session
                .and_then(|value| board_core::parse_client_session(&value)),
        };

        // Bind the original reference for the reply watch on ledger hits as well as writes.
        if let RequestBody::Favorite(params) | RequestBody::Unfavorite(params) = &mut body
            && !matches!(params.item, ItemRef::Id(_))
            && board_store::write_scope::agent().is_some()
        {
            let id = self
                .store
                .resolve_item(&params.item)
                .await
                .map_err(map_store_error)?;
            params.item = ItemRef::Id(id);
        }
        let stored = match again {
            // A read again answers only the ledger row of the first answer.
            Some((_, Some(row))) => Some(self.read_own_row(&ctx, Some(row)).await?),
            _ => self.lookup(&ctx, again.is_some()).await?,
        };
        if let Some(stored) = stored {
            // A first answer that had no ledger row has none to read again.
            if again.is_some_and(|(_, row)| row.is_none()) {
                return Err(stored_result_gone());
            }
            tracing::debug!(method, actor = ctx.actor.name(), seq = %stored.cursor.seq, "daemon.dispatch.replayed");
            // A replay read again only reads: the first replay ran the erasure.
            return if again.is_some() {
                replay_result(&method, stored)
            } else {
                self.replay(deleted, stored, &method, &ctx).await
            };
        }
        if is_mutating {
            // Sizes and counts first, with their usual errors: each text
            // the guard reads is within its size limit.
            body.check_stored_text_limits()
                .map_err(|error| ApiError::invalid_request(error.to_string()))?;
            refuse_token_text(&method, &body)?;
        }
        if let Some((first, _)) = again {
            return self
                .replay_item_key_again(body, &ctx, key_fingerprint, first)
                .await;
        }
        let started = std::time::Instant::now();
        // Boxed: the method match is the largest state in this future, and
        // every transport awaits `dispatch` (clippy::large_futures).
        let result = Box::pin(self.dispatch_body(body, &ctx, key_fingerprint)).await;
        let result = if is_mutating {
            result.map_err(|mut error| {
                if error.outcome_is_unknown() {
                    error.retryable = ctx.idempotency.is_some();
                }
                let error = write_error(self.store.as_ref(), &ctx, error);
                self.membership_error(&ctx.actor, error)
            })
        } else {
            result
        };
        let result = result.map(|mut value| {
            if matches!(
                method.as_str(),
                "get_item"
                    | "list_items"
                    | "get_unified_column"
                    | "query_items"
                    | "get_board_view"
                    | "list_comments"
                    | "get_comment"
                    | "list_thread"
                    | "list_inbox"
                    | "read_messages"
            ) {
                enrich_agent_refs(&mut value, &self.presence, Timestamp::now());
            }
            value
        });
        // A keyed request that missed the ledger can fail because the original
        // committed meanwhile: its reference is gone (`not_found`) or now names
        // an item of the other kind (`invalid_request`). Either way the
        // recorded result, if there is one now, is the answer.
        let result = match result {
            Err(error)
                if matches!(
                    error.code,
                    board_protocol::ErrorCode::NotFound | board_protocol::ErrorCode::InvalidRequest
                ) && ctx.idempotency.is_some() =>
            {
                match self.lookup(&ctx, false).await? {
                    Some(stored) => self.replay(deleted, stored, &method, &ctx).await,
                    None => Err(error),
                }
            }
            result => result,
        };
        if is_mutating {
            if let Ok(value) = &result
                && value.get("replayed").and_then(Value::as_bool) != Some(true)
                && let Some(session) = ctx.stored_client_session()
                && let ActorRef::Agent { agent, .. } = &ctx.actor
            {
                let expected = self
                    .identities
                    .lock()
                    .ok()
                    .and_then(|identities| identities.get(&agent.id)?.harness_ref.clone());
                if let Some(expected) = expected {
                    log_session_mismatch(agent.id, &method, session, &expected);
                }
            }
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracing::debug!(
                method,
                actor = ctx.actor.name(),
                elapsed_ms,
                success = result.is_ok(),
                "daemon.dispatch.finished"
            );
        }
        result
    }

    /// Answers a keyed replay. A delete runs its erase, then answers from
    /// its own ledger row, which a delete during the erase can rewrite.
    async fn replay(
        &self,
        deleted: Option<ReplayedDelete>,
        stored: StoredResult,
        method: &str,
        ctx: &WriteCtx,
    ) -> Result<Value, ApiError> {
        let Some(deleted) = deleted.filter(|_| self.attachments.is_some()) else {
            board_store::commit_note::record_row(stored.row());
            return replay_result(method, stored);
        };
        let deleted = stored.erasure.map_or(deleted, ReplayedDelete::Named);
        let erased = self
            .erase_after_replayed_delete(deleted, &stored.cursor, method)
            .await;
        let current = self.read_own_row(ctx, Some(stored.row())).await?;
        erased?;
        replay_result(method, current)
    }

    /// The one read of a request's own ledger row after its commit: it
    /// answers only the row `row` names, by the request's lookup path, and
    /// records that row in the commit note. No row to name, another row
    /// under the key, no row, or a failed read answers `read_first`. A
    /// credential or visibility refusal stays. It never runs an erase.
    async fn read_own_row(
        &self,
        ctx: &WriteCtx,
        row: Option<LedgerRow>,
    ) -> Result<StoredResult, ApiError> {
        let row = row.ok_or_else(stored_result_gone)?;
        #[cfg(feature = "test-support")]
        if self.hooks.take_fail_ledger_read() {
            return Err(stored_result_gone());
        }
        match self.lookup(ctx, true).await {
            Ok(Some(stored)) if stored.row() == row => {
                board_store::commit_note::record_row(row);
                Ok(stored)
            }
            Err(error)
                if matches!(
                    error.code,
                    board_protocol::ErrorCode::Unauthorized
                        | board_protocol::ErrorCode::Forbidden
                        | board_protocol::ErrorCode::NotFound
                ) =>
            {
                Err(error)
            }
            Ok(_) | Err(_) => Err(stored_result_gone()),
        }
    }

    /// Runs a delete with [`Self::delete_and_erase`] and gets the write time
    /// of its ledger row after the write. A failed read gives no time.
    async fn delete_with_ledger<T, W>(
        &self,
        ctx: &WriteCtx,
        what: &'static str,
        replayed: Option<board_store::DeletedKind>,
        write: W,
        source: board_store::ErasureSource,
    ) -> Result<(Written<DeleteAnswer<T>>, Result<(), ApiError>), ApiError>
    where
        T: Send + 'static,
        W: std::future::Future<Output = Result<Written<T>, StoreError>> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        let hosted = self.hosted_read_member(&ctx.actor).is_some();
        let ledger = (self.attachments.is_some() && ctx.idempotency.is_some()).then(|| ctx.clone());
        self.delete_and_erase(
            what,
            ctx.idempotency.is_some(),
            replayed,
            async move {
                let written = write.await?;
                let created_at = match &ledger {
                    Some(ctx) => {
                        let (replayed, cursor) = (written.replayed, written.cursor);
                        ledger_row_created_at(store.as_ref(), ctx, hosted, replayed, cursor).await
                    }
                    None => None,
                };
                Ok(Written {
                    erasure: written.erasure,
                    value: DeleteAnswer {
                        value: written.value,
                        created_at,
                    },
                    events: written.events,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })
            },
            move |_| source,
        )
        .await
    }

    /// Answers a delete after its erase. A keyed delete answers from its
    /// own ledger row.
    async fn delete_answer<T: serde::de::DeserializeOwned>(
        &self,
        ctx: &WriteCtx,
        written: Written<DeleteAnswer<T>>,
        erased: Result<(), ApiError>,
    ) -> Result<Written<T>, ApiError> {
        let (value, inbox_cursor) = if self.attachments.is_some() && ctx.idempotency.is_some() {
            let row = written.value.created_at.map(|created_at| LedgerRow {
                cursor: written.cursor,
                created_at,
            });
            let current = self.read_own_row(ctx, row).await?;
            erased?;
            let current = restored::<T>(current)?;
            (current.value, current.inbox_cursor)
        } else {
            erased?;
            (written.value.value, written.inbox_cursor)
        };
        Ok(Written {
            erasure: written.erasure,
            value,
            events: written.events,
            cursor: written.cursor,
            inbox_cursor,
            replayed: written.replayed,
        })
    }

    /// Runs the erase for a keyed replay. For a number, key or slug, it gets
    /// the id from the event at the stored cursor.
    async fn erase_after_replayed_delete(
        &self,
        deleted: ReplayedDelete,
        cursor: &Cursor,
        method: &str,
    ) -> Result<(), ApiError> {
        if self.attachments.is_none() {
            return Ok(());
        }
        let source = match deleted {
            ReplayedDelete::Named(source) => Some(source),
            ReplayedDelete::FromEvent(kind) => self
                .store
                .deleted_at(cursor, kind)
                .await
                .map_err(map_store_error)?,
        };
        let what = method.strip_prefix("delete_").unwrap_or("comment");
        self.erase_after_delete(source, what).await
    }

    /// Runs [`erase_for_delete`] for a keyed replay in a detached task.
    /// A dropped request does not stop the erase.
    async fn erase_after_delete(
        &self,
        source: Option<board_store::ErasureSource>,
        what: &str,
    ) -> Result<(), ApiError> {
        let Some(attachments) = self.attachments.as_ref() else {
            return Ok(());
        };
        let permit = self.delete_permit().await?;
        let tracked = attachments.track_erase();
        let service = Arc::clone(attachments);
        let store = Arc::clone(&self.store);
        #[cfg(feature = "test-support")]
        let hooks = Arc::clone(&self.hooks);
        let owned = what.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            erase_for_delete(
                #[cfg(feature = "test-support")]
                &hooks,
                &service,
                tracked,
                store.as_ref(),
                source,
                &owned,
                true,
            )
            .await
        })
        .await
        .unwrap_or_else(|_| Err(unfinished_erase(what, true)))
    }

    async fn delete_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
        let permit = Arc::clone(&self.delete_workers).acquire_owned();
        tokio::time::timeout(self.delete_wait, permit)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| ApiError::unavailable("delete capacity is busy; retry later", true))
    }

    /// Runs the store write and erase in one detached task and waits for both.
    /// It checks the root owner before the write. A dropped request does not
    /// stop the erase if the write commits.
    /// `source` identifies the delete's erasure records from the write result.
    /// For an item or board replay from the writer, `replayed` gives the kind.
    /// The task reads the deleted id from the event at the stored cursor.
    /// `what` and `keyed` determine whether an erase failure is retryable.
    /// The caller handles the erase result after its bookkeeping.
    async fn delete_and_erase<T, W, S>(
        &self,
        what: &'static str,
        keyed: bool,
        replayed: Option<board_store::DeletedKind>,
        write: W,
        source: S,
    ) -> Result<(Written<T>, Result<(), ApiError>), ApiError>
    where
        T: Send + 'static,
        W: std::future::Future<Output = Result<Written<T>, StoreError>> + Send + 'static,
        S: FnOnce(&Written<T>) -> board_store::ErasureSource + Send + 'static,
    {
        let permit = self.delete_permit().await?;
        let attachments = self.attachments.clone();
        let tracked = attachments
            .as_ref()
            .and_then(|service| service.track_erase());
        let store = Arc::clone(&self.store);
        #[cfg(feature = "test-support")]
        let hook = self.delete_committed_hook.clone();
        #[cfg(feature = "test-support")]
        let hooks = Arc::clone(&self.hooks);
        let scope = board_store::write_scope::capture();
        // The task has its own commit note scope. Return the note with the result.
        let (result, note) = tokio::spawn(async move {
            let _permit = permit;
            let mut note = board_store::commit_note::CommitNote::default();
            let result = async {
                if let Some(service) = &attachments {
                    service.check_blob_root_owner(what == "attachment").await?;
                }
                let (written, own) =
                    board_store::commit_note::scope(board_store::write_scope::resume(scope, write))
                        .await;
                note = own;
                let written = written.map_err(map_store_error)?;
                #[cfg(feature = "test-support")]
                if let Some(crate::attachments::HookSlot(hook)) = &hook {
                    hook().await;
                }
                let Some(service) = attachments else {
                    return Ok((written, Ok(())));
                };
                let source = match (written.erasure, replayed.filter(|_| written.replayed)) {
                    (Some(trusted), _) => Ok(Some(trusted)),
                    (None, Some(kind)) => store
                        .deleted_at(&written.cursor, kind)
                        .await
                        .map_err(map_store_error),
                    (None, None) => Ok(Some(source(&written))),
                };
                let erased = match source {
                    Ok(source) => {
                        erase_for_delete(
                            #[cfg(feature = "test-support")]
                            &hooks,
                            &service,
                            tracked,
                            store.as_ref(),
                            source,
                            what,
                            keyed,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                Ok((written, erased))
            }
            .await;
            (result, note)
        })
        .await
        .unwrap_or_else(|_| {
            (
                Err(unfinished_erase(what, keyed)),
                board_store::commit_note::CommitNote::default(),
            )
        });
        if let (Some(generation), Ok((written, _))) = (note.expected(), &result) {
            // A first-run comment, item or board delete raises the generation.
            // An attachment delete or a replay does not raise it.
            let raised = what != "attachment" && !written.replayed;
            board_store::commit_note::record_at(generation, raised, note.seq());
        }
        result
    }

    /// The stored result of `ctx`'s key. `again`: a replay read again, for
    /// which a row that another request with the key replaced (after the
    /// first row expired) is a stored result that is gone, not a key reuse.
    async fn lookup(&self, ctx: &WriteCtx, again: bool) -> Result<Option<StoredResult>, ApiError> {
        let Some(identity) = &ctx.idempotency else {
            return Ok(None);
        };
        let result = if self.hosted_read_member(&ctx.actor).is_some() {
            self.store.lookup_scoped_idempotency(ctx).await
        } else {
            self.store
                .lookup_idempotency(
                    ctx.actor.id().ok_or_else(|| {
                        ApiError::invalid_request("an agent is required for idempotency")
                    })?,
                    &identity.key,
                    &identity.method,
                    &identity.fingerprint,
                    ctx.now,
                )
                .await
        };
        result.map_err(|error| match error {
            StoreError::Conflict(board_core::ConflictReason::IdempotencyKeyReused) if again => {
                stored_result_gone()
            }
            error => self.membership_error(&ctx.actor, map_store_error(error)),
        })
    }

    /// [`Self::replay_stored`] for a request with no live ledger row: only a
    /// `create_item` that `first` replayed by its `key` (and no idempotency
    /// key) reads its item again, by the key and fingerprint, and only while
    /// the key still names the item that `first` returned. The store's key
    /// replay never inserts.
    async fn replay_item_key_again(
        &self,
        body: RequestBody,
        ctx: &WriteCtx,
        key_fingerprint: Option<Fingerprint>,
        first: &Value,
    ) -> Result<Value, ApiError> {
        let (RequestBody::CreateItem(params), Some(fingerprint), None) =
            (body, key_fingerprint, &ctx.idempotency)
        else {
            return Err(stored_result_gone());
        };
        let Some(key) = params.key else {
            return Err(stored_result_gone());
        };
        let board = match self.store.resolve_board(&params.board).await {
            Ok(board) => board,
            Err(StoreError::NotFound { .. }) => return Err(stored_result_gone()),
            Err(error) => return Err(map_store_error(error)),
        };
        let written = match self
            .store
            .replay_item_key(ctx, board, key, fingerprint)
            .await
        {
            Ok(written) => written,
            Err(
                error @ StoreError::NotFound {
                    what: "item" | "board",
                },
            ) if self.hosted_read_member(&ctx.actor).is_some() => {
                return Err(map_store_error(error));
            }
            Err(StoreError::NotFound { .. } | StoreError::Conflict(_)) => {
                return Err(stored_result_gone());
            }
            Err(error) => return Err(map_store_error(error)),
        };
        if first.pointer("/item/id") != serde_json::to_value(written.value.item.id).ok().as_ref() {
            return Err(stored_result_gone());
        }
        value(&ItemWritten {
            item: written.value.item,
            created: written.value.created,
            cursor: written.cursor,
            inbox_cursor: written.inbox_cursor,
            replayed: written.replayed,
            mentions: written.value.mentions,
            replaced_wait: None,
            cleared_relation: None,
        })
    }

    async fn claim_next(
        &self,
        ctx: &WriteCtx,
        params: rpc::ClaimNextTaskParams,
        mine: bool,
    ) -> Result<Value, ApiError> {
        let board = self
            .store
            .resolve_board(&params.board)
            .await
            .map_err(map_store_error)?;
        let mut from = Vec::with_capacity(params.from.len());
        for status in &params.from {
            from.push(
                self.store
                    .resolve_status(board, ItemKind::Task, status)
                    .await
                    .map_err(map_store_error)?,
            );
        }
        let to_status = match params.to_status.as_ref() {
            Some(status) => Some(
                self.store
                    .resolve_status(board, ItemKind::Task, status)
                    .await
                    .map_err(map_store_error)?,
            ),
            None => None,
        };
        let mut labels = Vec::with_capacity(params.labels.len());
        for label in &params.labels {
            labels.push(
                self.store
                    .resolve_label(board, label)
                    .await
                    .map_err(map_store_error)?,
            );
        }
        let project = match params.project.as_ref() {
            Some(reference) => Some(self.project_ref(reference).await?),
            None => None,
        };
        let owner = if mine {
            board_core::ClaimNextOwner::Mine
        } else {
            board_core::ClaimNextOwner::Unowned(
                self.target_agent(params.owner.as_ref(), &ctx.actor)
                    .await?
                    .id,
            )
        };
        let written = self
            .store
            .claim_next_task(
                ctx,
                ClaimNext {
                    board,
                    owner,
                    from,
                    to_status,
                    project,
                    labels,
                    min_priority: params.min_priority.map(known_priority).transpose()?,
                    message: params.message,
                    reopen: params.reopen,
                },
            )
            .await
            .map_err(map_store_error)?;
        claimed_written(written)
    }

    async fn target_agent(
        &self,
        reference: Option<&AgentLookup>,
        actor: &ActorRef,
    ) -> Result<Agent, ApiError> {
        let reference = match reference {
            Some(r) => r.clone(),
            None => AgentLookup::Id(actor.id().ok_or_else(|| {
                ApiError::invalid_request("agent is required for local administration")
            })?),
        };
        self.store
            .get_agent(&reference)
            .await
            .map_err(map_store_error)
    }

    /// Who `actor` is as a reader of `delivery` summaries.
    fn delivery_reader(actor: &ActorRef) -> DeliveryReader {
        if actor.is_local_admin() {
            DeliveryReader::All
        } else {
            actor
                .id()
                .map_or(DeliveryReader::Nobody, DeliveryReader::SharedWith)
        }
    }

    /// The `targets` whose `delivery` summary `actor` may read:
    /// all of them for the local administrator; else the
    /// caller itself and every target that shares a board with the caller.
    async fn delivery_readable(
        &self,
        actor: &ActorRef,
        targets: &[AgentId],
    ) -> Result<HashSet<AgentId>, ApiError> {
        if actor.is_local_admin() {
            return Ok(targets.iter().copied().collect());
        }
        let Some(caller) = actor.id() else {
            return Ok(HashSet::new());
        };
        let mut readable = self
            .store
            .agents_sharing_a_board(caller, targets)
            .await
            .map_err(map_store_error)?;
        if targets.contains(&caller) {
            readable.insert(caller);
        }
        Ok(readable)
    }

    async fn check_session_write(
        &self,
        body: &RequestBody,
        actor: &ActorRef,
        session: Option<&str>,
    ) -> Result<(), ApiError> {
        if !body.mutates()
            || matches!(body, RequestBody::Backup(_))
            || !session.is_some_and(board_core::is_valid_client_session)
        {
            return Ok(());
        }
        if matches!(body, RequestBody::AnswerWait(_)) {
            return Err(ApiError::session_write_refused(
                "only the wait recipient outside an agent session may answer a wait; ask your lead",
            ));
        }
        if let Some(id) = actor.id() {
            let kind = self
                .store
                .get_agent(&AgentLookup::Id(id))
                .await
                .map_err(map_store_error)?
                .kind;
            reject_human_session(kind, session)?;
        }
        let admin_ok = matches!(
            body.name(),
            "register_agent" | "update_agent" | "disable_agent" | "test_delivery"
        );
        if actor.is_local_admin() && !admin_ok {
            return Err(ApiError::session_write_refused(
                "only the local administrator outside an agent session may run this write; ask your lead",
            ));
        }
        Ok(())
    }

    async fn authorize(&self, body: &RequestBody, actor: &ActorRef) -> Result<(), ApiError> {
        if matches!(
            body,
            RequestBody::GetBoardOrder(_) | RequestBody::SetBoardOrder(_)
        ) {
            board_store::personal_owner(actor).map_err(map_store_error)?;
            return self
                .store
                .supports_board_order()
                .then_some(())
                .ok_or_else(|| ApiError::store_unsupported("personal board order"));
        }
        if matches!(
            body,
            RequestBody::Favorite(_) | RequestBody::Unfavorite(_) | RequestBody::ListFavorites(_)
        ) {
            board_store::personal_owner(actor).map_err(map_store_error)?;
            return self.require_favorites();
        }
        if MILESTONE_METHODS.contains(&body.name()) {
            self.require_milestones()?;
        }
        if actor.is_local_admin() {
            if matches!(body.name(), "get_settings" | "set_settings")
                || matches!(body, RequestBody::ReactivateWait(params) if params.wait.is_some())
            {
                return Ok(());
            }
            if self.store.admin_grants_only()
                && matches!(
                    body,
                    RequestBody::CreateBoard(_)
                        | RequestBody::ListBoards(_)
                        | RequestBody::GetBoard(_)
                        | RequestBody::GetItem(_)
                        | RequestBody::ResolveItems(_)
                        | RequestBody::ListComments(_)
                        | RequestBody::ListProjectMilestones(_)
                )
            {
                return Ok(());
            }
            return if matches!(
                body,
                RequestBody::DaemonStatus(_)
                    | RequestBody::Shutdown(_)
                    | RequestBody::RegisterAgent(_)
                    | RequestBody::GetAgent(_)
                    | RequestBody::GetPresence(_)
                    | RequestBody::ListAgents(_)
                    | RequestBody::UpdateAgent(_)
                    | RequestBody::RepointFleetChannel(_)
                    | RequestBody::RotateAgentToken(_)
                    | RequestBody::DisableAgent(_)
                    | RequestBody::TestDelivery(_)
                    | RequestBody::DeliveryReport(_)
                    | RequestBody::Backup(_)
                    | RequestBody::SetMemberRole(_)
                    | RequestBody::AddMember(_)
                    | RequestBody::RemoveMember(_)
                    // A pasted secret must be removable by the local
                    // administrator. An edit reaches the store only
                    // to be refused there with `author_required`.
                    | RequestBody::DeleteComment(_)
                    | RequestBody::PurgeCommentRevisions(_)
                    | RequestBody::EditComment(_)
            ) {
                Ok(())
            } else {
                Err(ApiError::unauthorized("an agent token is required"))
            };
        }
        if body.name() == "set_settings" {
            let agent = self.target_agent(None, actor).await?;
            if agent.kind != AgentKind::Human {
                return Err(ApiError::forbidden(
                    "set_settings requires a human or local administrator",
                ));
            }
        }
        match body {
            RequestBody::JoinBoard(_) if self.hosted_read_member(actor).is_some() => Err(
                ApiError::forbidden("an administrator must grant board membership"),
            ),
            RequestBody::LeaveBoard(_) if self.hosted_read_member(actor).is_some() => Err(
                ApiError::forbidden("an administrator must remove board membership"),
            ),
            RequestBody::CreateBoard(_) if self.hosted_read_member(actor).is_some() => {
                Err(admin_required())
            }
            RequestBody::Backup(_) => Err(ApiError::forbidden(
                "backup requires the local administrator",
            )),
            RequestBody::DeliveryReport(_) => Err(ApiError::forbidden(
                "delivery_report requires the local administrator",
            )),
            // The urgent allowlist grants a delivery privilege:
            // a human may not grant it to itself.
            RequestBody::SetSettings(p) if p.settings.delivery.urgent_senders.is_some() => {
                Err(ApiError::with_details(
                    board_protocol::ErrorCode::Forbidden,
                    "delivery.urgent_senders requires the local administrator",
                    Some(serde_json::json!({"reason":"admin_required"})),
                    false,
                ))
            }
            RequestBody::RegisterAgent(_) | RequestBody::DisableAgent(_) => Err(admin_required()),
            RequestBody::UpdateAgent(p) => {
                let target = self.target_agent(p.agent.as_ref(), actor).await?;
                if Some(target.id) != actor.id() {
                    return Err(admin_required());
                }
                if p.harness.is_some() || p.delivery_channels.is_some() {
                    return Err(admin_required());
                }
                if p.harness_ref.is_some()
                    && target.delivery_channels.iter().any(|channel| {
                        matches!(
                            &channel.registration,
                            DeliveryChannelRegistration::Exec { argv, .. }
                                if argv.iter().any(|arg| arg.contains("{session}"))
                        )
                    })
                {
                    return Err(admin_required());
                }
                Ok(())
            }
            RequestBody::RepointFleetChannel(p) => {
                let target = self.target_agent(p.agent.as_ref(), actor).await?;
                if Some(target.id) != actor.id() {
                    return Err(admin_required());
                }
                Ok(())
            }
            RequestBody::TestDelivery(p) => {
                let target = self.target_agent(p.agent.as_ref(), actor).await?;
                if Some(target.id) != actor.id() {
                    return Err(ApiError::forbidden("cannot test another agent channel"));
                }
                Ok(())
            }
            RequestBody::RotateAgentToken(p) => {
                let target = self.target_agent(p.agent.as_ref(), actor).await?;
                if Some(target.id) != actor.id() {
                    return Err(admin_required());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// `react` (`add`) or `unreact`.
    async fn reaction(
        &self,
        ctx: &WriteCtx,
        params: rpc::ReactParams,
        add: bool,
    ) -> Result<Value, ApiError> {
        let name = known_reaction(params.name)?;
        let target = board_store::ReactionTarget {
            item: self
                .store
                .resolve_item(&params.item)
                .await
                .map_err(map_store_error)?,
            comment: params.comment,
        };
        let written = if add {
            self.store.react(ctx, target, name).await
        } else {
            self.store.unreact(ctx, target, name).await
        }
        .map_err(map_store_error)?;
        value(&rpc::ReactionsWritten {
            reactions: written.value,
            cursor: written.cursor,
            replayed: written.replayed,
        })
    }

    fn require_favorites(&self) -> Result<(), ApiError> {
        if self.store.supports_favorites() {
            Ok(())
        } else {
            Err(ApiError::store_unsupported("the favorites API"))
        }
    }

    async fn resolve_project(&self, reference: &ItemRef) -> Result<ProjectId, ApiError> {
        let item = if let Some(member) = board_store::write_scope::agent() {
            let id = self
                .store
                .resolve_item_for_member(reference, member)
                .await
                .map_err(|error| map_hosted_read_error(error, "item"))?;
            board_store::write_scope::record_item(reference.clone(), id);
            check_item_kind(id, Some(ItemKind::Project))?
        } else {
            self.item_of_kind(reference, Some(ItemKind::Project))
                .await?
        };
        match item {
            ItemId::Project(id) => Ok(id),
            ItemId::Task(_) => Err(ApiError::invalid_request("expected a project item")),
        }
    }

    fn require_milestones(&self) -> Result<(), ApiError> {
        self.store
            .supports_milestones()
            .then_some(())
            .ok_or_else(|| ApiError::store_unsupported("project milestones"))
    }

    async fn dispatch_body(
        &self,
        body: RequestBody,
        ctx: &WriteCtx,
        key_fingerprint: Option<Fingerprint>,
    ) -> Result<Value, ApiError> {
        if matches!(&body, RequestBody::ListItems(params) if params.sort == board_core::ItemSort::Waiting)
        {
            return Err(ApiError::invalid_request(
                "waiting sort requires find_items with waiting_on",
            ));
        }
        if let Some(value) = self.dispatch_inbox(&body, ctx).await? {
            return Ok(value);
        }
        let kind = match &body {
            RequestBody::CreateItem(p) => Some(p.kind),
            RequestBody::ListItems(p) => Some(p.kind),
            RequestBody::GetBoardView(p) => Some(p.kind),
            RequestBody::ListStatuses(p) => Some(p.kind),
            RequestBody::CreateStatus(p) => Some(p.kind),
            RequestBody::UpdateStatus(p) => Some(p.kind),
            RequestBody::ReorderStatuses(p) => Some(p.kind),
            RequestBody::DeleteStatus(p) => Some(p.kind),
            RequestBody::UpdateItem(p) => p.kind,
            RequestBody::MoveItem(p) => p.kind,
            RequestBody::SetOwner(p) => p.kind,
            RequestBody::SetWaiting(p) => p.kind,
            RequestBody::ClearWaiting(p) => p.kind,
            RequestBody::ReactivateWait(p) => p.kind,
            RequestBody::GetWait(p) => p.kind,
            RequestBody::AnswerWait(p) => p.kind,
            RequestBody::AddSubscribers(p) => p.kind,
            RequestBody::SetSubscriptionLevel(p) => p.kind,
            RequestBody::RemoveSubscribers(p) => p.kind,
            RequestBody::ClaimItem(p) => p.kind,
            RequestBody::ReleaseItem(p) => p.kind,
            RequestBody::HeartbeatItem(p) => p.kind,
            RequestBody::DeleteItem(p) => p.kind,
            _ => None,
        };
        if kind == Some(ItemKind::Unknown) {
            return Err(ApiError::invalid_request("kind must be task or project"));
        }
        match body {
            RequestBody::RegisterAgent(p) => {
                refuse_scrubbed_env(&p.delivery_channels)?;
                let new = NewAgent {
                    name: p.name,
                    parent: p.parent,
                    ttl_secs: p.ttl_secs,
                    kind: p.kind.unwrap_or(AgentKind::Agent),
                    display_name: p.display_name,
                    harness: p.harness,
                    harness_ref: p.harness_ref,
                    delivery_channels: p.delivery_channels,
                };
                let new = new
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let (token, digest) = issue_token();
                let written = self
                    .store
                    .register_agent(ctx, new, digest)
                    .await
                    .map_err(map_store_error)?;
                self.presence.update_agent(&written.value, Timestamp::now());
                value(&rpc::AgentRegistered {
                    agent: written.value,
                    token,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::Whoami(_) => {
                let agent = self.target_agent(None, &ctx.actor).await?;
                value(&rpc::AgentView { agent })
            }
            RequestBody::GetAgent(p) => {
                let mut agent = self
                    .store
                    .get_agent(&p.agent)
                    .await
                    .map_err(map_store_error)?;
                // One request time for the whole read.
                let now = Timestamp::now();
                // The summary comes from the channels, so it is computed
                // before a non-owner's channels are cleared.
                agent.delivery = self
                    .delivery_readable(&ctx.actor, &[agent.id])
                    .await?
                    .contains(&agent.id)
                    .then(|| DeliveryReach::for_agent(&agent, now));
                if !ctx.actor.is_local_admin() && ctx.actor.id().is_some_and(|id| id != agent.id) {
                    agent.delivery_channels.clear();
                }
                value(&rpc::AgentView { agent })
            }
            RequestBody::GetPresence(p) => {
                if p.agents.is_empty() || p.agents.len() > limits::MAX_GET_PRESENCE_AGENTS {
                    return Err(ApiError::invalid_request(format!(
                        "get_presence requires 1–{} distinct agent ids",
                        limits::MAX_GET_PRESENCE_AGENTS
                    )));
                }
                let mut distinct = HashSet::with_capacity(p.agents.len());
                if p.agents.iter().any(|agent| !distinct.insert(*agent)) {
                    return Err(ApiError::invalid_request(
                        "get_presence requires distinct agent ids",
                    ));
                }
                let now = Timestamp::now();
                let (snapshot, presence_rev) = self.presence.snapshot(&p.agents, now);
                let items = snapshot
                    .into_iter()
                    .map(|(agent, presence)| rpc::PresenceItem { agent, presence })
                    .collect();
                value(&rpc::GetPresenceResult {
                    items,
                    presence_rev,
                })
            }
            RequestBody::ListAgents(p) => {
                let presence = p.presence.map(normalize_presence_filters).transpose()?;
                let member = p.board.as_ref().and(self.hosted_read_member(&ctx.actor));
                let board = match p.board.as_ref() {
                    Some(board) => Some(self.resolve_read_board(board, member).await?),
                    None => None,
                };
                let page = page_request(p.limit, p.after)?;
                let now = Timestamp::now();
                let (connected_agents, recent_agents) = if presence.is_some() {
                    self.presence_query_parts(now)
                } else {
                    (Vec::new(), Vec::new())
                };
                let mut page = self
                    .store
                    .list_agents_filtered_scoped(
                        AgentListQuery {
                            page,
                            parent: p.parent,
                            presence,
                            board,
                            connected_agents,
                            recent_agents,
                            now,
                        },
                        member,
                    )
                    .await
                    .map_err(|error| match error {
                        StoreError::NotFound { what: "agent" } => map_store_error(error),
                        error => map_read_error(member, error, "board"),
                    })?;
                let ids: Vec<AgentId> = page.items.iter().map(|agent| agent.id).collect();
                let readable = self.delivery_readable(&ctx.actor, &ids).await?;
                for agent in &mut page.items {
                    agent.delivery = readable
                        .contains(&agent.id)
                        .then(|| DeliveryReach::for_agent(agent, now));
                    if !ctx.actor.is_local_admin()
                        && ctx.actor.id().is_some_and(|id| id != agent.id)
                    {
                        agent.delivery_channels.clear();
                    }
                }
                let items = page
                    .items
                    .into_iter()
                    .map(|agent| {
                        let presence = self.presence.get(agent.id, now).unwrap_or(Presence {
                            state: PresenceState::Inactive,
                            last_seen_at: None,
                        });
                        rpc::AgentListRow {
                            agent,
                            presence: Some(presence),
                        }
                    })
                    .collect();
                value_capped(&board_core::Page {
                    items,
                    next: page.next,
                    cursor: page.cursor,
                })
            }
            RequestBody::UpdateAgent(p) => {
                if let Some(channels) = &p.delivery_channels {
                    refuse_scrubbed_env(channels)?;
                }
                let agent = self.target_agent(p.agent.as_ref(), &ctx.actor).await?;
                let stop_delivery = p.delivery_channels.is_some();
                let patch = AgentPatch {
                    display_name: p.display_name,
                    harness: p.harness,
                    harness_ref: p.harness_ref,
                    delivery_channels: p.delivery_channels,
                    delivery_prefs: p.delivery_prefs,
                };
                let written = if stop_delivery {
                    self.update_agent_with_delivery_stop(ctx, agent.id, patch)
                        .await?
                } else {
                    self.store
                        .update_agent(ctx, agent.id, patch)
                        .await
                        .map_err(map_store_error)?
                };
                self.presence.update_agent(&written.value, Timestamp::now());
                value(&rpc::AgentWritten {
                    agent: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::RepointFleetChannel(p) => {
                // The same check and error as `check_stored_text_limits`.
                if !board_core::delivery::valid_session(&p.session) {
                    return Err(ApiError::invalid_request(
                        "invalid session: must be a valid fleet session reference",
                    ));
                }
                let agent = self.target_agent(p.agent.as_ref(), &ctx.actor).await?;
                let written = self
                    .store
                    .repoint_fleet_channel(ctx, agent.id, p.channel, p.session)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::AgentWritten {
                    agent: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::RotateAgentToken(p) => {
                let agent = self.target_agent(p.agent.as_ref(), &ctx.actor).await?;
                let (token, digest) = issue_token();
                let written = self
                    .change_credential(ctx, agent.id, CredentialChange::Rotate(digest))
                    .await?;
                value(&rpc::TokenIssued {
                    agent: written.value,
                    token,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::DisableAgent(p) => {
                let agent = self
                    .store
                    .get_agent(&p.agent)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .change_credential(ctx, agent.id, CredentialChange::Disable)
                    .await?;
                value(&rpc::AgentWritten {
                    agent: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::DaemonStatus(_) => self.daemon_status().await,
            RequestBody::Shutdown(_) => value(&ShutdownAck::default()),
            RequestBody::CreateBoard(params) => {
                let name = params
                    .name
                    .unwrap_or_else(|| params.slug.as_str().to_owned());
                let board = NewBoard {
                    slug: params.slug,
                    name,
                    description: params.description.unwrap_or_default(),
                    icon: params.icon,
                    color: params.color,
                    task_statuses: status_inputs(params.task_statuses)?,
                    project_statuses: status_inputs(params.project_statuses)?,
                    instructions: params.instructions.unwrap_or_default(),
                };
                board
                    .validate()
                    .map_err(|error| ApiError::invalid_request(error.to_string()))?;
                let written = self
                    .store
                    .create_board(ctx, board)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: created,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&BoardWritten {
                    board: created.board,
                    task_statuses: created.task_statuses,
                    project_statuses: created.project_statuses,
                    aliases: created.aliases,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::ListBoards(params) => {
                let page = page_request(params.limit, params.after)?;
                // Only an authenticated agent reaches here (the local-admin
                // transport may not list boards), so the filter is its own.
                let member = if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    Some(member)
                } else if params.member.unwrap_or(false) {
                    Some(
                        ctx.actor
                            .id()
                            .ok_or_else(|| ApiError::unauthorized("an agent token is required"))?,
                    )
                } else {
                    None
                };
                value_capped(
                    &self
                        .store
                        .list_boards(page, member)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::GetBoard(params) => {
                let snapshot = if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    self.store
                        .get_board_scoped(&params.board, member)
                        .await
                        .map_err(|error| map_hosted_read_error(error, "board"))?
                } else {
                    let board = self
                        .store
                        .resolve_board(&params.board)
                        .await
                        .map_err(map_store_error)?;
                    self.store.get_board(board).await.map_err(map_store_error)?
                };
                value(&rpc::BoardInfo {
                    board: snapshot.value.board,
                    task_statuses: snapshot.value.task_statuses,
                    project_statuses: snapshot.value.project_statuses,
                    aliases: snapshot.value.aliases,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::UpdateBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let patch = BoardPatch {
                    estimate_scale: params.estimate_scale,
                    icon: params.icon,
                    color: params.color,
                    slug: params.slug,
                    name: params.name,
                    description: params.description,
                    instructions: params.instructions,
                    move_policy: params.move_policy,
                    append_instructions: params.append_instructions,
                    if_instructions_version: params.if_instructions_version,
                    if_appearance: params.if_appearance,
                };
                let written = self
                    .store
                    .update_board(ctx, board, patch)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: board,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&BoardWritten {
                    board: board.board,
                    task_statuses: board.task_statuses,
                    project_statuses: board.project_statuses,
                    aliases: board.aliases,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::ReleaseBoardAlias(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .release_board_alias(ctx, board, params.alias)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: board,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&BoardWritten {
                    board: board.board,
                    task_statuses: board.task_statuses,
                    project_statuses: board.project_statuses,
                    aliases: board.aliases,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::DeleteBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                // Erase the board's files in the same task as the write.
                // A replay from the writer gets the board id from the delete event.
                let (store, owned) = (Arc::clone(&self.store), ctx.clone());
                let (written, erased) = self
                    .delete_with_ledger(
                        ctx,
                        "board",
                        Some(board_store::DeletedKind::Board),
                        async move { store.delete_board(&owned, board).await },
                        board_store::ErasureSource::Board(board),
                    )
                    .await?;
                let Written {
                    value: deleted,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = self.delete_answer(ctx, written, erased).await?;
                value(&Deleted {
                    deleted,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::JoinBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                board_written(
                    self.store
                        .join_board(ctx, board)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::LeaveBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .leave_board(ctx, board)
                    .await
                    .map_err(map_store_error)?;
                value(&serde_json::json!({"cursor":written.cursor,"replayed":written.replayed}))
            }
            RequestBody::AddMember(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .add_member(ctx, board, params.agent, params.role)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::BoardMemberWritten {
                    member: written.value,
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::RemoveMember(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .remove_member(ctx, board, params.agent, params.release.unwrap_or(false))
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::MutationAck {
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::WatchBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let level = params.level.unwrap_or_default();
                if level == BoardWatchLevel::Unknown {
                    return Err(ApiError::invalid_request(
                        "board watch level must be new, all or none",
                    ));
                }
                let written = self
                    .store
                    .watch_board(ctx, board, level)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::BoardWatchWritten {
                    watch: written.value,
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::UnwatchBoard(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .unwatch_board(ctx, board)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::MutationAck {
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::ListBoardWatches(params) => {
                let agent = ctx
                    .actor
                    .id()
                    .ok_or_else(|| ApiError::unauthorized("an agent token is required"))?;
                let page = page_request(params.limit, params.after)?;
                value_capped(
                    &self
                        .store
                        .list_board_watches(agent, page)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::ListMembers(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let board = self.resolve_read_board(&params.board, member).await?;
                let page = page_request(params.limit, params.after)?;
                let now = Timestamp::now();
                let (connected_agents, recent_agents) = self.presence_query_parts(now);
                // The store decides in the page read which members' `delivery`
                // the caller may read: no second filter here.
                let delivery_reader = Self::delivery_reader(&ctx.actor);
                let mut page = self
                    .store
                    .list_members_with_presence_scoped(
                        MemberListQuery {
                            board,
                            page,
                            connected_agents,
                            recent_agents,
                            now,
                            delivery_reader,
                        },
                        member,
                    )
                    .await
                    .map_err(|error| map_read_error(member, error, "board"))?;
                debug_assert!(
                    delivery_reader != DeliveryReader::Nobody
                        || page.items.iter().all(|member| member.delivery.is_none()),
                    "a member page read by nobody carries a delivery summary"
                );
                for member in &mut page.items {
                    member.agent.presence =
                        Some(self.presence.get(member.agent.id, now).unwrap_or(Presence {
                            state: PresenceState::Inactive,
                            last_seen_at: None,
                        }));
                }
                value_capped(&page)
            }
            RequestBody::SetMemberRole(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .set_member_role(ctx, board, params.agent, params.role)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::BoardMemberWritten {
                    member: written.value,
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::CreateLabel(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let group = match params.group.as_ref() {
                    Some(reference) => Some(
                        self.store
                            .resolve_label(board, reference)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    None => None,
                };
                let written = self
                    .store
                    .create_label(
                        ctx,
                        board,
                        board_core::NewLabel {
                            name: params.name,
                            color: params.color,
                            description: params.description,
                            group,
                            applies_to: params.applies_to.unwrap_or_default(),
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                label_written(written)
            }
            RequestBody::ListLabels(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let board = self.resolve_read_board(&params.board, member).await?;
                let page = page_request(params.limit, params.after)?;
                let snapshot = if let Some(member) = member {
                    self.store.list_labels_for_member(board, page, member).await
                } else {
                    self.store.list_labels(board, page).await
                }
                .map_err(|error| map_read_error(member, error, "board"))?;
                value_capped(&snapshot)
            }
            RequestBody::UpdateLabel(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let label = self
                    .store
                    .resolve_label(board, &params.label)
                    .await
                    .map_err(map_store_error)?;
                let group = match params.group {
                    Some(Some(reference)) => Some(Some(
                        self.store
                            .resolve_label(board, &reference)
                            .await
                            .map_err(map_store_error)?,
                    )),
                    Some(None) => Some(None),
                    None => None,
                };
                label_written(
                    self.store
                        .update_label(
                            ctx,
                            label,
                            board_core::LabelPatch {
                                name: params.name,
                                color: params.color,
                                description: params.description,
                                group,
                                applies_to: params.applies_to,
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::DeleteLabel(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let label = self
                    .store
                    .resolve_label(board, &params.label)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .delete_label(ctx, label)
                    .await
                    .map_err(map_store_error)?;
                value(&serde_json::json!({"cursor":written.cursor,"replayed":written.replayed}))
            }
            RequestBody::ListProjectMilestones(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let project = self.activity_project(&params.project, &ctx.actor).await?;
                let snapshot = self
                    .store
                    .list_project_milestones(project, member)
                    .await
                    .map_err(|error| map_read_error(member, error, "item"))?;
                value(&rpc::ProjectMilestonesResult {
                    milestones: snapshot.value.milestones,
                    unassigned: snapshot.value.unassigned,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::CreateProjectMilestone(params) => {
                let project = self.resolve_project(&params.project).await?;
                milestone_written(
                    self.store
                        .create_project_milestone(ctx, project, params.name)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::RenameProjectMilestone(params) => {
                let project = self.resolve_project(&params.project).await?;
                milestone_written(
                    self.store
                        .rename_project_milestone(ctx, project, params.milestone, params.name)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::ReorderProjectMilestones(params) => {
                let project = self.resolve_project(&params.project).await?;
                milestones_written(
                    self.store
                        .reorder_project_milestones(ctx, project, params.order, params.if_order)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::DeleteProjectMilestone(params) => {
                let project = self.resolve_project(&params.project).await?;
                milestone_deleted(
                    &self
                        .store
                        .delete_project_milestone(ctx, project, params.milestone, params.detach)
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::SetTaskMilestone(params) => {
                let (ItemId::Task(task), [_, if_status]) = self
                    .prepare_transition(
                        &params.task,
                        Some(ItemKind::Task),
                        [None, params.if_status.as_ref()],
                    )
                    .await?
                else {
                    return Err(ApiError::invalid_request("expected a task item"));
                };
                let project = self.resolve_project(&params.project).await?;
                let pre = Precondition {
                    if_version: params.if_version,
                    if_status,
                    if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                };
                item_written(
                    self.store
                        .set_task_milestone(ctx, task, project, params.milestone, pre)
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::SetOwner(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let owner = match params.owner.as_ref() {
                    Some(reference) => {
                        Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                    }
                    None => None,
                };
                item_written(
                    self.store
                        .set_owner(
                            ctx,
                            item,
                            SetOwner {
                                owner,
                                steal: params.steal,
                                message: params.message,
                            },
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::SetWaiting(params) => {
                if params.replace_wait.is_some() {
                    return Err(ApiError::invalid_request("replace_wait is not supported"));
                }
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let agent = self.target_agent(Some(&params.agent), &ctx.actor).await?.id;
                wait_written(
                    self.store
                        .ask(
                            ctx,
                            item,
                            SetWaiting {
                                agent,
                                question: params.question,
                                questions: params.questions,
                            },
                            params.replace,
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(|error| map_wait_error(error, item, ctx.actor.id()))?,
                )
            }
            RequestBody::ClearWaiting(params) => {
                if params.agent.is_some()
                    || params.asker.is_some()
                    || (params.force && params.wait.is_none())
                    || params.reason.is_some()
                {
                    return Err(ApiError::invalid_request(
                        "clear_waiting requires wait for force and does not support agent, asker or reason",
                    ));
                }
                let item = self.item_of_kind(&params.item, params.kind).await?;
                item_written(
                    self.store
                        .clear_waiting_with_options(
                            ctx,
                            item,
                            board_store::ClearWaiting {
                                wait: params.wait,
                                force: params.force,
                                ..Default::default()
                            },
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(|error| map_wait_error(error, item, ctx.actor.id()))?,
                    false,
                )
            }
            RequestBody::ReactivateWait(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                item_written(
                    self.store
                        .reactivate_wait(
                            ctx,
                            item,
                            params.wait,
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::GetWait(params) => {
                if params.agent.is_some() || params.asker.is_some() {
                    return Err(ApiError::invalid_request(
                        "get_wait does not support agent or asker",
                    ));
                }
                let filter = board_store::WaitFilter {
                    wait: params.wait,
                    ..Default::default()
                };
                let member = self.hosted_read_member(&ctx.actor);
                let read = if let Some(member) = member {
                    self.store
                        .get_wait_filtered_for_member(&params.item, params.kind, filter, member)
                        .await
                } else {
                    let item = self.item_of_kind(&params.item, params.kind).await?;
                    self.store.get_wait_filtered(item, filter).await
                }
                .map_err(|error| map_read_error(member, error, "item"))?;
                value_capped(&read)
            }
            RequestBody::AnswerWait(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let written = self
                    .store
                    .answer_wait(
                        ctx,
                        item,
                        board_core::AnswerWait {
                            wait: params.wait,
                            answers: params.answers,
                        },
                        Precondition {
                            if_version: params.if_version,
                            if_status: None,
                            if_owner: None,
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::AnswerWaitWritten {
                    item: written.value.item,
                    comment: written.value.comment,
                    comment_count: written.value.comment_count,
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::AddSubscribers(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let agents = self.subscriber_refs(&params.agents).await?;
                if params.level == Some(board_core::SubscriptionLevel::Unknown) {
                    return Err(ApiError::invalid_request(
                        "level must be all, status or none",
                    ));
                }
                item_written(
                    self.store
                        .add_subscribers(
                            ctx,
                            item,
                            agents,
                            params.level,
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::SetSubscriptionLevel(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let agent = match params.agent.as_ref() {
                    Some(reference) => self.target_agent(Some(reference), &ctx.actor).await?.id,
                    None => ctx
                        .actor
                        .id()
                        .ok_or_else(|| ApiError::unauthorized("agent identity is required"))?,
                };
                let input = SetSubscriptionLevel {
                    agent,
                    level: params.level,
                }
                .validate()
                .map_err(|error| ApiError::invalid_request(error.to_string()))?;
                item_written(
                    self.store
                        .set_subscription_level(
                            ctx,
                            item,
                            input.agent,
                            input.level,
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::RemoveSubscribers(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let agents = self.subscriber_refs(&params.agents).await?;
                item_written(
                    self.store
                        .remove_subscribers(
                            ctx,
                            item,
                            agents,
                            Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                    false,
                )
            }
            RequestBody::ListStatuses(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let board = self.resolve_read_board(&params.board, member).await?;
                let snapshot = if let Some(member) = member {
                    self.store
                        .list_statuses_for_member(board, params.kind, member)
                        .await
                } else {
                    self.store.list_statuses(board, params.kind).await
                }
                .map_err(|error| map_read_error(member, error, "board"))?;
                value(&StatusList {
                    statuses: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::CreateStatus(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let after = match params.after.as_ref() {
                    Some(status) => Some(
                        self.store
                            .resolve_status(board, params.kind, status)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    None => None,
                };
                let written = self
                    .store
                    .create_status(
                        ctx,
                        board,
                        params.kind,
                        NewStatus {
                            name: params.name,
                            category: known_category(params.category)?,
                            color: params.color,
                        },
                        after,
                    )
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: status,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&StatusWritten {
                    status,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::UpdateStatus(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let status = self
                    .store
                    .resolve_status(board, params.kind, &params.status)
                    .await
                    .map_err(map_store_error)?;
                let patch = StatusPatch {
                    name: params.name,
                    category: params.category.map(known_category).transpose()?,
                    color: params.color,
                };
                let written = self
                    .store
                    .update_status(ctx, status, patch)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: status,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&StatusWritten {
                    status,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::ReorderStatuses(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let mut statuses = Vec::with_capacity(params.order.len());
                for status in &params.order {
                    statuses.push(
                        self.store
                            .resolve_status(board, params.kind, status)
                            .await
                            .map_err(map_store_error)?,
                    );
                }
                let written = self
                    .store
                    .reorder_statuses(ctx, board, params.kind, statuses)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: statuses,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&StatusesWritten {
                    statuses,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::DeleteStatus(params) => {
                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let status = self
                    .store
                    .resolve_status(board, params.kind, &params.status)
                    .await
                    .map_err(map_store_error)?;
                let move_to = match params.move_to.as_ref() {
                    Some(status) => Some(
                        self.store
                            .resolve_status(board, params.kind, status)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    None => None,
                };
                let written = self
                    .store
                    .delete_status(ctx, status, move_to)
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: moved,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&StatusDeleted {
                    moved,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::CreateItem(params) => {
                if params.kind == ItemKind::Project
                    && (params.project.is_some()
                        || params.parent.is_some()
                        || !params.pull_requests.is_empty()
                        || !params.dependencies.is_empty())
                {
                    return Err(ApiError::invalid_request(
                        "project, parent, pull_requests and dependencies are task-only parameters",
                    ));
                }

                let board = self
                    .store
                    .resolve_board(&params.board)
                    .await
                    .map_err(map_store_error)?;
                let retry = params.key.clone().zip(key_fingerprint.clone());
                let result: Result<Value, ApiError> = async {
                    let existing = if let Some(key) = params.key.as_ref() {
                        let reference = ItemRef::Key(BoardRef::Id(board), key.clone());
                        match self.store.resolve_item(&reference).await {
                            Ok(item) => Some(item),
                            Err(StoreError::NotFound { .. }) => None,
                            Err(error) => return Err(map_store_error(error)),
                        }
                    } else {
                        None
                    };
                    let (status, position, parent, dependencies) = if let Some(item) = existing {
                        // The store checks key/fingerprint before these refs. An
                        // existing item is also a safe insertion anchor: if its key
                        // vanishes before the transaction, the missing anchor
                        // refuses an accidental create with unresolved defaults.
                        (None, Position::Before(item), None, Vec::new())
                    } else {
                        let status = match params.status.as_ref() {
                            Some(status) => Some(
                                self.store
                                    .resolve_status(board, params.kind, status)
                                    .await
                                    .map_err(map_store_error)?,
                            ),
                            None => None,
                        };
                        let position = self.position(params.position).await?;
                        let parent = match params.parent.as_ref() {
                            Some(item) => Some(self.task_ref(item).await?),
                            None => None,
                        };
                        let mut dependencies = Vec::with_capacity(params.dependencies.len());
                        for dependency in &params.dependencies {
                            dependencies.push(self.task_ref(dependency).await?);
                        }
                        (status, position, parent, dependencies)
                    };
                    let item = NewItem {
                        appearance: params.appearance,
                        estimate: params.estimate,
                        due: params.due,
                        creator_level: params.creator_level,
                        pull_requests: params
                            .pull_requests
                            .iter()
                            .map(|raw| board_core::PullRequestRef::parse(raw))
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                        board,
                        title: params.title,
                        description: params.description.unwrap_or_else(Description::empty),
                        status,
                        position,
                        owner: match params.owner.as_ref() {
                            Some(reference) => {
                                Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                            }
                            None => None,
                        },
                        subscribers: self.subscriber_refs(&params.subscribers).await?,
                        kind: params.kind,
                        project: if existing.is_some() {
                            None
                        } else {
                            match params.project.as_ref() {
                                Some(reference) => Some(self.project_ref(reference).await?),
                                None => None,
                            }
                        },
                        create_missing: params.create_missing,
                        priority: known_priority(params.priority.unwrap_or_default())?,
                        labels: params.labels,
                        links: known_links(params.links)?,
                        fields: params.fields,
                        parent,
                        dependencies,
                        key: params.key,
                    }
                    .validate()
                    .map_err(|error| ApiError::invalid_request(error.to_string()))?;
                    let written = self
                        .store
                        .create_item(ctx, item, key_fingerprint)
                        .await
                        .map_err(map_store_error)?;
                    let Written {
                        value: created,
                        cursor,
                        inbox_cursor,
                        replayed,
                        ..
                    } = written;
                    value(&ItemWritten {
                        item: created.item,
                        created: created.created,
                        cursor,
                        inbox_cursor,
                        replayed,
                        mentions: created.mentions,
                        replaced_wait: None,
                        cleared_relation: None,
                    })
                }
                .await;
                // A retry that missed its key can fail because the original
                // committed and then a reference changed: it is gone
                // (`not_found`) or names an item of the other kind
                // (`invalid_request`). The key's recorded item answers either.
                match result {
                    Err(error)
                        if matches!(
                            error.code,
                            board_protocol::ErrorCode::NotFound
                                | board_protocol::ErrorCode::InvalidRequest
                        ) =>
                    {
                        if let Some((key, fingerprint)) = retry {
                            match self
                                .store
                                .replay_item_key(ctx, board, key, fingerprint)
                                .await
                            {
                                Ok(written) => value(&ItemWritten {
                                    item: written.value.item,
                                    created: written.value.created,
                                    cursor: written.cursor,
                                    inbox_cursor: written.inbox_cursor,
                                    replayed: written.replayed,
                                    mentions: written.value.mentions,
                                    replaced_wait: None,
                                    cleared_relation: None,
                                }),
                                Err(
                                    denied @ StoreError::NotFound {
                                        what: "item" | "board",
                                    },
                                ) if self.hosted_read_member(&ctx.actor).is_some() => {
                                    Err(map_store_error(denied))
                                }
                                Err(StoreError::NotFound { .. }) => Err(error),
                                Err(other) => Err(map_store_error(other)),
                            }
                        } else {
                            Err(error)
                        }
                    }
                    result => result,
                }
            }
            RequestBody::GetItem(params) => {
                let snapshot = if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    self.store
                        .get_item_for_member(&params.item, member)
                        .await
                        .map_err(|error| map_hosted_read_error(error, "item"))?
                } else {
                    let item = self
                        .store
                        .resolve_item(&params.item)
                        .await
                        .map_err(map_store_error)?;
                    self.store.get_item(item).await.map_err(map_store_error)?
                };
                value(&ItemInfo {
                    item: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            // A read with `get_item`'s access rule: it writes no event,
            // enforces hosted board membership when scoped, and the transport
            // re-checks the credential before it answers.
            RequestBody::ResolveItems(params) => {
                if !self.store.supports_resolve_items() {
                    return Err(ApiError::store_unsupported("item reference resolution"));
                }
                if params.refs.is_empty() || params.refs.len() > limits::MAX_RESOLVE_REFS {
                    return Err(ApiError::invalid_request(format!(
                        "resolve_items takes 1 to {} references",
                        limits::MAX_RESOLVE_REFS
                    )));
                }
                let member = self.hosted_read_member(&ctx.actor);
                let snapshot = self
                    .store
                    .resolve_items(&params.refs, member)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::ResolveItemsResult {
                    items: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::GetBoardOrder(_) => value_capped(
                &self
                    .store
                    .get_board_order(&ctx.actor)
                    .await
                    .map_err(map_store_error)?,
            ),
            RequestBody::SetBoardOrder(params) => {
                let saved = self
                    .store
                    .set_board_order(ctx, params.ids, params.if_revision)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::BoardOrderSaved {
                    revision: saved.value,
                })
            }
            RequestBody::Favorite(params) => favorite_ack(
                &self
                    .store
                    .favorite(ctx, params.item)
                    .await
                    .map_err(map_store_error)?,
            ),
            RequestBody::Unfavorite(params) => favorite_ack(
                &self
                    .store
                    .unfavorite(ctx, params.item)
                    .await
                    .map_err(map_store_error)?,
            ),
            RequestBody::ListFavorites(params) => {
                let page = if params.limit.is_some() || params.after.is_some() {
                    Some(PageRequest {
                        limit: params.limit.unwrap_or(50),
                        after: params.after,
                    })
                } else {
                    None
                };
                let members_only = self.hosted_read_member(&ctx.actor).is_some();
                let favorites = self
                    .store
                    .list_favorites(&ctx.actor, members_only, params.item, page)
                    .await
                    .map_err(map_store_error)?;
                value_capped(&rpc::ListFavoritesResult {
                    items: favorites.items,
                    next: favorites.next,
                    inbox_cursor: favorites.inbox_cursor,
                })
            }
            RequestBody::ListItems(params) => {
                if params.kind == ItemKind::Project
                    && (params.project.is_some()
                        || params.parent.is_some()
                        || params.blocked.is_some())
                {
                    return Err(ApiError::invalid_request(
                        "project, parent and blocked are task-only filters",
                    ));
                }
                if params.unowned && params.owner.is_some() {
                    return Err(ApiError::invalid_request(
                        "owner and unowned cannot be used together",
                    ));
                }
                let member = self.hosted_read_member(&ctx.actor);
                let board = self.resolve_read_board(&params.board, member).await?;
                let status = match (params.status.as_ref(), member) {
                    (Some(status), None) => Some(
                        self.store
                            .resolve_status(board, params.kind, status)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    _ => None,
                };
                let parent = match (params.parent.as_ref(), member) {
                    (Some(item), None) => Some(self.task_ref(item).await?),
                    _ => None,
                };
                let active_before = stale_cutoff(ctx.now, params.stale_for_secs)?;
                let query = ItemQuery {
                    pull_request: params
                        .pull_request
                        .as_deref()
                        .map(board_core::PullRequestRef::parse)
                        .transpose()
                        .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    repo: params
                        .repo
                        .as_deref()
                        .map(board_core::RepoRef::parse)
                        .transpose()
                        .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    board,
                    kind: params.kind,
                    project: match (params.project.as_ref(), member) {
                        (Some(reference), None) => Some(self.project_ref(reference).await?),
                        _ => None,
                    },
                    subscriber: match params.subscriber.as_ref() {
                        Some(reference) => {
                            Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                        }
                        None => None,
                    },
                    status,
                    blocked: params.blocked,
                    owner: if params.unowned {
                        OwnerFilter::Unowned
                    } else if let Some(owner) = params.owner {
                        OwnerFilter::Is(self.target_agent(Some(&owner), &ctx.actor).await?.id)
                    } else {
                        OwnerFilter::Any
                    },
                    label: params.label,
                    parent,
                    fields: params.field,
                    active_before,
                    owner_state: params.owner_state,
                    sort: params.sort,
                };
                let page = page_request(params.limit, params.after)?;
                let page = if let Some(member) = member {
                    let references = board_store::ItemListRefs {
                        status: params.status,
                        parent: params.parent,
                        project: params.project,
                    };
                    self.store
                        .list_items_for_member(query, references, page, member)
                        .await
                } else {
                    self.store.list_items(query, page).await
                }
                .map_err(|error| match error {
                    StoreError::NotFound { .. } => map_store_error(error),
                    error => map_read_error(member, error, "board"),
                })?;
                value_capped(&page)
            }
            RequestBody::FindItems(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let active_before = stale_cutoff(ctx.now, params.stale_for_secs)?;
                let selector = match (params.pull_request.as_deref(), params.repo.as_deref()) {
                    (Some(raw), None) => Some(board_store::FindItemsSelector::PullRequest(
                        board_core::PullRequestRef::parse(raw)
                            .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    )),
                    (None, Some(raw)) => Some(board_store::FindItemsSelector::Repo(
                        board_core::RepoRef::parse(raw)
                            .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    )),
                    (None, None) => None,
                    _ => {
                        return Err(ApiError::invalid_request(
                            "find_items takes at most one of pull_request and repo",
                        ));
                    }
                };
                let search = board_store::ItemSearch {
                    fields: params.field,
                    link: params.link,
                    owner: match params.owner.as_ref() {
                        Some(reference) => {
                            Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                        }
                        None => None,
                    },
                    subscriber: match params.subscriber.as_ref() {
                        Some(reference) => {
                            Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                        }
                        None => None,
                    },
                    waiting_on: match params.waiting_on.as_ref() {
                        Some(reference) => {
                            Some(self.target_agent(Some(reference), &ctx.actor).await?.id)
                        }
                        None => None,
                    },
                    category: params.category,
                    title: params
                        .title
                        .as_deref()
                        .map(board_core::TitleQuery::parse)
                        .transpose()
                        .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    mentioned: match params.mentioned.as_ref() {
                        Some(reference) => Some(
                            self.store
                                .get_agent(reference)
                                .await
                                .map_err(map_store_error)?
                                .id,
                        ),
                        None => None,
                    },
                };
                let query = board_store::FindItemsQuery {
                    selector,
                    active_before,
                    owner_state: params.owner_state,
                    search,
                    sort: params.sort,
                    kind: params.kind,
                    prefer_board: match params.prefer_board.as_ref() {
                        Some(reference) => Some(self.resolve_read_board(reference, member).await?),
                        None => None,
                    },
                };
                let page = page_request(params.limit, params.after)?;
                let result = if let Some(member) = member {
                    self.store.find_items_for_member(query, page, member).await
                } else {
                    self.store.find_items(query, page).await
                }
                .map_err(|error| map_read_error(member, error, "board"))?;
                value_capped(&result)
            }
            RequestBody::MentionsOf(params) => {
                let agent = match params.agent.as_ref() {
                    Some(reference) => {
                        self.store
                            .get_agent(reference)
                            .await
                            .map_err(map_store_error)?
                            .id
                    }
                    None => ctx.actor.id().ok_or_else(|| {
                        ApiError::invalid_request("agent is required for local administration")
                    })?,
                };
                let page = page_request(params.limit, params.after)?;
                let mentions = if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    self.store.mentions_of_for_member(agent, page, member).await
                } else {
                    self.store.mentions_of(agent, page).await
                }
                .map_err(map_store_error)?;
                value_capped(&mentions)
            }
            RequestBody::GetUnifiedColumn(params) => {
                if params.boards.len() > limits::MAX_UNIFIED_BOARDS {
                    return Err(ApiError::invalid_request(format!(
                        "boards: at most {}",
                        limits::MAX_UNIFIED_BOARDS
                    )));
                }
                let limit = params.limit.unwrap_or(limits::DEFAULT_BOARD_PER_STATUS);
                if !(1..=limits::MAX_BOARD_PER_STATUS).contains(&limit) {
                    return Err(ApiError::invalid_request(format!(
                        "limit must be between 1 and {}",
                        limits::MAX_BOARD_PER_STATUS
                    )));
                }
                let shape = QueryShape {
                    method: "get_unified_column",
                    order: Some(board_core::filter::QueryOrder::Unified),
                    group_by: None,
                    sub_group_by: None,
                    group_page: false,
                    boards: params.boards.len(),
                    // An empty list means every board.
                    all_boards: params.boards.is_empty(),
                    filter: String::new(),
                };
                let page = PageRequest {
                    limit,
                    after: params.after,
                };
                if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    let explicit_boards = !params.boards.is_empty();
                    let category = params.category;
                    board_store::UnifiedColumnQuery {
                        category,
                        boards: Vec::new(),
                    }
                    .validate(&page)
                    .map_err(map_store_error)?;
                    let scope = board_store::CatalogQuery {
                        boards: explicit_boards.then_some(params.boards),
                        member: Some(member),
                        statuses: false,
                        labels: false,
                        item_names: std::collections::BTreeSet::new(),
                    };
                    let resolve: board_store::ScopeResolver = Box::new(move |catalog| {
                        let query = board_store::UnifiedColumnQuery {
                            category,
                            boards: if explicit_boards {
                                catalog.boards.into_iter().map(|board| board.id).collect()
                            } else {
                                Vec::new()
                            },
                        };
                        Ok(board_store::FilterQuery::unified_column(&query))
                    });
                    return value_capped(
                        &self
                            .store
                            .query_items_in_scope(scope, resolve, page)
                            .await
                            .map_err(|error| {
                                shape.log_scoped_stop(&error);
                                map_scoped_read_error(Some(member), error)
                            })?,
                    );
                }
                let mut boards = Vec::with_capacity(params.boards.len());
                for reference in &params.boards {
                    boards.push(
                        self.store
                            .resolve_board(reference)
                            .await
                            .map_err(map_store_error)?,
                    );
                }
                let query = board_store::UnifiedColumnQuery {
                    category: params.category,
                    boards,
                };
                value_capped(
                    &self
                        .store
                        .unified_column(query, page)
                        .await
                        .map_err(|error| {
                            shape.log_stop(&error);
                            map_store_error(error)
                        })?,
                )
            }
            // Boxed: the parse's future stays out of the dispatch future's size.
            RequestBody::ParseFilter(params) => Box::pin(self.parse_filter(ctx, params)).await,
            // Boxed: the query's future stays out of the dispatch future's size.
            RequestBody::QueryItems(params) => Box::pin(self.query_items(ctx, params)).await,
            RequestBody::FacetCounts(params) => Box::pin(self.facet_counts(ctx, params)).await,
            RequestBody::Stats(params) => Box::pin(self.stats(ctx, params)).await,
            RequestBody::GetBoardView(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let board = self.resolve_read_board(&params.board, member).await?;
                let per_status = params
                    .per_status
                    .unwrap_or(limits::DEFAULT_BOARD_PER_STATUS);
                if !(1..=limits::MAX_BOARD_PER_STATUS).contains(&per_status) {
                    return Err(ApiError::invalid_request(format!(
                        "per_status must be between 1 and {}",
                        limits::MAX_BOARD_PER_STATUS
                    )));
                }
                let snapshot = if let Some(member) = member {
                    self.store
                        .get_board_view_for_member(board, params.kind, per_status, member)
                        .await
                } else {
                    self.store
                        .get_board_view(board, params.kind, per_status, ctx.actor.id())
                        .await
                }
                .map_err(|error| map_read_error(member, error, "board"))?;
                value_capped(&BoardView {
                    board: snapshot.board,
                    labels: snapshot.labels,
                    columns: snapshot
                        .columns
                        .into_iter()
                        .map(|column| BoardColumn {
                            status: column.status,
                            items: column.items,
                            total: column.total,
                            next: column.next,
                        })
                        .collect(),
                    cursor: snapshot.cursor,
                    viewer_role: snapshot.viewer_role,
                })
            }
            RequestBody::UpdateItem(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                if item.kind() == ItemKind::Project
                    && (params.project.is_some()
                        || params.parent.is_some()
                        || !params.add_pull_requests.is_empty()
                        || !params.remove_pull_requests.is_empty()
                        || !params.add_dependencies.is_empty()
                        || !params.remove_dependencies.is_empty())
                {
                    return Err(ApiError::invalid_request(
                        "project, parent, pull_requests and dependencies are task-only parameters",
                    ));
                }
                let parent = match params.parent {
                    Some(Some(parent)) => Some(Some(self.task_ref(&parent).await?)),
                    Some(None) => Some(None),
                    None => None,
                };
                let mut add_dependencies = Vec::with_capacity(params.add_dependencies.len());
                for dependency in &params.add_dependencies {
                    add_dependencies.push(self.task_ref(dependency).await?);
                }
                let mut remove_dependencies = Vec::with_capacity(params.remove_dependencies.len());
                for dependency in &params.remove_dependencies {
                    remove_dependencies.push(self.task_ref(dependency).await?);
                }
                let patch = ItemPatch {
                    appearance: params.appearance,
                    estimate: params.estimate,
                    due: params.due,
                    title: params.title,
                    description: params.description,
                    priority: params.priority.map(known_priority).transpose()?,
                    add_pull_requests: params
                        .add_pull_requests
                        .iter()
                        .map(|raw| board_core::PullRequestRef::parse(raw))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    remove_pull_requests: params
                        .remove_pull_requests
                        .iter()
                        .map(|raw| board_core::PullRequestRef::parse(raw))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| ApiError::invalid_request(error.to_string()))?,
                    add_dependencies,
                    remove_dependencies,
                    add_labels: params.add_labels,
                    remove_labels: params.remove_labels,
                    add_links: known_links(params.add_links)?,
                    remove_links: known_links(params.remove_links)?,
                    set_fields: params.set_fields,
                    unset_fields: params.unset_fields,
                    parent,
                    project: match params.project {
                        Some(Some(reference)) => Some(Some(self.project_ref(&reference).await?)),
                        Some(None) => Some(None),
                        None => None,
                    },
                    create_missing: params.create_missing,
                };
                let written = self
                    .store
                    .update_item(
                        ctx,
                        item,
                        patch,
                        Precondition {
                            if_version: params.if_version,
                            if_status: None,
                            if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                item_updated_written(written)
            }
            RequestBody::MoveItem(params) => {
                let (item, [status, if_status]) = self
                    .prepare_transition(
                        &params.item,
                        params.kind,
                        [Some(&params.to.status), params.if_status.as_ref()],
                    )
                    .await?;
                let status = status.ok_or_else(|| ApiError::internal("move status is missing"))?;
                let position = self.position(params.to.position).await?;
                let written = self
                    .store
                    .move_item(
                        ctx,
                        item,
                        MoveTo { status, position },
                        params.message,
                        Precondition {
                            if_version: params.if_version,
                            if_status,
                            if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                item_transition_written(written)
            }
            RequestBody::MoveItemBoard(params) => {
                let item = self
                    .store
                    .resolve_item(&params.item)
                    .await
                    .map_err(map_store_error)?;
                let to_board = self
                    .store
                    .resolve_board(&params.to_board)
                    .await
                    .map_err(map_store_error)?;
                let project = match params.project.as_ref() {
                    Some(reference) => Some(self.project_ref(reference).await?),
                    None => None,
                };
                let attachment_quota_bytes = self
                    .attachments
                    .as_ref()
                    .map_or(u64::MAX, |attachments| attachments.limits().quota_bytes);
                let written = self
                    .store
                    .move_item_board(
                        ctx,
                        item,
                        to_board,
                        params.status,
                        project,
                        params.message,
                        Precondition {
                            if_version: params.if_version,
                            if_status: None,
                            if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                        },
                        attachment_quota_bytes,
                    )
                    .await
                    .map_err(map_store_error)?;
                item_board_written(written)
            }
            RequestBody::MarkDuplicate(params) => {
                let canonical = self
                    .store
                    .resolve_item(&params.of)
                    .await
                    .map_err(map_store_error)?;
                let (item, [_, if_status]) = self
                    .prepare_transition(&params.item, None, [None, params.if_status.as_ref()])
                    .await?;
                let written = self
                    .store
                    .mark_duplicate(
                        ctx,
                        item,
                        canonical,
                        MarkDuplicate {
                            repoint_deps: params.repoint_deps,
                            message: params.message,
                            precondition: Precondition {
                                if_version: params.if_version,
                                if_status,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                value(&DuplicateWritten {
                    item: written.value.item,
                    canonical: written.value.canonical,
                    repointed: written.value.repointed,
                    not_repointed: written.value.not_repointed,
                    subscribed: written.value.subscribed,
                    not_subscribed: written.value.not_subscribed,
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::RelateItems(params) => {
                let a = self
                    .store
                    .resolve_item(&params.a)
                    .await
                    .map_err(map_store_error)?;
                let b = self
                    .store
                    .resolve_item(&params.b)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .relate_items(ctx, a, b)
                    .await
                    .map_err(map_store_error)?;
                value(&RelationWritten {
                    relation: Some(written.value),
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::UnrelateItems(params) => {
                let a = self
                    .store
                    .resolve_item(&params.a)
                    .await
                    .map_err(map_store_error)?;
                let b = self
                    .store
                    .resolve_item(&params.b)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .unrelate_items(ctx, a, b)
                    .await
                    .map_err(map_store_error)?;
                value(&RelationWritten {
                    relation: written.value,
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::ClaimItem(params) => {
                let (item, [to_status, if_status]) = self
                    .prepare_transition(
                        &params.item,
                        params.kind,
                        [params.to_status.as_ref(), params.if_status.as_ref()],
                    )
                    .await?;
                let owner = self
                    .target_agent(params.owner.as_ref(), &ctx.actor)
                    .await?
                    .id;
                let claim = ClaimItem {
                    owner,
                    to_status,
                    message: params.message,
                    steal: params.steal,
                    reopen: params.reopen,
                };
                let written = self
                    .store
                    .claim_item(
                        ctx,
                        item,
                        claim,
                        Precondition {
                            if_version: params.if_version,
                            if_status,
                            if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                item_transition_written(written)
            }
            RequestBody::ClaimNextTask(params) => self.claim_next(ctx, params, false).await,
            RequestBody::ClaimNextOwnedTask(params) => {
                self.claim_next(ctx, params.into(), true).await
            }
            RequestBody::ReleaseItem(params) => {
                let (item, [to_status, if_status]) = self
                    .prepare_transition(
                        &params.item,
                        params.kind,
                        [params.to_status.as_ref(), params.if_status.as_ref()],
                    )
                    .await?;
                item_transition_written(
                    self.store
                        .release_item(
                            ctx,
                            item,
                            ReleaseItem {
                                to_status,
                                message: params.message,
                                steal: params.steal,
                            },
                            Precondition {
                                if_version: params.if_version,
                                if_status,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                        )
                        .await
                        .map_err(map_store_error)?,
                )
            }
            RequestBody::HeartbeatItem(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let written = self
                    .store
                    .heartbeat_item(ctx, item)
                    .await
                    .map_err(map_store_error)?;
                item_written(written, false)
            }
            RequestBody::DeleteItem(params) => {
                let item = self.item_of_kind(&params.item, params.kind).await?;
                let precondition = Precondition {
                    if_version: params.if_version,
                    if_status: None,
                    if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                };
                let (cascade, detach) = (params.cascade, params.detach);
                // Erase files of the deleted items in the same task as the write.
                // A replay from the writer gets the item id from the delete event.
                let (store, owned) = (Arc::clone(&self.store), ctx.clone());
                let (written, erased) = self
                    .delete_with_ledger(
                        ctx,
                        "item",
                        Some(board_store::DeletedKind::Item),
                        async move {
                            store
                                .delete_item(&owned, item, cascade, detach, precondition)
                                .await
                        },
                        board_store::ErasureSource::Item(item),
                    )
                    .await?;
                let Written {
                    value: deleted,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = self.delete_answer(ctx, written, erased).await?;
                value(&Deleted {
                    deleted,
                    cursor,
                    inbox_cursor,
                    replayed,
                })
            }
            RequestBody::ItemHistory(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let item = self.resolve_event_item(&params.item, &ctx.actor).await?;
                let page = page_request(params.limit, params.after)?;
                let events = if let Some(member) = member {
                    self.store
                        .item_history_for_member(
                            item,
                            params.since,
                            page,
                            params.newest_first,
                            member,
                        )
                        .await
                        .map_err(|error| map_hosted_read_error(error, "item"))?
                } else if params.newest_first {
                    self.store
                        .item_history_newest_first(item, params.since, page)
                        .await
                        .map_err(map_store_error)?
                } else {
                    match params.since {
                        Some(since) => self
                            .store
                            .item_history_since(item, Some(since), page)
                            .await
                            .map_err(map_store_error)?,
                        None => self
                            .store
                            .item_history(item, page)
                            .await
                            .map_err(map_store_error)?,
                    }
                };
                self.event_page(events, member.is_some())
            }
            RequestBody::Activity(mut params) => {
                self.check_activity_filters(&params)?;
                let member = self.hosted_read_member(&ctx.actor);
                board_core::ActivityFilters::validate_counts(
                    params.boards.as_ref().map(Vec::len),
                    params.projects.as_ref().map(Vec::len),
                )
                .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let page = page_request(params.limit, params.after.take())?;
                let scope = match (
                    params.all_boards.unwrap_or(false),
                    &params.board,
                    &params.project,
                    &params.item,
                ) {
                    (true, None, None, None) => ActivityScope::AllBoards,
                    (false, Some(board), None, None) => {
                        ActivityScope::Board(self.resolve_read_board(board, member).await?)
                    }
                    (false, None, Some(project), None) => {
                        ActivityScope::Project(self.activity_project(project, &ctx.actor).await?)
                    }
                    (false, None, None, Some(item)) => {
                        ActivityScope::Item(self.resolve_event_item(item, &ctx.actor).await?)
                    }
                    _ => {
                        return Err(ApiError::invalid_request(
                            "exactly one of all_boards, \
                             board, project or item is required",
                        ));
                    }
                };
                let kinds = params.kinds.take().unwrap_or_default();
                let events = if let Some(member) = member {
                    let source = params
                        .source
                        .as_deref()
                        .map(|s| activity_source(s, ctx.actor.id()))
                        .transpose()?;
                    let request = HostedActivityRequest {
                        member,
                        scope,
                        kinds,
                        since: params.since,
                        source,
                        filter_boards: params.boards,
                        filter_projects: params.projects,
                        viewer: ctx.actor.id(),
                    };
                    self.store.activity_hosted(request, page).await
                } else {
                    let filters = self.activity_filters(&params, &ctx.actor).await?;
                    let query = ActivityQuery {
                        scope,
                        kinds,
                        since: params.since,
                        filters,
                    };
                    self.store.activity(query, page).await
                }
                .map_err(map_store_error)?;
                self.event_page(events, member.is_some())
            }
            RequestBody::GetDescriptionRevision(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let revision = if let Some(member) = member {
                    self.store
                        .get_description_revision_for_member(&params.item, params.revision, member)
                        .await
                } else {
                    let item = self
                        .store
                        .resolve_item(&params.item)
                        .await
                        .map_err(map_store_error)?;
                    self.store
                        .get_description_revision(item, params.revision)
                        .await
                }
                .map_err(|error| match error {
                    StoreError::NotFound {
                        what: "description revision",
                    } => map_store_error(error),
                    error => map_read_error(member, error, "item"),
                })?;
                value(&revision.value)
            }
            RequestBody::PurgeDescriptionRevisions(params) => {
                let item = self
                    .store
                    .resolve_item(&params.item)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .purge_description_revisions(ctx, item)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::MutationAck {
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::AddComment(params) => {
                let item = self
                    .store
                    .resolve_item(&params.item)
                    .await
                    .map_err(map_store_error)?;
                let written = self
                    .store
                    .add_comment_with_options(
                        ctx,
                        item,
                        params.body,
                        board_store::CommentOptions {
                            kind: known_comment_kind(params.kind.unwrap_or(CommentKind::Comment))?,
                            reply_to: params.reply_to,
                            precondition: Precondition {
                                if_version: params.if_version,
                                if_status: None,
                                if_owner: params.if_owner.map(|owner| owner.map(|owner| owner.id)),
                            },
                            mentions_members_only: params.mentions_members_only,
                            clear_wait: params.clear_wait,
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                let Written {
                    value: comment,
                    cursor,
                    inbox_cursor,
                    replayed,
                    ..
                } = written;
                value(&CommentWritten {
                    comment: comment.comment,
                    comment_count: comment.comment_count,
                    cursor,
                    inbox_cursor,
                    replayed,
                    mentions: comment.mentions,
                })
            }
            RequestBody::ListComments(params) => {
                let comments = if let Some(member) = self.hosted_read_member(&ctx.actor) {
                    let page = page_request(params.limit, params.after)?;
                    self.store
                        .list_comments_for_member(&params.item, page, params.newest_first, member)
                        .await
                        .map_err(|error| map_hosted_read_error(error, "item"))?
                } else {
                    let item = self
                        .store
                        .resolve_item(&params.item)
                        .await
                        .map_err(map_store_error)?;
                    let page = page_request(params.limit, params.after)?;
                    if params.newest_first {
                        self.store.list_comments_newest_first(item, page).await
                    } else {
                        self.store.list_comments(item, page).await
                    }
                    .map_err(map_store_error)?
                };
                value_capped(&comments)
            }
            RequestBody::GetComment(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let comment = if let Some(member) = member {
                    self.store
                        .get_comment_for_member(params.comment, member)
                        .await
                } else {
                    self.store.get_comment(params.comment).await
                }
                .map_err(|error| map_read_error(member, error, "comment"))?;
                value(&comment)
            }
            RequestBody::ListThread(params) => {
                let page = page_request(params.limit, params.after)?;
                let member = self.hosted_read_member(&ctx.actor);
                let read = match member {
                    Some(member) => {
                        self.store
                            .list_thread_for_member(params.root, page, member)
                            .await
                    }
                    None => self.store.list_thread(params.root, page).await,
                }
                .map_err(|error| map_read_error(member, error, "comment"))?;
                value_capped(&read)
            }
            RequestBody::ResolveThread(params) => {
                let written = self
                    .store
                    .resolve_thread(ctx, params.root, params.answer)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::ThreadWritten {
                    root: Some(written.value.root),
                    changed: written.value.changed,
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::ReopenThread(params) => {
                let written = self
                    .store
                    .reopen_thread(ctx, params.root)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::ThreadWritten {
                    root: Some(written.value.root),
                    changed: written.value.changed,
                    cursor: written.cursor,
                    replayed: written.replayed,
                    inbox_cursor: written.inbox_cursor,
                })
            }
            RequestBody::EditComment(params) => {
                let written = self
                    .store
                    .edit_comment(ctx, params.comment, params.body, params.if_revision)
                    .await
                    .map_err(map_store_error)?;
                comment_edit_result(written)
            }
            RequestBody::ListCommentRevisions(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let snapshot = if let Some(member) = member {
                    self.store
                        .list_comment_revisions_for_member(params.comment, member)
                        .await
                } else {
                    self.store.list_comment_revisions(params.comment).await
                }
                .map_err(|error| map_read_error(member, error, "comment"))?;
                value_capped(&rpc::CommentRevisions {
                    revisions: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::DeleteComment(params) => {
                let comment = params.comment;
                let (store, owned) = (Arc::clone(&self.store), ctx.clone());
                let (written, erased) = self
                    .delete_with_ledger(
                        ctx,
                        "comment",
                        None,
                        async move { store.delete_comment(&owned, comment).await },
                        board_store::ErasureSource::Comment(comment),
                    )
                    .await?;
                if !written.replayed
                    && let Some(attachments) = self.attachments.as_ref()
                {
                    let released = written
                        .value
                        .value
                        .removed_attachments
                        .iter()
                        .map(|attachment| attachment.size)
                        .fold(0_u64, u64::saturating_add);
                    if released > 0 {
                        attachments.note_released(released);
                    }
                }
                comment_delete_result(self.delete_answer(ctx, written, erased).await?)
            }
            RequestBody::PurgeCommentRevisions(params) => {
                let written = self
                    .store
                    .purge_comment_revisions(ctx, params.comment)
                    .await
                    .map_err(map_store_error)?;
                value(&rpc::RevisionsPurged {
                    purged: written.value,
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::React(params) => self.reaction(ctx, params, true).await,
            RequestBody::Unreact(params) => self.reaction(ctx, params, false).await,
            RequestBody::ListReactions(params) => {
                let member = self.hosted_read_member(&ctx.actor);
                let snapshot = if let Some(member) = member {
                    self.store
                        .list_reactions_for_member(&params.item, params.comment, member)
                        .await
                } else {
                    let item = self
                        .store
                        .resolve_item(&params.item)
                        .await
                        .map_err(map_store_error)?;
                    self.store
                        .list_reactions(board_store::ReactionTarget {
                            item,
                            comment: params.comment,
                        })
                        .await
                }
                .map_err(|error| map_read_error(member, error, "item"))?;
                value_capped(&rpc::Reactions {
                    reactions: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::EventsAfter(params) => {
                let mut filter = self.event_filter_refs(&params.boards, &ctx.actor).await?;
                filter.item = match params.item.as_ref() {
                    Some(ItemRef::Id(id)) => Some(*id),
                    Some(item) => Some(self.resolve_event_item(item, &ctx.actor).await?),
                    None => None,
                };
                let limit = page_request(params.limit, None)?.limit;
                #[cfg(feature = "test-support")]
                let injected = self.hooks().take_events_after_error();
                #[cfg(not(feature = "test-support"))]
                let injected: Option<StoreError> = None;
                let (events, continuation, durable_after) = if let Some(error) = injected {
                    Err(error)
                } else if params.budgeted || filter.member.is_some() {
                    let read = self
                        .store
                        .events_after_page(&params.after, &filter, limit)
                        .await;
                    if let Err(StoreError::QueryBudget(_) | StoreError::QueryBusy(_)) = &read {
                        // The stop and the read's shape, never its ids.
                        tracing::info!(
                            operation = "events_after",
                            boards = filter.boards.len(),
                            item = filter.item.is_some(),
                            limit,
                            outcome = if matches!(read, Err(StoreError::QueryBusy(_))) {
                                "query_busy"
                            } else {
                                "query_budget"
                            },
                            "budgeted read stopped"
                        );
                    }
                    read.map(|page| (page.events, page.continuation, page.durable_after))
                } else {
                    self.store
                        .events_after(&params.after, &filter, limit)
                        .await
                        .map(|events| (events, None, params.after))
                }
                .map_err(events_read_error)?;
                let has_more = filter.member.map(|_| continuation.is_some());
                let (events, snapshot_required) = self
                    .event_envelopes(events.iter().map(Arc::as_ref), &filter)
                    .await?;
                let delivered = events.last().map_or(durable_after, |event| event.cursor);
                let cursor = match continuation
                    .map(|token| self.store.event_delivery_cursor(token, &filter, delivered))
                    .transpose()
                {
                    Ok(cursor) => cursor.unwrap_or(delivered),
                    // An evicted continuation: a page that delivered events
                    // and withheld none resumes after the last one. Any other
                    // page asks for a snapshot.
                    Err(StoreError::SnapshotRequired)
                        if !events.is_empty() && snapshot_required.is_none() =>
                    {
                        delivered
                    }
                    Err(error) => return Err(events_read_error(error)),
                };
                value_capped(&EventBatch {
                    has_more,
                    events,
                    cursor,
                    snapshot_required,
                })
            }
            RequestBody::ListAttachments(params) => {
                self.attachments
                    .as_ref()
                    .ok_or_else(|| ApiError::unsupported("attachment storage is not configured"))?;
                let member = self.hosted_read_member(&ctx.actor);
                let read = if let Some(member) = member {
                    let page = page_request(params.limit, params.after)?;
                    self.store
                        .list_attachments_for_member(&params.item, params.comment, page, member)
                        .await
                } else {
                    let item = self
                        .store
                        .resolve_item(&params.item)
                        .await
                        .map_err(map_store_error)?;
                    let page = page_request(params.limit, params.after)?;
                    self.store
                        .list_attachments(item, params.comment, page)
                        .await
                }
                .map_err(|error| map_read_error(member, error, "item"))?;
                value_capped(&read)
            }
            RequestBody::GetAttachment(params) => {
                self.attachments
                    .as_ref()
                    .ok_or_else(|| ApiError::unsupported("attachment storage is not configured"))?;
                let snapshot = self.read_attachment(params.attachment, &ctx.actor).await?;
                value(&AttachmentResult {
                    attachment: snapshot.value,
                    cursor: snapshot.cursor,
                })
            }
            RequestBody::DeleteAttachment(params) => {
                let attachments = self
                    .attachments
                    .as_ref()
                    .ok_or_else(|| ApiError::unsupported("attachment storage is not configured"))?;
                let attachment = params.attachment;
                let if_owner = params.if_owner.map(|owner| owner.map(|owner| owner.id));
                // Erase the file in the same task as the write if it has no other use.
                let (store, owned) = (Arc::clone(&self.store), ctx.clone());
                let (written, erased) = self
                    .delete_with_ledger(
                        ctx,
                        "attachment",
                        None,
                        async move { store.delete_attachment(&owned, attachment, if_owner).await },
                        board_store::ErasureSource::Attachment(attachment),
                    )
                    .await?;
                if !written.replayed {
                    attachments.note_released(written.value.value.size);
                }
                let written = self.delete_answer(ctx, written, erased).await?;
                let mut attachment = written.value;
                // An unkeyed delete has no ledger row that a parent delete
                // rewrites: it reads the parent after the erase.
                if ctx.idempotency.is_none() {
                    let parent = self
                        .store
                        .attachment_parent_deleted(attachment.item_id, attachment.comment_id)
                        .await;
                    match parent {
                        Ok(false) => {}
                        Ok(true) => attachment.redact_file_metadata(),
                        Err(error) => {
                            tracing::warn!(
                                error_class = store_error_class(&error),
                                "attachment.delete.parent_read_failed"
                            );
                            return Err(ApiError::unavailable(
                                "the attachment is deleted, but its answer could not be \
                                 checked; do not send the delete again",
                                false,
                            ));
                        }
                    }
                }
                value(&AttachmentDeleted {
                    attachment,
                    cursor: written.cursor,
                    replayed: written.replayed,
                })
            }
            RequestBody::Backup(params) => {
                let attachments = self
                    .attachments
                    .as_ref()
                    .ok_or_else(|| ApiError::unsupported("attachment storage is not configured"))?;
                let backup: BackupResult = attachments
                    .backup(std::path::Path::new(&params.dir))
                    .await?;
                value(&backup)
            }
            RequestBody::SendMessage(_)
            | RequestBody::ListInbox(_)
            | RequestBody::ReadMessages(_)
            | RequestBody::MarkRead(_)
            | RequestBody::InboxCounts(_)
            | RequestBody::InboxAfter(_)
            | RequestBody::GetSettings(_)
            | RequestBody::SetSettings(_)
            | RequestBody::TestDelivery(_)
            | RequestBody::DeliveryReport(_)
            | RequestBody::InboxHook(_)
            | RequestBody::AckInboxHook(_) => {
                Err(ApiError::internal("inbox request was not dispatched"))
            }
        }
    }

    /// `query_items`: parse the text (or check the
    /// structure through the same grammar), resolve names against the scope,
    /// then run the store's query: one list, the groups' first pages, or one
    /// page of one group. Each is one scoped store read: the catalog, the
    /// resolution and the query read one snapshot, under one time budget.
    async fn query_items(
        &self,
        ctx: &WriteCtx,
        mut params: rpc::QueryItemsParams,
    ) -> Result<Value, ApiError> {
        use board_core::filter::GroupBy;
        let filter_expr = params.filter_expr.take();
        let expr = query_filter(
            &params.boards,
            params.all_boards,
            params.filter.as_deref(),
            filter_expr,
        )?;
        self.check_filter_features(&expr)?;
        let limit = params.limit.unwrap_or(limits::DEFAULT_BOARD_PER_STATUS);
        if !(1..=limits::MAX_BOARD_PER_STATUS).contains(&limit) {
            return Err(ApiError::invalid_request(format!(
                "limit must be between 1 and {}",
                limits::MAX_BOARD_PER_STATUS
            )));
        }
        check_grouping(&params)?;
        // Names only, for the log of a budget or busy stop.
        let shape = QueryShape {
            method: "query_items",
            order: params.order,
            group_by: params.group_by.as_ref().map(QueryShape::grouping),
            sub_group_by: params.sub_group_by.as_ref().map(QueryShape::grouping),
            group_page: params.group.is_some(),
            boards: params.boards.len(),
            all_boards: params.all_boards,
            filter: QueryShape::filter(&expr),
        };
        let member = self.hosted_read_member(&ctx.actor);
        let stopped = |error: board_store::ScopedQueryError| {
            shape.log_scoped_stop(&error);
            map_scoped_read_error(member, error)
        };
        let label_group = |g: &Option<GroupBy>| matches!(g, Some(GroupBy::LabelGroup(_)));
        let mut scope = catalog_query(
            &params.boards,
            params.all_boards,
            &expr,
            label_group(&params.group_by) || label_group(&params.sub_group_by),
        );
        scope.member = member;
        let named = self.scope_names(&mut scope, &expr).await?;
        let now = board_core::Timestamp::now();
        // A later page keeps the first page's `today`: its
        // token carries the date, so a walk that crosses the daemon's UTC
        // midnight resolves `due:soon` and `due:overdue` the same way.
        let (today, after) = match params.after.take() {
            Some(token) => {
                let (today, inner) = unbind_today_token(&token, params.today, now)?;
                (today, Some(inner))
            }
            None => (query_today(params.today, now)?, None),
        };
        let filter = ScopedFilter {
            named,
            me: ctx.actor.id(),
            now,
            today,
            expr,
            all_boards: params.all_boards,
            kind: params.kind,
            order: params.order,
        };
        let Some(group_by) = params.group_by.take() else {
            // The store reads the catalog, calls this and runs the page in
            // one read transaction: the names resolve against the page's
            // snapshot.
            let resolve: board_store::ScopeResolver =
                Box::new(move |scope| Ok(filter.resolve(scope)?.0));
            let mut page = self
                .store
                .query_items_in_scope(scope, resolve, PageRequest { limit, after })
                .await
                .map_err(stopped)?;
            page.next = page.next.map(|token| bind_today_token(today, &token));
            return value_capped(&rpc::QueryItemsResult {
                today: Some(today),
                ..rpc::QueryItemsResult::from(page)
            });
        };
        let sub_group_by = params.sub_group_by.take();
        let Some(key) = params.group.take() else {
            // The groups' totals and first pages, from the same snapshot as
            // the catalog that the groupings resolve against.
            let resolve: board_store::GroupResolver = Box::new(move |scope| {
                let (query, catalog) = filter.resolve(scope)?;
                let resolve = |g| board_core::filter::resolve_group_by(g, &catalog);
                Ok(board_store::GroupQuery {
                    query,
                    group_by: resolve(&group_by)?,
                    sub_group_by: sub_group_by.as_ref().map(resolve).transpose()?,
                })
            });
            let mut grouped = self
                .store
                .query_groups_in_scope(scope, resolve, PageRequest { limit, after: None })
                .await
                .map_err(stopped)?;
            bind_group_tokens(&mut grouped.groups, today);
            return value_capped(&rpc::QueryItemsResult {
                today: Some(today),
                ..rpc::QueryItemsResult::from(grouped)
            });
        };
        // One group's page: the query with the group's condition added.
        let sub_key = params.sub_group.take();
        self.check_group_exists(&mut scope, &group_by, &key).await?;
        if let (Some(sub_group_by), Some(sub_key)) = (&sub_group_by, &sub_key) {
            self.check_group_exists(&mut scope, sub_group_by, sub_key)
                .await?;
        }
        if matches!(group_by, GroupBy::Status) || matches!(sub_group_by, Some(GroupBy::Status)) {
            scope.statuses = true;
        }
        let after = after
            .as_ref()
            .map(|token| unbind_group_token(token, &key, sub_key.as_deref()))
            .transpose()?;
        let (group_key, sub_group_key) = (key.clone(), sub_key.clone());
        let resolve: board_store::ScopeResolver = Box::new(move |scope| {
            use board_core::filter::ResolvedTerm;
            let (mut query, catalog) = filter.resolve(scope)?;
            let group_by = board_core::filter::resolve_group_by(&group_by, &catalog)?;
            // The same rule as the first pages (`GroupQuery::validate`): manual
            // order exists only within one status column.
            let only_status =
                matches!(group_by, board_core::filter::Grouping::Status) && sub_group_by.is_none();
            if query.order.needs_one_board() && !only_status {
                return Err(board_store::ScopedQueryError::Store(StoreError::Invalid(
                    "rank order needs a grouping by status only: manual order exists only within one status column".into(),
                )));
            }
            group_in_scope(&group_by, &group_key, &catalog, member.is_some())?;
            query
                .filter
                .all
                .push(ResolvedTerm::Condition(group_by.key_condition(&group_key)?));
            if let (Some(sub_group_by), Some(sub_key)) = (&sub_group_by, &sub_group_key) {
                let sub_group_by = board_core::filter::resolve_group_by(sub_group_by, &catalog)?;
                group_in_scope(&sub_group_by, sub_key, &catalog, member.is_some())?;
                query.filter.all.push(ResolvedTerm::Condition(
                    sub_group_by.key_condition(sub_key)?,
                ));
            }
            Ok(query)
        });
        let mut page = self
            .store
            .query_items_in_scope(scope, resolve, PageRequest { limit, after })
            .await
            .map_err(stopped)?;
        page.next = page.next.map(|token| {
            bind_today_token(today, &bind_group_token(&key, sub_key.as_deref(), &token))
        });
        value_capped(&rpc::QueryItemsResult {
            today: Some(today),
            ..rpc::QueryItemsResult::from(page)
        })
    }

    /// Refuses a later page of a group whose agent or item does not exist
    /// (an owner, a project or a parent), with `invalid_request` and
    /// `details.group`, as for a key of another kind. A key that does not
    /// parse is left to [`board_core::filter::Grouping::key_condition`].
    async fn check_group_exists(
        &self,
        scope: &mut board_store::CatalogQuery,
        group_by: &board_core::filter::GroupBy,
        key: &str,
    ) -> Result<(), ApiError> {
        use board_core::filter::GroupBy;
        if key == board_core::filter::NONE_KEY {
            return Ok(());
        }
        let found = match group_by {
            GroupBy::Owner => match key.parse::<board_core::AgentId>() {
                Ok(id) => self
                    .store
                    .get_agent(&board_core::AgentLookup::Id(id))
                    .await
                    .map(|_| ()),
                Err(_) => return Ok(()),
            },
            GroupBy::Project | GroupBy::Parent => match key.parse::<ItemId>() {
                // Only the item record: `get_item` would also load its
                // dependency graph on each grouped page.
                Ok(_) if scope.member.is_some() => {
                    scope.item_names.insert(key.to_owned());
                    return Ok(());
                }
                Ok(id) => self.store.resolve_item(&ItemRef::Id(id)).await.map(|_| ()),
                Err(_) => return Ok(()),
            },
            _ => return Ok(()),
        };
        match found {
            Ok(()) => Ok(()),
            Err(StoreError::NotFound { .. }) => Err(map_scoped_error(
                board_store::ScopedQueryError::Group(board_core::filter::UnknownGroupKey {
                    key: key.to_owned(),
                }),
            )),
            Err(error) => Err(map_store_error(error)),
        }
    }

    /// `facet_counts`: the counts for each value of one
    /// property under the other filters, with the filter's hidden total.
    /// One scoped store read, as for `query_items`.
    async fn facet_counts(
        &self,
        ctx: &WriteCtx,
        params: rpc::FacetCountsParams,
    ) -> Result<Value, ApiError> {
        let expr = query_filter(
            &params.boards,
            params.all_boards,
            params.filter.as_deref(),
            params.filter_expr,
        )?;
        self.check_filter_features(&expr)?;
        let shape = QueryShape {
            method: "facet_counts",
            order: None,
            group_by: Some(QueryShape::grouping(&params.property)),
            sub_group_by: None,
            group_page: false,
            boards: params.boards.len(),
            all_boards: params.all_boards,
            filter: QueryShape::filter(&expr),
        };
        let mut scope = catalog_query(
            &params.boards,
            params.all_boards,
            &expr,
            matches!(params.property, board_core::filter::GroupBy::LabelGroup(_)),
        );
        let member = self.hosted_read_member(&ctx.actor);
        scope.member = member;
        let named = self.scope_names(&mut scope, &expr).await?;
        let now = board_core::Timestamp::now();
        let filter = ScopedFilter {
            named,
            me: ctx.actor.id(),
            now,
            // The list's `today`, so the counts describe the same cards.
            today: query_today(params.today, now)?,
            expr,
            all_boards: params.all_boards,
            kind: params.kind,
            // Counts have no order. `unified` is valid for every scope.
            order: Some(board_core::filter::QueryOrder::Unified),
        };
        let property = params.property;
        let resolve: board_store::FacetResolver = Box::new(move |scope| {
            let (query, catalog) = filter.resolve(scope)?;
            Ok(board_store::FacetQuery {
                property: board_core::filter::resolve_group_by(&property, &catalog)?,
                query,
            })
        });
        value_capped(
            &self
                .store
                .facet_counts_in_scope(scope, resolve)
                .await
                .map_err(|error| {
                    shape.log_scoped_stop(&error);
                    map_scoped_read_error(member, error)
                })?,
        )
    }

    /// `stats`: checks the request, then one store read. The store resolves
    /// the boards, projects and owners inside that read, under its permit
    /// and its deadline.
    async fn stats(&self, ctx: &WriteCtx, params: rpc::StatsParams) -> Result<Value, ApiError> {
        if params.all_boards != params.boards.is_empty() {
            return Err(ApiError::invalid_request(
                "stats: send either boards or all_boards",
            ));
        }
        if params.boards.len() > limits::MAX_UNIFIED_BOARDS {
            return Err(ApiError::invalid_request(format!(
                "boards: at most {}",
                limits::MAX_UNIFIED_BOARDS
            )));
        }
        for (name, count) in [
            ("projects", params.projects.len()),
            ("owners", params.owners.len()),
        ] {
            if count > limits::STATS_MAX_FILTER_VALUES {
                return Err(ApiError::invalid_request(format!(
                    "{name}: at most {}",
                    limits::STATS_MAX_FILTER_VALUES
                )));
            }
        }
        let days = params.to.days() - params.from.days() + 1;
        if !(1..=limits::STATS_MAX_DAYS).contains(&days) {
            return Err(ApiError::invalid_request(format!(
                "stats: to must be on or after from, and the range at most {} days",
                limits::STATS_MAX_DAYS
            )));
        }
        let member = self.hosted_read_member(&ctx.actor);
        value_capped(
            &self
                .store
                .stats(board_store::StatsQuery {
                    boards: (!params.all_boards).then_some(params.boards),
                    projects: params.projects,
                    owners: params.owners,
                    kind: params.kind.unwrap_or(ItemKind::Task),
                    from: params.from,
                    days,
                    tz_offset_min: params.tz_offset_min.unwrap_or(0),
                    max_events: limits::STATS_MAX_EVENTS,
                    member,
                })
                .await
                .map_err(|error| map_read_error(member, error, "stats"))?,
        )
    }

    /// Looks up named agents before the scoped read. Hosted item names are
    /// resolved in that read; local item names are resolved here.
    async fn scope_names(
        &self,
        scope: &mut board_store::CatalogQuery,
        expr: &board_core::filter::FilterExpr,
    ) -> Result<FilterNames, ApiError> {
        use board_core::filter::FilterField;
        scope.validate().map_err(map_store_error)?;
        if scope.member.is_some() {
            scope.item_names = hosted_filter_item_names(expr);
            return self.filter_names(expr, None, false).await;
        }
        let names_items = expr.conditions().any(|c| {
            matches!(c.field, FilterField::Project | FilterField::Parent) && !c.values.is_empty()
        });
        let default_board = if names_items {
            let scope = self
                .store
                .filter_catalog(board_store::CatalogQuery {
                    statuses: false,
                    labels: false,
                    ..scope.clone()
                })
                .await
                .map_err(map_store_error)?;
            only_board(&scope)
        } else {
            None
        };
        self.filter_names(expr, default_board.as_ref(), true).await
    }

    fn check_filter_features(&self, expr: &board_core::filter::FilterExpr) -> Result<(), ApiError> {
        if expr
            .conditions()
            .any(|condition| condition.field == board_core::filter::FilterField::Favorite)
        {
            self.require_favorites()?;
        }
        Ok(())
    }

    /// `parse_filter`: the filter language's one parser.
    async fn parse_filter(
        &self,
        ctx: &WriteCtx,
        params: rpc::ParseFilterParams,
    ) -> Result<Value, ApiError> {
        // Syntax first, then (with a scope) names resolved against the
        // scope's catalog.
        let expr = board_core::filter::parse(&params.text).map_err(filter_parse_error)?;
        self.check_filter_features(&expr)?;
        let resolved = if params.all_boards || !params.boards.is_empty() {
            let catalog = self
                .filter_catalog(ctx, &params.boards, params.all_boards, &expr)
                .await?;
            Some(board_core::filter::resolve(&expr, &catalog).map_err(filter_resolve_error)?)
        } else {
            None
        };
        value(&rpc::ParseFilterResult {
            canonical: board_core::filter::print(&expr),
            classes: expr
                .conditions()
                .map(board_core::filter::Condition::class)
                .collect(),
            filter: expr,
            resolved,
        })
    }

    /// The catalog a filter resolves against: the scope's
    /// boards, and only what the filter names among their statuses and labels,
    /// the agents it names and the items it references.
    async fn filter_catalog(
        &self,
        ctx: &WriteCtx,
        boards: &[board_core::BoardRef],
        all_boards: bool,
        expr: &board_core::filter::FilterExpr,
    ) -> Result<board_core::filter::Catalog, ApiError> {
        if boards.len() > limits::MAX_UNIFIED_BOARDS {
            return Err(ApiError::invalid_request(format!(
                "boards: at most {}",
                limits::MAX_UNIFIED_BOARDS
            )));
        }
        // One store read gives the boards, and the statuses and labels only
        // when the filter names some (one snapshot, one pooled connection).
        let mut query = catalog_query(boards, all_boards, expr, false);
        query.member = self.hosted_read_member(&ctx.actor);
        let member = query.member;
        if member.is_some() {
            query.item_names = hosted_filter_item_names(expr);
        }
        let scope = self
            .store
            .filter_catalog(query)
            .await
            .map_err(|error| map_read_error(member, error, "board"))?;
        let named = self
            .filter_names(expr, only_board(&scope).as_ref(), member.is_none())
            .await?;
        Ok(named.catalog(ctx.actor.id(), board_core::Timestamp::now(), scope))
    }

    /// Looks up the agents and the items that a filter names. `#12` is
    /// relative to `default_board`.
    async fn filter_names(
        &self,
        expr: &board_core::filter::FilterExpr,
        default_board: Option<&board_core::BoardRef>,
        resolve_items: bool,
    ) -> Result<FilterNames, ApiError> {
        use board_core::filter::FilterField;
        let mut named = FilterNames::default();
        for condition in expr.conditions() {
            for value in &condition.values {
                match condition.field {
                    FilterField::Owner
                    | FilterField::Creator
                    | FilterField::Subscriber
                    | FilterField::WaitingOn
                    | FilterField::Mentioned => {
                        if value == "@me" || named.agents.contains_key(value) {
                            continue;
                        }
                        let Ok(lookup) = value.parse::<board_core::AgentLookup>() else {
                            continue;
                        };
                        match self.store.get_agent(&lookup).await {
                            Ok(agent) => {
                                named.agents.insert(value.clone(), agent.id);
                            }
                            Err(StoreError::NotFound { .. }) => {}
                            Err(error) => return Err(map_store_error(error)),
                        }
                    }
                    FilterField::Project | FilterField::Parent if resolve_items => {
                        if named.items.contains_key(value) {
                            continue;
                        }
                        let Ok(reference) =
                            board_core::ItemRef::parse_with_default(value, default_board)
                        else {
                            continue;
                        };
                        match self.store.resolve_item(&reference).await {
                            Ok(item) => {
                                named.items.insert(value.clone(), item);
                            }
                            Err(StoreError::NotFound { .. }) => {}
                            Err(error) => return Err(map_store_error(error)),
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(named)
    }

    async fn daemon_status(&self) -> Result<Value, ApiError> {
        let (held, unresolved) = self.delivery_counts.snapshot();
        let skipped = self.store.delivery_skipped().await;
        value(&DaemonStatus {
            version: self.meta.version.clone(),
            build: self.meta.build.clone(),
            pid: self.meta.pid,
            started_at: self.meta.started_at,
            store_id: self.store.store_id(),
            cursor: self.store.head().await.map_err(map_store_error)?,
            http_url: self.meta.http_url.clone(),
            subscribers: self.hub.subscribers(),
            delivery_held: Some(held),
            delivery_unresolved: Some(unresolved),
            delivery_skipped: skipped.map_err(map_store_error)?,
            fleet_bin: self.meta.fleet_bin.clone(),
        })
    }

    /// Resolves an item reference and, when the caller states one, checks its
    /// kind. Dispatch has already consulted the idempotency ledger, so a
    /// keyed retry replays even after its key was reused by the other kind.
    async fn item_of_kind(
        &self,
        reference: &board_core::ItemRef,
        expected: Option<ItemKind>,
    ) -> Result<ItemId, ApiError> {
        let item = self
            .store
            .resolve_item(reference)
            .await
            .map_err(map_store_error)?;
        check_item_kind(item, expected)
    }

    async fn prepare_transition(
        &self,
        item: &ItemRef,
        kind: Option<ItemKind>,
        statuses: [Option<&StatusRef>; 2],
    ) -> Result<(ItemId, [Option<StatusId>; 2]), ApiError> {
        if let Some(member) = board_store::write_scope::agent() {
            let (detail, resolved) = self
                .store
                .get_item_and_statuses_for_member(item, statuses, member)
                .await
                .map_err(map_store_error)?;
            let id = detail.value.card.id;
            board_store::write_scope::record_item(item.clone(), id);
            return Ok((check_item_kind(id, kind)?, resolved));
        }
        let id = self.item_of_kind(item, kind).await?;
        let mut resolved = [None, None];
        if statuses.iter().any(Option::is_some) {
            let card = self
                .store
                .get_item(id)
                .await
                .map_err(map_store_error)?
                .value
                .card;
            for (output, status) in resolved.iter_mut().zip(statuses) {
                if let Some(status) = status {
                    *output = Some(
                        self.store
                            .resolve_status(card.board_id, card.kind, status)
                            .await
                            .map_err(map_store_error)?,
                    );
                }
            }
        }
        Ok((id, resolved))
    }

    async fn task_ref(&self, reference: &board_core::ItemRef) -> Result<TaskId, ApiError> {
        match self
            .store
            .resolve_item(reference)
            .await
            .map_err(map_store_error)?
        {
            ItemId::Task(id) => Ok(id),
            ItemId::Project(_) => Err(ApiError::invalid_request("expected a task reference")),
        }
    }

    async fn project_ref(&self, reference: &board_core::ItemRef) -> Result<ProjectId, ApiError> {
        match self
            .store
            .resolve_item(reference)
            .await
            .map_err(map_store_error)?
        {
            ItemId::Project(id) => Ok(id),
            ItemId::Task(_) => Err(ApiError::invalid_request(
                "expected a project item reference",
            )),
        }
    }

    async fn subscriber_refs(&self, references: &[AgentLookup]) -> Result<Vec<AgentId>, ApiError> {
        let mut ids = Vec::with_capacity(references.len());
        for reference in references {
            ids.push(
                self.store
                    .get_agent(reference)
                    .await
                    .map_err(map_store_error)?
                    .id,
            );
        }
        Ok(ids)
    }

    async fn position(&self, position: Option<rpc::PositionParam>) -> Result<Position, ApiError> {
        match position.unwrap_or(rpc::PositionParam::Bottom) {
            rpc::PositionParam::Top => Ok(Position::Top),
            rpc::PositionParam::Bottom => Ok(Position::Bottom),
            rpc::PositionParam::Before(item) => Ok(Position::Before(
                self.store
                    .resolve_item(&item)
                    .await
                    .map_err(map_store_error)?,
            )),
            rpc::PositionParam::After(item) => Ok(Position::After(
                self.store
                    .resolve_item(&item)
                    .await
                    .map_err(map_store_error)?,
            )),
        }
    }
}

/// Names resolved before the catalog read: agents and local item references.
#[derive(Debug, Default)]
struct FilterNames {
    agents: std::collections::BTreeMap<String, board_core::AgentId>,
    items: std::collections::BTreeMap<String, ItemId>,
}

impl FilterNames {
    /// The catalog of `scope`, with these names, for `me` at `now`.
    fn catalog(
        self,
        me: Option<board_core::AgentId>,
        now: board_core::Timestamp,
        scope: board_store::ScopeCatalog,
    ) -> board_core::filter::Catalog {
        let mut catalog = board_core::filter::Catalog::new(me, now);
        catalog.boards = scope.boards;
        catalog.statuses = scope.statuses;
        catalog.labels = scope.labels;
        catalog.agents = self.agents;
        catalog.items = self.items;
        catalog.items.extend(scope.items);
        catalog
    }
}

/// The reference date of a query: the caller's `today`, which must
/// be the daemon's UTC date or one day before or after it (every real time
/// zone is in that range, so a client cannot ask for a far date by mistake),
/// or the daemon's UTC date.
fn query_today(
    sent: Option<board_core::DueDate>,
    now: board_core::Timestamp,
) -> Result<board_core::DueDate, ApiError> {
    let utc = board_core::DueDate::utc_date(now);
    match sent {
        None => Ok(utc),
        Some(day) if (day.days() - utc.days()).abs() <= 1 => Ok(day),
        Some(day) => Err(ApiError::invalid_request(format!(
            "today {day} must be the daemon's UTC date {utc} or one day before or after it"
        ))),
    }
}

/// The part of a `query_items` or `facet_counts` request that resolves
/// inside the scoped read, against the catalog of the read's own snapshot.
struct ScopedFilter {
    /// The names resolved before the read.
    named: FilterNames,
    me: Option<board_core::AgentId>,
    now: board_core::Timestamp,
    /// The reference date for `due:overdue` and `due:soon`.
    today: board_core::DueDate,
    expr: board_core::filter::FilterExpr,
    all_boards: bool,
    kind: board_core::ItemKind,
    /// The order the client chose, if any.
    order: Option<board_core::filter::QueryOrder>,
}

impl ScopedFilter {
    /// The store query of the request, and the catalog it resolved against.
    fn resolve(
        self,
        scope: board_store::ScopeCatalog,
    ) -> Result<
        (board_store::FilterQuery, board_core::filter::Catalog),
        board_store::ScopedQueryError,
    > {
        use board_core::filter::QueryOrder;
        let mut catalog = self.named.catalog(self.me, self.now, scope);
        catalog.today = self.today;
        // One board after resolution: a board named twice (or by slug and
        // id) is one.
        let one_board = !self.all_boards && catalog.boards.len() == 1;
        let order = self.order.unwrap_or(if one_board {
            QueryOrder::Rank
        } else {
            QueryOrder::Unified
        });
        if order.needs_one_board() && !one_board {
            return Err(StoreError::Invalid(
                "rank order needs exactly one board: manual order exists only within one status column of one board".into(),
            )
            .into());
        }
        let filter = board_core::filter::resolve(&self.expr, &catalog)?;
        let boards = if self.all_boards {
            Vec::new()
        } else {
            catalog.boards.iter().map(|board| board.id).collect()
        };
        let query = board_store::FilterQuery {
            boards,
            kind: self.kind,
            filter,
            order,
            now: catalog.now,
        };
        Ok((query, catalog))
    }
}

/// Checks group keys whose existence depends on the page's snapshot.
fn group_in_scope(
    grouping: &board_core::filter::Grouping,
    key: &str,
    catalog: &board_core::filter::Catalog,
    hosted: bool,
) -> Result<(), board_store::ScopedQueryError> {
    use board_core::filter::Grouping;
    let known = match grouping {
        Grouping::Status => catalog
            .statuses
            .iter()
            .any(|status| status.id.to_string() == key),
        Grouping::Board => catalog
            .boards
            .iter()
            .any(|board| board.id.to_string() == key),
        Grouping::Project | Grouping::Parent if hosted => {
            key == board_core::filter::NONE_KEY || catalog.items.contains_key(key)
        }
        _ => true,
    };
    if known {
        Ok(())
    } else {
        Err(board_store::ScopedQueryError::Group(
            board_core::filter::UnknownGroupKey {
                key: key.to_owned(),
            },
        ))
    }
}

/// The rate limit of the `query.stopped` log: at
/// most one warning in each interval. A burst of stops would otherwise write
/// one line each, and the daemon log has no size limit. The next warning
/// carries the count of the stops that the limit skipped.
struct StopLogLimit {
    /// The time of the last warning, in milliseconds on a clock that starts
    /// at 1 ms (0: no warning yet).
    last_ms: std::sync::atomic::AtomicU64,
    /// The stops since the last warning that wrote no line.
    skipped: std::sync::atomic::AtomicU64,
}

/// The interval of [`StopLogLimit`].
const STOP_LOG_INTERVAL_MS: u64 = 10_000;

impl StopLogLimit {
    const fn new() -> Self {
        Self {
            last_ms: std::sync::atomic::AtomicU64::new(0),
            skipped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// `Some(skipped)` when a stop at `now_ms` may write a line: the stops
    /// that the limit skipped since the last line. `None` counts this stop
    /// as skipped. The first stop always writes a line.
    fn permit(&self, now_ms: u64) -> Option<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let last = self.last_ms.load(Relaxed);
        let due = last == 0 || now_ms.saturating_sub(last) >= STOP_LOG_INTERVAL_MS;
        if due
            && self
                .last_ms
                .compare_exchange(last, now_ms, Relaxed, Relaxed)
                .is_ok()
        {
            Some(self.skipped.swap(0, Relaxed))
        } else {
            self.skipped.fetch_add(1, Relaxed);
            None
        }
    }
}

/// The daemon's one [`StopLogLimit`], and the clock it reads.
static STOP_LOG: StopLogLimit = StopLogLimit::new();
static STOP_LOG_CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// The shape of a `query_items` or `facet_counts` request, for the log of a
/// budget or busy stop. It holds names only: the method,
/// the order, the groupings, the filter's fields and operators, and the scope
/// size. It never holds a filter value, a label group name or a free-form
/// field key: these are untrusted text from the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryShape {
    method: &'static str,
    order: Option<board_core::filter::QueryOrder>,
    group_by: Option<&'static str>,
    sub_group_by: Option<&'static str>,
    group_page: bool,
    boards: usize,
    all_boards: bool,
    filter: String,
}

impl QueryShape {
    /// A grouping's kind: `label_group` without the group's name.
    fn grouping(group_by: &board_core::filter::GroupBy) -> &'static str {
        use board_core::filter::GroupBy;
        match group_by {
            GroupBy::Status => "status",
            GroupBy::StatusCategory => "status_category",
            GroupBy::Owner => "owner",
            GroupBy::Priority => "priority",
            GroupBy::LabelGroup(_) => "label_group",
            GroupBy::Project => "project",
            GroupBy::Parent => "parent",
            GroupBy::Board => "board",
        }
    }

    /// The filter as `field:op` names, AND-ed with `,` and OR-ed with `|`.
    fn filter(expr: &board_core::filter::FilterExpr) -> String {
        use board_core::filter::{Condition, Term};
        let name = |condition: &Condition| {
            let text = |value: serde_json::Result<Value>| match value {
                Ok(Value::String(text)) => text,
                _ => "?".to_owned(),
            };
            format!(
                "{}:{}",
                text(serde_json::to_value(condition.field)),
                text(serde_json::to_value(condition.op))
            )
        };
        expr.all
            .iter()
            .map(|term| match term {
                Term::Condition(condition) => name(condition),
                Term::Any { any } => any.iter().map(name).collect::<Vec<_>>().join("|"),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Logs the stop of a scoped read when it is `query_budget` or
    /// `query_busy`.
    fn log_scoped_stop(&self, error: &board_store::ScopedQueryError) {
        if let board_store::ScopedQueryError::Store(error) = error {
            self.log_stop(error);
        }
    }

    /// Logs the stop when `error` is `query_budget` or `query_busy`.
    fn log_stop(&self, error: &StoreError) {
        let reason = match error {
            StoreError::QueryBudget(_) => "query_budget",
            StoreError::QueryBusy(_) => "query_busy",
            _ => return,
        };
        // Milliseconds since the first stop, from 1 (0 means "no line yet").
        let now_ms = u64::try_from(
            STOP_LOG_CLOCK
                .get_or_init(std::time::Instant::now)
                .elapsed()
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
        .saturating_add(1);
        let Some(skipped) = STOP_LOG.permit(now_ms) else {
            return;
        };
        tracing::warn!(
            method = self.method,
            reason,
            skipped,
            order = self.order.map(|order| order.to_string()),
            group_by = self.group_by,
            sub_group_by = self.sub_group_by,
            group_page = self.group_page,
            boards = self.boards,
            all_boards = self.all_boards,
            filter = %self.filter,
            "query.stopped"
        );
    }
}

/// Maps the failure of a scoped read. A group key that the
/// grouping does not have is `invalid_request` with `details.group`.
fn map_scoped_error(error: board_store::ScopedQueryError) -> ApiError {
    use board_store::ScopedQueryError;
    match error {
        ScopedQueryError::Store(error) => map_store_error(error),
        ScopedQueryError::Resolve(error) => filter_resolve_error(error),
        ScopedQueryError::Group(error) => ApiError::with_details(
            board_protocol::ErrorCode::InvalidRequest,
            error.to_string(),
            Some(serde_json::json!({ "group": error.key })),
            false,
        ),
    }
}

fn map_scoped_read_error(
    member: Option<AgentId>,
    error: board_store::ScopedQueryError,
) -> ApiError {
    match error {
        board_store::ScopedQueryError::Store(error) => map_read_error(member, error, "board"),
        error => map_scoped_error(error),
    }
}

fn hosted_filter_item_names(
    expr: &board_core::filter::FilterExpr,
) -> std::collections::BTreeSet<String> {
    use board_core::filter::FilterField;
    expr.conditions()
        .filter(|condition| matches!(condition.field, FilterField::Project | FilterField::Parent))
        .flat_map(|condition| condition.values.iter().cloned())
        .collect()
}

/// The catalog read of a filter's scope: the statuses and the labels only
/// when the filter names some. A grouping on a label group (`group_labels`)
/// also reads the labels.
fn catalog_query(
    boards: &[board_core::BoardRef],
    all_boards: bool,
    expr: &board_core::filter::FilterExpr,
    group_labels: bool,
) -> board_store::CatalogQuery {
    use board_core::filter::FilterField;
    let wants = |field: FilterField| {
        expr.conditions()
            .any(|c| c.field == field && !c.values.is_empty())
    };
    board_store::CatalogQuery {
        boards: (!all_boards).then(|| boards.to_vec()),
        member: None,
        statuses: wants(FilterField::Status),
        labels: group_labels || wants(FilterField::Label),
        item_names: std::collections::BTreeSet::new(),
    }
}

/// The one board of a scope, when it has exactly one: `#12` is relative to it.
fn only_board(scope: &board_store::ScopeCatalog) -> Option<board_core::BoardRef> {
    match scope.boards.as_slice() {
        [board] => Some(board_core::BoardRef::Id(board.id)),
        _ => None,
    }
}

/// A store error of `events_after` (each event stream page, and the stdio
/// stream's wake): `Unavailable` keeps a fixed text and stays retryable,
/// and the server logs its class; the other errors map as every store read
/// (#174 gate, Table S, S3).
fn events_read_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Unavailable(_) => {
            tracing::warn!(
                error_class = "unavailable",
                "daemon.events_after.unavailable"
            );
            ApiError::unavailable("the board store is unavailable; retry", true)
        }
        other => map_store_error(other),
    }
}

/// The fixed class of a store error, for a log line. A log line names this
/// class, never the error's own text.
pub fn store_error_class(error: &StoreError) -> &'static str {
    match error {
        StoreError::Unauthorized => "unauthorized",
        StoreError::NotFound { .. } => "not_found",
        StoreError::Conflict(_) => "conflict",
        StoreError::Forbidden(_) => "forbidden",
        StoreError::LocalAdminRequired => "local_admin_required",
        StoreError::Invalid(_) | StoreError::TokenInText { .. } => "invalid",
        StoreError::SnapshotRequired => "snapshot_required",
        StoreError::Unavailable(_) => "unavailable",
        StoreError::WriteOutcomeUnknown => "write_outcome_unknown",
        StoreError::SchemaMismatch(_) => "schema_mismatch",
        StoreError::Unsupported(_) => "unsupported",
        StoreError::QueryBudget(_) => "query_budget",
        StoreError::QueryBusy(_) => "query_busy",
        StoreError::Internal(_) => "internal",
    }
}

fn check_item_kind(item: ItemId, expected: Option<ItemKind>) -> Result<ItemId, ApiError> {
    if let Some(kind) = expected
        && item.kind() != kind
    {
        return Err(ApiError::invalid_request(format!(
            "expected a {} item",
            kind.as_str()
        )));
    }
    Ok(item)
}

pub fn hosted_write_target(body: &RequestBody) -> board_store::write_scope::Target {
    use board_store::write_scope::Target;
    let item = match body {
        RequestBody::AddMember(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::RemoveMember(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::SetMemberRole(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::UpdateBoard(params) => return Target::Board(params.board.clone()),
        RequestBody::ReleaseBoardAlias(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::DeleteBoard(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::CreateStatus(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::UpdateStatus(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::ReorderStatuses(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::DeleteStatus(params) => return Target::AdminBoard(params.board.clone()),
        RequestBody::CreateLabel(params) => return Target::Board(params.board.clone()),
        RequestBody::UpdateLabel(params) => return Target::Board(params.board.clone()),
        RequestBody::DeleteLabel(params) => return Target::Board(params.board.clone()),
        RequestBody::CreateProjectMilestone(params) => &params.project,
        RequestBody::RenameProjectMilestone(params) => &params.project,
        RequestBody::ReorderProjectMilestones(params) => &params.project,
        RequestBody::DeleteProjectMilestone(params) => &params.project,
        RequestBody::SetTaskMilestone(params) => {
            return Target::Relation(params.task.clone(), params.project.clone());
        }
        RequestBody::WatchBoard(params) => return Target::Board(params.board.clone()),
        RequestBody::UnwatchBoard(params) => return Target::Board(params.board.clone()),
        RequestBody::CreateItem(params) => return Target::Board(params.board.clone()),
        RequestBody::ClaimNextTask(params) => return Target::Board(params.board.clone()),
        RequestBody::ClaimNextOwnedTask(params) => return Target::Board(params.board.clone()),
        RequestBody::EditComment(params) => return Target::Comment(params.comment, None),
        RequestBody::DeleteComment(params) | RequestBody::PurgeCommentRevisions(params) => {
            return Target::Comment(params.comment, None);
        }
        RequestBody::ResolveThread(params) => return Target::Comment(params.root, params.answer),
        RequestBody::ReopenThread(params) => return Target::Comment(params.root, None),
        RequestBody::DeleteAttachment(params) => return Target::Attachment(params.attachment),
        RequestBody::Favorite(params) | RequestBody::Unfavorite(params) => &params.item,
        RequestBody::UpdateItem(params) => &params.item,
        RequestBody::MoveItem(params) => &params.item,
        RequestBody::MoveItemBoard(params) => {
            return Target::Move(params.item.clone(), params.to_board.clone());
        }
        RequestBody::MarkDuplicate(params) => {
            return Target::Relation(params.item.clone(), params.of.clone());
        }
        RequestBody::RelateItems(params) | RequestBody::UnrelateItems(params) => {
            return Target::Relation(params.a.clone(), params.b.clone());
        }
        RequestBody::SetOwner(params) => &params.item,
        RequestBody::SetWaiting(params) => &params.item,
        RequestBody::ClearWaiting(params) => &params.item,
        RequestBody::AnswerWait(params) => &params.item,
        RequestBody::ReactivateWait(params) => &params.item,
        RequestBody::AddSubscribers(params) => &params.item,
        RequestBody::RemoveSubscribers(params) => &params.item,
        RequestBody::SetSubscriptionLevel(params) => &params.item,
        RequestBody::ClaimItem(params) => &params.item,
        RequestBody::ReleaseItem(params) => &params.item,
        RequestBody::HeartbeatItem(params) => &params.item,
        RequestBody::DeleteItem(params) => &params.item,
        RequestBody::PurgeDescriptionRevisions(params) => &params.item,
        RequestBody::AddComment(params) => {
            return Target::Item(params.item.clone(), params.reply_to);
        }
        RequestBody::React(params) | RequestBody::Unreact(params) => {
            return Target::Item(params.item.clone(), params.comment);
        }
        RequestBody::DaemonStatus(_)
        | RequestBody::Shutdown(_)
        | RequestBody::RegisterAgent(_)
        | RequestBody::Whoami(_)
        | RequestBody::GetAgent(_)
        | RequestBody::GetPresence(_)
        | RequestBody::ListAgents(_)
        | RequestBody::UpdateAgent(_)
        | RequestBody::RepointFleetChannel(_)
        | RequestBody::RotateAgentToken(_)
        | RequestBody::DisableAgent(_)
        | RequestBody::CreateBoard(_)
        | RequestBody::JoinBoard(_)
        | RequestBody::LeaveBoard(_)
        | RequestBody::ListBoards(_)
        | RequestBody::GetBoard(_)
        | RequestBody::GetBoardOrder(_)
        | RequestBody::SetBoardOrder(_)
        | RequestBody::GetItem(_)
        | RequestBody::ResolveItems(_)
        | RequestBody::ListFavorites(_)
        | RequestBody::ListComments(_)
        | RequestBody::GetComment(_)
        | RequestBody::ListBoardWatches(_)
        | RequestBody::ListMembers(_)
        | RequestBody::ListStatuses(_)
        | RequestBody::ListLabels(_)
        | RequestBody::ListProjectMilestones(_)
        | RequestBody::ListItems(_)
        | RequestBody::FindItems(_)
        | RequestBody::MentionsOf(_)
        | RequestBody::GetUnifiedColumn(_)
        | RequestBody::ParseFilter(_)
        | RequestBody::QueryItems(_)
        | RequestBody::FacetCounts(_)
        | RequestBody::Stats(_)
        | RequestBody::GetBoardView(_)
        | RequestBody::GetWait(_)
        | RequestBody::ItemHistory(_)
        | RequestBody::Activity(_)
        | RequestBody::GetDescriptionRevision(_)
        | RequestBody::ListThread(_)
        | RequestBody::ListCommentRevisions(_)
        | RequestBody::ListReactions(_)
        | RequestBody::ListAttachments(_)
        | RequestBody::GetAttachment(_)
        | RequestBody::Backup(_)
        | RequestBody::EventsAfter(_)
        | RequestBody::SendMessage(_)
        | RequestBody::ListInbox(_)
        | RequestBody::ReadMessages(_)
        | RequestBody::MarkRead(_)
        | RequestBody::InboxCounts(_)
        | RequestBody::InboxAfter(_)
        | RequestBody::GetSettings(_)
        | RequestBody::SetSettings(_)
        | RequestBody::TestDelivery(_)
        | RequestBody::DeliveryReport(_)
        | RequestBody::InboxHook(_)
        | RequestBody::AckInboxHook(_) => return Target::Global,
    };
    Target::Item(item.clone(), None)
}

fn activity_source(source: &str, viewer: Option<AgentId>) -> Result<AgentLookup, ApiError> {
    use board_core::event::ActivitySourceError;
    board_core::ActivityFilters::source_ref(source, viewer).map_err(|error| match error {
        ActivitySourceError::IdentityRequired => ApiError::forbidden(error.to_string()),
        ActivitySourceError::Invalid => ApiError::invalid_request(error.to_string()),
    })
}

fn map_hosted_read_error(error: StoreError, what: &'static str) -> ApiError {
    match error {
        StoreError::NotFound { .. }
        | StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
            map_store_error(StoreError::NotFound { what })
        }
        error => map_store_error(error),
    }
}

fn map_read_error(member: Option<AgentId>, error: StoreError, what: &'static str) -> ApiError {
    if member.is_some() {
        map_hosted_read_error(error, what)
    } else {
        map_store_error(error)
    }
}

fn map_wait_error(error: StoreError, item: ItemId, caller: Option<AgentId>) -> ApiError {
    let command = format!("board {} ask {item}", item.kind().as_str());
    let message = match &error {
        StoreError::Conflict(board_core::ConflictReason::WaitExists {
            wait_id,
            agent,
            asker: Some(asker),
        }) if Some(asker.id) == caller => format!(
            "Wait {wait_id} already targets {agent}. Omit --replace to rewrite your question."
        ),
        StoreError::Conflict(board_core::ConflictReason::WaitExists {
            wait_id,
            agent,
            asker,
        }) => {
            let who = asker
                .as_ref()
                .map_or_else(|| "The local administrator".to_owned(), ToString::to_string);
            format!(
                "Wait {wait_id} on {item} is for {agent}. {who} asked the question. Please ask them or wait."
            )
        }
        StoreError::Forbidden(board_store::ForbiddenReason::WaitClearRequiresForce {
            wait_id,
            ..
        }) => format!(
            "Only the asker or recipient can clear without force. To force a clear, use a current board CLI. Run `{command} --clear --wait {wait_id} --force`."
        ),
        _ => return map_store_error(error),
    };
    let mut refusal = map_store_error(error);
    refusal.message = message;
    refusal
}

/// The public name of the operation group a gap method belongs to.
fn gap_label(method: &str) -> &'static str {
    match method {
        "delete_item" => "item deletion",
        "delete_board" => "board deletion",
        "test_delivery" | "delivery_report" => "message delivery",
        "inbox_hook" | "ack_inbox_hook" => "inbox hooks",
        "send_message" | "list_inbox" | "read_messages" | "mark_read" | "inbox_counts"
        | "inbox_after" => "inbox",
        "favorite" | "unfavorite" | "list_favorites" => "the favorites API",
        m if MILESTONE_METHODS.contains(&m) => "project milestones",
        "repoint_fleet_channel" => "fleet repoint",
        "resolve_items" => "item reference resolution",
        "find_items" | "query_items" | "get_unified_column" | "parse_filter" => "item queries",
        "facet_counts" => "item facets",
        "stats" => "stats",
        "list_attachments" | "get_attachment" | "delete_attachment" => "attachments",
        "backup" => "backups",
        "list_thread" | "resolve_thread" | "reopen_thread" => "comment threads",
        "edit_comment" | "list_comment_revisions" => "comment edits",
        "delete_comment" | "purge_comment_revisions" => "comment deletes",
        "react" | "unreact" | "list_reactions" => "reactions",
        _ => "this operation",
    }
}

/// Maps a storage failure to the stable protocol error taxonomy.
pub fn map_store_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Unauthorized => ApiError::unauthorized("agent credential is no longer valid"),
        StoreError::NotFound { what } => ApiError::not_found(format!("{what} not found")),
        StoreError::Conflict(reason) => ApiError::conflict(reason),
        StoreError::Forbidden(reason) => ApiError::with_details(
            board_protocol::ErrorCode::Forbidden,
            reason.to_string(),
            serde_json::to_value(reason).ok(),
            false,
        ),
        StoreError::LocalAdminRequired => admin_required(),
        StoreError::Invalid(message) => ApiError::invalid_request(message),
        StoreError::TokenInText { field } => ApiError::token_in_text(field),
        StoreError::SnapshotRequired => {
            ApiError::snapshot_required("event cursor is no longer valid; take a fresh snapshot")
        }
        StoreError::SchemaMismatch(message) => ApiError::unavailable(message, false),
        StoreError::Unavailable(message) => ApiError::unavailable(message, true),
        StoreError::WriteOutcomeUnknown => ApiError::write_outcome_unknown(false),
        StoreError::Unsupported(what) => ApiError::store_unsupported(what),
        StoreError::QueryBudget(message) => ApiError::query_budget(message),
        StoreError::QueryBusy(message) => ApiError::query_busy(message),
        StoreError::Internal(_) => {
            tracing::error!(error_class = "internal", "daemon.store.failed");
            ApiError::internal("internal store error")
        }
    }
}

/// A write error that needs no second log after a permanent writer stop.
pub(crate) fn is_stopped_write(store: &dyn Store, error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Unavailable(_) | StoreError::WriteOutcomeUnknown
    ) && store.writer_stop().is_some_and(|stop| *stop.borrow())
}

/// Reports a stopped store. An answer about a committed delete and a
/// read-first answer keep their text and retry flag.
pub(crate) fn write_error(store: &dyn Store, ctx: &WriteCtx, mut error: ApiError) -> ApiError {
    let keep = error
        .details
        .as_ref()
        .is_some_and(|d| d["read_first"] == true)
        || error.message.contains(" is deleted, but ")
        || error.message.contains(" delete did not finish ");
    if !keep
        && error.code == board_protocol::ErrorCode::Unavailable
        && store.writer_stop().is_some_and(|stop| *stop.borrow())
    {
        error.message = "the board store stopped, the board restarts".into();
        error.retryable = ctx.idempotency.is_some();
    }
    error
}

// Leaf enums deserialize unknown names to `Unknown` so a newer peer's
// *output* stays readable (ARCHITECTURE §4). Requests are *input*: an unknown
// name there is a typo or a newer client, and storing it would silently change
// behaviour (an `unknown` category is never claimed from), so it is refused.
fn status_inputs(
    values: Option<Vec<rpc::NewStatusParam>>,
) -> Result<Option<Vec<NewStatus>>, ApiError> {
    values
        .map(|values| {
            values
                .into_iter()
                .map(|s| {
                    Ok(NewStatus {
                        name: s.name,
                        category: known_category(s.category)?,
                        color: s.color,
                    })
                })
                .collect()
        })
        .transpose()
}

fn known_category(category: StatusCategory) -> Result<StatusCategory, ApiError> {
    if category == StatusCategory::Unknown {
        return Err(ApiError::invalid_request(
            "invalid category: expected one of backlog, queued, active, review, blocked, done",
        ));
    }
    Ok(category)
}

fn known_priority(priority: Priority) -> Result<Priority, ApiError> {
    if priority == Priority::Unknown {
        return Err(ApiError::invalid_request(
            "invalid priority: expected one of none, low, medium, high, urgent",
        ));
    }
    Ok(priority)
}

fn known_links(links: Vec<Link>) -> Result<Vec<Link>, ApiError> {
    if links.iter().any(|link| link.kind == LinkKind::Unknown) {
        return Err(ApiError::invalid_request(
            "invalid link kind: expected one of pr, issue, branch, commit, worktree, session, url, other",
        ));
    }
    Ok(links)
}

fn known_comment_kind(kind: CommentKind) -> Result<CommentKind, ApiError> {
    if kind == CommentKind::Unknown {
        return Err(ApiError::invalid_request(
            "invalid comment kind: expected comment or progress",
        ));
    }
    Ok(kind)
}

fn normalize_presence_filters(states: Vec<PresenceState>) -> Result<Vec<PresenceState>, ApiError> {
    if states.len() > limits::MAX_PRESENCE_FILTER_STATES {
        return Err(ApiError::invalid_request(format!(
            "presence accepts at most {} values",
            limits::MAX_PRESENCE_FILTER_STATES
        )));
    }
    if states.contains(&PresenceState::Unknown) {
        return Err(ApiError::invalid_request(
            "presence contains an unknown state",
        ));
    }
    let mut distinct = Vec::with_capacity(states.len());
    for state in states {
        if !distinct.contains(&state) {
            distinct.push(state);
        }
    }
    Ok(distinct)
}

fn page_request(
    limit: Option<u32>,
    after: Option<board_core::PageToken>,
) -> Result<PageRequest, ApiError> {
    PageRequest::new(limit, after).map_err(|error| ApiError::invalid_request(error.to_string()))
}

fn stale_cutoff(
    now: Timestamp,
    stale_for_secs: Option<u64>,
) -> Result<Option<Timestamp>, ApiError> {
    let Some(stale_for_secs) = stale_for_secs else {
        return Ok(None);
    };
    let stale_millis = stale_for_secs
        .checked_mul(1_000)
        .and_then(|millis| i64::try_from(millis).ok())
        .ok_or_else(|| ApiError::invalid_request("stale_for_secs is too large"))?;
    let cutoff = now
        .0
        .checked_sub(stale_millis)
        .ok_or_else(|| ApiError::invalid_request("stale_for_secs is too large"))?;
    Ok(Some(Timestamp(cutoff)))
}

/// The scope check and the filter of `query_items` and `facet_counts`:
/// exactly one of `boards` and `all_boards`, and exactly one of `filter`
/// (text) and `filter_expr` (structure). A structure goes through the one
/// grammar ([`board_core::filter::from_structure`]): it obeys the same rules
/// and limits as text, and keeps its shape.
fn query_filter(
    boards: &[board_core::BoardRef],
    all_boards: bool,
    filter: Option<&str>,
    filter_expr: Option<board_core::filter::FilterExpr>,
) -> Result<board_core::filter::FilterExpr, ApiError> {
    if all_boards != boards.is_empty() {
        return Err(ApiError::invalid_request(
            "give boards or all_boards, exactly one of them",
        ));
    }
    match (filter, filter_expr) {
        (Some(text), None) => board_core::filter::parse(text).map_err(filter_parse_error),
        (None, Some(expr)) => board_core::filter::from_structure(&expr).map_err(filter_parse_error),
        _ => Err(ApiError::invalid_request(
            "give filter or filter_expr, exactly one of them",
        )),
    }
}

/// A group page's token: `["group", group, sub_group, token]`, where
/// `token` is the store's token of the query's order. Naming the group binds
/// the token to it, so a token sent with another group (or sub-group) is
/// refused rather than read as a sort key in that group.
fn bind_group_token(
    group: &str,
    sub_group: Option<&str>,
    token: &board_core::PageToken,
) -> board_core::PageToken {
    board_core::PageToken(serde_json::json!(["group", group, sub_group, token.0]).to_string())
}

/// Binds the next token of every group and sub-group of a grouped result,
/// with the result's `today`.
fn bind_group_tokens(groups: &mut [board_core::filter::ItemGroup], today: board_core::DueDate) {
    for group in groups {
        group.next = group
            .next
            .take()
            .map(|token| bind_today_token(today, &bind_group_token(&group.key, None, &token)));
        for sub in &mut group.sub_groups {
            sub.next = sub.next.take().map(|token| {
                bind_today_token(today, &bind_group_token(&group.key, Some(&sub.key), &token))
            });
        }
    }
}

/// A `query_items` next token that carries the page's `today`.
fn bind_today_token(
    today: board_core::DueDate,
    token: &board_core::PageToken,
) -> board_core::PageToken {
    board_core::PageToken(serde_json::json!(["today", today, token.0]).to_string())
}

/// The `today` and the inner token of a later `query_items` page.
/// The page uses the first page's `today`, which the token
/// carries. A `today` sent with the token must be that date. The date must
/// still be within one day of the daemon's UTC date; after that, the walk
/// starts again from the first page. A token without the date is from a
/// daemon before this change (#189 review run 2): it goes on as before, with
/// the sent `today` or the UTC date, and the store checks it.
fn unbind_today_token(
    token: &board_core::PageToken,
    sent: Option<board_core::DueDate>,
    now: board_core::Timestamp,
) -> Result<(board_core::DueDate, board_core::PageToken), ApiError> {
    let (today, inner) =
        match serde_json::from_str::<(String, board_core::DueDate, String)>(&token.0) {
            Ok((tag, today, inner)) if tag == "today" => (today, inner),
            _ => return Ok((query_today(sent, now)?, token.clone())),
        };
    if let Some(sent) = sent
        && sent != today
    {
        return Err(ApiError::invalid_request(format!(
            "today {sent} is not the page token's today {today}: a later page uses the first page's today, so send that date or none"
        )));
    }
    let today = query_today(Some(today), now).map_err(|_| {
        ApiError::invalid_request(format!(
            "the page token's today {today} is no longer within one day of the daemon's UTC date: start again from the first page"
        ))
    })?;
    Ok((today, board_core::PageToken(inner)))
}

/// The store's token inside a group page's token, when the token names this
/// group and sub-group. Any other token is `invalid_request`.
fn unbind_group_token(
    token: &board_core::PageToken,
    group: &str,
    sub_group: Option<&str>,
) -> Result<board_core::PageToken, ApiError> {
    match serde_json::from_str::<(String, String, Option<String>, String)>(&token.0) {
        Ok((tag, token_group, token_sub, inner))
            if tag == "group" && token_group == group && token_sub.as_deref() == sub_group =>
        {
            Ok(board_core::PageToken(inner))
        }
        _ => Err(ApiError::invalid_request(
            "the page token belongs to another group: page each group with its own next token",
        )),
    }
}

/// Checks the grouping params of `query_items` against each other.
/// The store checks the order against the grouping
/// ([`board_store::GroupQuery::validate`]).
fn check_grouping(params: &rpc::QueryItemsParams) -> Result<(), ApiError> {
    let invalid = |message: &str| Err(ApiError::invalid_request(message.to_owned()));
    let grouped = params.group_by.is_some();
    if params.sub_group_by.is_some() && !grouped {
        return invalid("sub_group_by needs group_by");
    }
    if params.group.is_some() && !grouped {
        return invalid("group needs group_by");
    }
    if params.sub_group.is_some() && (params.sub_group_by.is_none() || params.group.is_none()) {
        return invalid("sub_group needs sub_group_by and group");
    }
    if params.sub_group_by.is_some() && params.group.is_some() && params.sub_group.is_none() {
        return invalid("a page of a sub-grouped query names its group and its sub_group");
    }
    if grouped && params.group.is_none() && params.after.is_some() {
        return invalid("after needs group: a grouped request lists the first pages");
    }
    if grouped && params.sub_group_by == params.group_by {
        return invalid("sub_group_by must differ from group_by");
    }
    Ok(())
}

/// A filter syntax error: `invalid_request` with `details.position` (a byte
/// offset) and `details.expected` (`parse_filter` and `query_items`).
fn filter_parse_error(error: board_core::filter::FilterParseError) -> ApiError {
    ApiError::with_details(
        board_protocol::ErrorCode::InvalidRequest,
        error.message,
        Some(serde_json::json!({ "position": error.position, "expected": error.expected })),
        false,
    )
}

/// A name the scope does not have: `invalid_request` with `details.field`
/// and `details.value` (`parse_filter` and `query_items`).
fn filter_resolve_error(error: board_core::filter::ResolveError) -> ApiError {
    ApiError::with_details(
        board_protocol::ErrorCode::InvalidRequest,
        error.message,
        Some(serde_json::json!({ "field": error.field, "value": error.value })),
        false,
    )
}

/// Counts serialized JSON bytes without allocating a buffer and aborts
/// immediately when `written` crosses `cap`.
struct ByteCounter {
    written: usize,
    cap: usize,
    exceeded: bool,
}

impl ByteCounter {
    fn new(cap: usize) -> Self {
        Self {
            written: 0,
            cap,
            exceeded: false,
        }
    }
}

impl std::io::Write for ByteCounter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(data.len());
        if next > self.cap {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "cap exceeded",
            ));
        }
        self.written = next;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn value<T: Serialize>(result: &T) -> Result<Value, ApiError> {
    serde_json::to_value(result)
        .map_err(|error| ApiError::internal(format!("response encoding failed: {error}")))
}

pub(crate) fn value_capped<T: Serialize>(result: &T) -> Result<Value, ApiError> {
    value_capped_with(result, limits::MAX_RPC_RESPONSE_BYTES)
}

fn value_capped_with<T: Serialize>(result: &T, cap: usize) -> Result<Value, ApiError> {
    let mut counter = ByteCounter::new(cap);
    if let Err(error) = serde_json::to_writer(&mut counter, result) {
        if counter.exceeded {
            return Err(ApiError::unavailable(
                "the reply exceeded the size ceiling; narrow the request scope",
                true,
            ));
        }
        return Err(ApiError::internal(format!(
            "response encoding failed: {error}"
        )));
    }
    value(result)
}

fn board_written(written: Written<board_store::BoardWithStatuses>) -> Result<Value, ApiError> {
    value(&BoardWritten {
        board: written.value.board,
        task_statuses: written.value.task_statuses,
        project_statuses: written.value.project_statuses,
        aliases: written.value.aliases,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn label_written(written: Written<board_core::Label>) -> Result<Value, ApiError> {
    value(&rpc::LabelWritten {
        label: written.value,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn wait_written(written: Written<board_store::WaitSet>) -> Result<Value, ApiError> {
    value(&ItemWritten {
        item: written.value.item,
        replaced_wait: written.value.replaced_wait,
        created: false,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
        mentions: board_core::MentionOutcome::default(),
        cleared_relation: None,
    })
}

fn item_written(written: Written<board_core::ItemCard>, created: bool) -> Result<Value, ApiError> {
    value(&ItemWritten {
        replaced_wait: None,
        item: written.value,
        created,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
        mentions: board_core::MentionOutcome::default(),
        cleared_relation: None,
    })
}

fn item_transition_written(
    written: Written<board_store::ItemTransition>,
) -> Result<Value, ApiError> {
    value(&ItemWritten {
        item: written.value.item,
        created: false,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
        mentions: board_core::MentionOutcome::default(),
        replaced_wait: None,
        cleared_relation: written.value.cleared_relation,
    })
}

fn item_board_written(written: Written<board_core::ItemBoardMoved>) -> Result<Value, ApiError> {
    value(&rpc::ItemBoardWritten {
        moved: written.value,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn item_updated_written(written: Written<board_store::ItemUpdated>) -> Result<Value, ApiError> {
    value(&ItemWritten {
        item: written.value.item,
        created: false,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
        mentions: written.value.mentions,
        replaced_wait: None,
        cleared_relation: None,
    })
}

fn comment_edit_result(written: Written<board_store::CommentEdited>) -> Result<Value, ApiError> {
    value(&rpc::CommentEditWritten {
        comment: written.value.comment,
        cursor: written.cursor,
        replayed: written.replayed,
        inbox_cursor: written.inbox_cursor,
        mentions: written.value.mentions,
    })
}

fn comment_delete_result(written: Written<board_store::CommentDeleted>) -> Result<Value, ApiError> {
    value(&rpc::CommentDeleteWritten {
        comment: written.value.comment,
        comment_count: written.value.comment_count,
        removed_attachments: written
            .value
            .removed_attachments
            .iter()
            .map(|attachment| attachment.id)
            .collect(),
        cursor: written.cursor,
        replayed: written.replayed,
    })
}

/// A request names a reaction this build knows; an unknown name is refused
/// (see `status_inputs`: requests are input).
fn known_reaction(name: board_core::ReactionName) -> Result<board_core::ReactionName, ApiError> {
    if name == board_core::ReactionName::Unknown {
        Err(ApiError::invalid_request(
            "name must be one of +1, -1, eyes, check, heart, tada, rocket, thinking",
        ))
    } else {
        Ok(name)
    }
}

/// A delete's result with the write time of its ledger row, if known.
struct DeleteAnswer<T> {
    value: T,
    created_at: Option<Timestamp>,
}

/// The write time of the ledger row at `cursor`. A first write wrote the
/// row at `ctx.now`. A writer replay reads the row by the path of
/// [`Board::lookup`]: scoped for a hosted agent. A row at another cursor,
/// a replaced row or a failed read gives no time.
async fn ledger_row_created_at(
    store: &dyn Store,
    ctx: &WriteCtx,
    hosted: bool,
    replayed: bool,
    cursor: Cursor,
) -> Option<Timestamp> {
    if !replayed {
        return Some(ctx.now);
    }
    let (identity, agent) = (ctx.idempotency.as_ref()?, ctx.actor.id()?);
    let row = if hosted {
        store.lookup_scoped_idempotency(ctx).await
    } else {
        store
            .lookup_idempotency(
                agent,
                &identity.key,
                &identity.method,
                &identity.fingerprint,
                ctx.now,
            )
            .await
    };
    row.ok()
        .flatten()
        .filter(|row| row.cursor == cursor)
        .map(|row| row.created_at)
}

fn restored<T: serde::de::DeserializeOwned>(stored: StoredResult) -> Result<Written<T>, ApiError> {
    let decoded = serde_json::from_value(stored.value).map_err(|_| {
        tracing::error!(error_class = "decode", "daemon.replay.decode_failed");
        ApiError::internal("stored result could not be decoded")
    })?;
    Ok(Written {
        erasure: stored.erasure,
        value: decoded,
        events: Vec::new(),
        cursor: stored.cursor,
        inbox_cursor: stored.inbox_cursor,
        replayed: true,
    })
}

/// The delete that a keyed replay finishes the erasures of.
#[derive(Debug, Clone, Copy)]
enum ReplayedDelete {
    /// The request named the comment, item, board or attachment by id.
    Named(board_store::ErasureSource),
    /// The request named the item or board by number, key or slug: the
    /// delete's own event names it.
    FromEvent(board_store::DeletedKind),
}

/// Runs one collector pass. Returns `true` if shutdown comes first.
async fn collect_or_shutdown(
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    attachments: &AttachmentService,
) -> bool {
    tokio::select! {
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow_and_update(),
        result = attachments.collect_garbage() => {
            if let Err(error) = result {
                tracing::warn!(error_class = ?error.code, "attachment.collector.failed");
            }
            false
        }
    }
}

/// Returns an error if the delete task stops before it returns a result.
fn unfinished_erase(what: &str, keyed: bool) -> ApiError {
    let (retry, next) = erase_retry(what, keyed);
    ApiError::unavailable(
        format!("the {what} delete did not finish its file erase; {next}"),
        retry,
    )
}

/// Returns the retry flag and guidance for an erase failure.
fn erase_retry(what: &str, keyed: bool) -> (bool, String) {
    if !keyed && what == "attachment" {
        (
            false,
            "the daemon tries again at its next collector pass".to_owned(),
        )
    } else if keyed || !matches!(what, "item" | "board") {
        (true, "retry the delete".to_owned())
    } else {
        (
            false,
            format!(
                "the daemon tries to erase it at its next collector pass; do not repeat the delete \
                 without an idempotency key, because the reference can now name another {what}"
            ),
        )
    }
}

/// Runs an erase pass before the delete or keyed replay answers.
/// The pass tries all pending erasures. Only records this delete owns can
/// block its answer. If `source` is `None`, run the pass without that check.
/// The caller uses a detached task. A dropped request does not stop it.
/// If an erasure for this delete stays pending, return `unavailable`.
/// The daemon tries again at startup and at each collector pass.
async fn erase_for_delete(
    #[cfg(feature = "test-support")] hooks: &crate::test_support::Hooks,
    service: &AttachmentService,
    tracked: Option<EraseGuard>,
    store: &dyn Store,
    source: Option<board_store::ErasureSource>,
    what: &str,
    keyed: bool,
) -> Result<(), ApiError> {
    let pending = !matches!(store.pending_blob_erasures().await.as_deref(), Ok([]));
    let pass = if tracked.is_some() && pending {
        #[cfg(feature = "test-support")]
        if let Some((entered, release)) = hooks.take_erase_start_hold() {
            let _ = entered.send(());
            let _ = release.await;
        }
        service.erase_pass().await
    } else {
        Ok(crate::attachments::EraseReport::default())
    };
    let refusal = match pass {
        Ok(report) if report.failed > 0 => {
            tracing::warn!(failed = report.failed, "attachment.erase.incomplete");
            None
        }
        Ok(_) => None,
        Err(ErasePassError::Owner(error) | ErasePassError::OwnerAfterRecords(error))
            if !error.retryable =>
        {
            Some(error)
        }
        Err(
            ErasePassError::Owner(error)
            | ErasePassError::OwnerAfterRecords(error)
            | ErasePassError::Records(error)
            | ErasePassError::Other(error),
        ) => {
            tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
            None
        }
    };
    let own = match source {
        Some(source) => store.delete_blob_erasures(source).await,
        None => Ok(Vec::new()),
    };
    match &own {
        Ok(own) if own.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                error_class = store_error_class(error),
                "attachment.erase.check_failed"
            );
        }
    }
    if let Some(error) = refusal {
        return Err(ApiError::unavailable(
            format!(
                "the {what} is deleted, but its file erase was refused: {}",
                error.message
            ),
            false,
        ));
    }
    let (retry, next) = erase_retry(what, keyed);
    let message = if own.is_ok() {
        format!(
            "the {what} is deleted, but a file that only it used could not be erased yet; {next}"
        )
    } else {
        format!("the {what} is deleted, but its file erase could not be checked; {next}")
    };
    Err(ApiError::unavailable(message, retry))
}

/// [`Board::replay_stored`]'s answer when the stored result is gone or
/// replaced, and a transport's answer when a keyed replay's last check
/// fails. Not retryable as it is (`details.read_first`): the client reads
/// the state first, because a resend could create again what a delete
/// removed.
pub fn stored_result_gone() -> ApiError {
    ApiError::read_first(
        "a delete committed while the reply was prepared, and the stored result is gone; \
         read the current state before you send this request again",
    )
}

/// A transport's answer when a delete or purge committed after a first-run
/// mutation's commit and before its reply was sent: the reply can hold the
/// removed text, so it is not sent. Not retryable as it is
/// (`details.read_first`): the change committed, and a resend could apply it
/// again or create again what the delete removed.
pub fn first_run_reply_withheld() -> ApiError {
    ApiError::read_first(
        "the change committed, but a delete committed before the reply was sent; \
         read the current state, and do not send this request again as it is",
    )
}

/// The error of a first-run `read_messages` whose messages are marked read
/// but whose reply is not released: `unavailable`, retryable, with
/// `details.reread_ids`. The same ids read the messages again.
pub fn first_run_messages_unreleased() -> ApiError {
    ApiError::with_details(
        board_protocol::ErrorCode::Unavailable,
        "the messages are marked read, but the reply was not released; \
         read the same ids again",
        Some(serde_json::json!({ "reread_ids": true })),
        true,
    )
}

fn claimed_written(
    written: Written<Option<board_store::ItemTransition>>,
) -> Result<Value, ApiError> {
    let cleared_relation = written
        .value
        .as_ref()
        .and_then(|transition| transition.cleared_relation.clone());
    value(&Claimed {
        task: written.value.map(|transition| transition.item),
        cleared_relation,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

const MILESTONE_METHODS: [&str; 6] = [
    "list_project_milestones",
    "create_project_milestone",
    "rename_project_milestone",
    "reorder_project_milestones",
    "delete_project_milestone",
    "set_task_milestone",
];
const MILESTONE_EVENTS: [&str; 4] = [
    "project_milestone_created",
    "project_milestone_renamed",
    "project_milestones_reordered",
    "project_milestone_deleted",
];
const MILESTONE_CONFLICTS: [&str; 4] = [
    "milestone_in_use",
    "milestone_limit",
    "milestone_order_changed",
    "task_project_changed",
];

fn milestone_written(written: Written<board_core::ProjectMilestone>) -> Result<Value, ApiError> {
    value(&rpc::ProjectMilestoneWritten {
        milestone: written.value,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn milestones_written(
    written: Written<Vec<board_core::ProjectMilestone>>,
) -> Result<Value, ApiError> {
    value(&rpc::ProjectMilestonesWritten {
        milestones: written.value,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn milestone_deleted(written: &Written<board_core::MilestoneId>) -> Result<Value, ApiError> {
    value(&rpc::ProjectMilestoneDeleted {
        milestone_id: written.value,
        cursor: written.cursor,
        inbox_cursor: written.inbox_cursor,
        replayed: written.replayed,
    })
}

fn favorite_ack(written: &Written<()>) -> Result<Value, ApiError> {
    value(&rpc::MutationAck {
        cursor: written.cursor,
        replayed: written.replayed,
        inbox_cursor: written.inbox_cursor,
    })
}

fn replay_result(method: &str, stored: StoredResult) -> Result<Value, ApiError> {
    if matches!(
        method,
        "send_message" | "read_messages" | "mark_read" | "set_settings" | "ack_inbox_hook"
    ) {
        let cursor = stored.cursor;
        let inbox_cursor = stored.inbox_cursor;
        let value = match method {
            "send_message" => {
                let sent: board_store::MessageSent = serde_json::from_value(stored.value)
                    .map_err(|_| ApiError::internal("stored message result invalid"))?;
                serde_json::json!({"thread":sent.thread,"ids":sent.ids,"cursor":cursor,"replayed":true})
            }
            "read_messages" => {
                serde_json::json!({"messages":stored.value,"cursor":cursor,"replayed":true})
            }
            "ack_inbox_hook" => {
                serde_json::json!({"through":stored.value,"cursor":cursor,"replayed":true})
            }
            "mark_read" => serde_json::json!({"ids":stored.value,"cursor":cursor,"replayed":true}),
            "set_settings" => {
                serde_json::json!({"settings":stored.value,"cursor":cursor,"replayed":true})
            }
            _ => return Err(ApiError::internal("unexpected inbox replay method")),
        };
        let mut value = value;
        if let Some(inbox_cursor) = inbox_cursor {
            value["inbox_cursor"] = serde_json::json!(inbox_cursor);
        }
        return Ok(value);
    }
    match method {
        "update_agent" | "repoint_fleet_channel" | "disable_agent" => {
            let written = restored::<Agent>(stored)?;
            value(&rpc::AgentWritten {
                agent: written.value,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "create_board" | "update_board" | "release_board_alias" | "join_board" => {
            let written = restored::<board_store::BoardWithStatuses>(stored)?;
            value(&BoardWritten {
                board: written.value.board,
                task_statuses: written.value.task_statuses,
                project_statuses: written.value.project_statuses,
                aliases: written.value.aliases,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "set_member_role" | "add_member" => {
            let written = restored::<board_core::BoardMember>(stored)?;
            value(&rpc::BoardMemberWritten {
                member: written.value,
                cursor: written.cursor,
                replayed: true,
            })
        }
        "create_label" | "update_label" => label_written(restored(stored)?),
        "create_project_milestone" | "rename_project_milestone" => {
            milestone_written(restored(stored)?)
        }
        "reorder_project_milestones" => milestones_written(restored(stored)?),
        "delete_project_milestone" => milestone_deleted(&restored(stored)?),
        "favorite" | "unfavorite" => favorite_ack(&restored(stored)?),
        "set_board_order" => value(&rpc::BoardOrderSaved {
            revision: restored(stored)?.value,
        }),
        "delete_label" | "leave_board" => {
            let written = restored::<()>(stored)?;
            value(&serde_json::json!({"cursor":written.cursor,"replayed":true}))
        }
        "remove_member" | "unwatch_board" | "purge_description_revisions" => {
            let written = restored::<()>(stored)?;
            value(&rpc::MutationAck {
                cursor: written.cursor,
                replayed: true,
                inbox_cursor: written.inbox_cursor,
            })
        }
        "watch_board" => {
            let written = restored::<board_core::BoardWatch>(stored)?;
            value(&rpc::BoardWatchWritten {
                watch: written.value,
                cursor: written.cursor,
                replayed: true,
                inbox_cursor: written.inbox_cursor,
            })
        }
        "delete_board" | "delete_item" => {
            let written = restored::<u64>(stored)?;
            value(&Deleted {
                deleted: written.value,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "create_status" | "update_status" => {
            let written = restored::<board_core::Status>(stored)?;
            value(&StatusWritten {
                status: written.value,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "reorder_statuses" => {
            let written = restored::<Vec<board_core::Status>>(stored)?;
            value(&StatusesWritten {
                statuses: written.value,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "delete_status" => {
            let written = restored::<u64>(stored)?;
            value(&StatusDeleted {
                moved: written.value,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
            })
        }
        "create_item" => {
            let written = restored::<board_store::ItemCreated>(stored)?;
            value(&ItemWritten {
                item: written.value.item,
                created: written.value.created,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
                mentions: written.value.mentions,
                replaced_wait: None,
                cleared_relation: None,
            })
        }
        "update_item" => {
            let written = restored::<board_store::ItemUpdated>(stored)?;
            value(&ItemWritten {
                item: written.value.item,
                created: false,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
                mentions: written.value.mentions,
                replaced_wait: None,
                cleared_relation: None,
            })
        }
        "move_item" | "claim_item" | "release_item" => {
            item_transition_written(restored::<board_store::ItemTransition>(stored)?)
        }
        "move_item_board" => item_board_written(restored::<board_core::ItemBoardMoved>(stored)?),
        "set_waiting" => wait_written(restored(stored)?),
        "set_owner"
        | "set_task_milestone"
        | "clear_waiting"
        | "reactivate_wait"
        | "add_subscribers"
        | "set_subscription_level"
        | "remove_subscribers"
        | "heartbeat_item" => item_written(restored(stored)?, false),
        "claim_next_task" | "claim_next_owned_task" => claimed_written(restored(stored)?),
        "mark_duplicate" => {
            let written = restored::<board_store::MarkDuplicateResult>(stored)?;
            value(&DuplicateWritten {
                item: written.value.item,
                canonical: written.value.canonical,
                repointed: written.value.repointed,
                not_repointed: written.value.not_repointed,
                subscribed: written.value.subscribed,
                not_subscribed: written.value.not_subscribed,
                cursor: written.cursor,
                replayed: true,
                inbox_cursor: written.inbox_cursor,
            })
        }
        "relate_items" => {
            let written = restored::<board_core::RelationRecord>(stored)?;
            value(&RelationWritten {
                relation: Some(written.value),
                cursor: written.cursor,
                replayed: true,
            })
        }
        "unrelate_items" => {
            let written = restored::<Option<board_core::RelationRecord>>(stored)?;
            value(&RelationWritten {
                relation: written.value,
                cursor: written.cursor,
                replayed: true,
            })
        }
        "add_comment" => {
            let written = restored::<board_store::CommentAdded>(stored)?;
            value(&CommentWritten {
                comment: written.value.comment,
                comment_count: written.value.comment_count,
                cursor: written.cursor,
                inbox_cursor: written.inbox_cursor,
                replayed: true,
                mentions: written.value.mentions,
            })
        }
        "edit_comment" => comment_edit_result(restored::<board_store::CommentEdited>(stored)?),
        "delete_comment" => comment_delete_result(restored::<board_store::CommentDeleted>(stored)?),
        "purge_comment_revisions" => {
            let written = restored::<u64>(stored)?;
            value(&rpc::RevisionsPurged {
                purged: written.value,
                cursor: written.cursor,
                replayed: true,
            })
        }
        "react" | "unreact" => {
            let written = restored::<Vec<board_core::ReactionSummary>>(stored)?;
            value(&rpc::ReactionsWritten {
                reactions: written.value,
                cursor: written.cursor,
                replayed: true,
            })
        }
        "resolve_thread" | "reopen_thread" => {
            let written = restored::<board_store::ThreadChanged>(stored)?;
            value(&rpc::ThreadWritten {
                root: Some(written.value.root),
                changed: written.value.changed,
                cursor: written.cursor,
                replayed: true,
                inbox_cursor: written.inbox_cursor,
            })
        }
        "answer_wait" => {
            let written = restored::<board_store::WaitAnswered>(stored)?;
            value(&rpc::AnswerWaitWritten {
                item: written.value.item,
                comment: written.value.comment,
                comment_count: written.value.comment_count,
                cursor: written.cursor,
                replayed: true,
                inbox_cursor: written.inbox_cursor,
            })
        }
        "delete_attachment" => {
            let written = restored::<board_core::Attachment>(stored)?;
            value(&AttachmentDeleted {
                attachment: written.value,
                cursor: written.cursor,
                replayed: true,
            })
        }
        _ => Err(ApiError::internal("unexpected stored result method")),
    }
}

fn enrich_agent_refs(value: &mut Value, presence: &PresenceRegistry, now: Timestamp) {
    let mut agent_ids = HashSet::new();
    board_core::visit_agent_refs_mut(value, |object| {
        if let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<AgentId>().ok())
        {
            agent_ids.insert(id);
        }
    });
    let ids = agent_ids.into_iter().collect::<Vec<_>>();
    let presences = presence
        .snapshot(&ids, now)
        .0
        .into_iter()
        .collect::<HashMap<_, _>>();
    board_core::visit_agent_refs_mut(value, |object| {
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<AgentId>().ok());
        if let Some(id) = id
            && let Some(agent_presence) = presences.get(&id)
            && let Ok(serialized) = serde_json::to_value(agent_presence)
        {
            object.insert("presence".to_owned(), serialized);
        }
    });
}

fn issue_token() -> (String, TokenDigest) {
    let bytes: [u8; 32] = rand::random();
    let token = format!(
        "bat_{}",
        data_encoding::BASE32_NOPAD
            .encode(&bytes)
            .to_ascii_lowercase()
    );
    let digest = TokenDigest::new(Sha256::digest(token.as_bytes()).into());
    (token, digest)
}

/// Refuses a write by a human identity when a caller session is reported.
pub fn reject_human_session(kind: AgentKind, session: Option<&str>) -> Result<(), ApiError> {
    if kind == AgentKind::Human && session.is_some_and(board_core::is_valid_client_session) {
        return Err(ApiError::session_write_refused(
            "only a non-human agent or a human outside an agent session may write; ask your lead",
        ));
    }
    Ok(())
}

fn admin_required() -> ApiError {
    ApiError::with_details(
        board_protocol::ErrorCode::Forbidden,
        "this agent change requires the local administrator",
        Some(serde_json::json!({"reason":"admin_required"})),
        false,
    )
}

/// The write-time token guard (ARCHITECTURE §9): refuses
/// a request that would store an agent token in any of its stored text
/// fields, before any store call, for every caller (the local administrator
/// too). It logs the method and the field path only, never the text.
fn refuse_token_text(method: &str, body: &RequestBody) -> Result<(), ApiError> {
    let mut found = None;
    body.visit_stored_text(&mut |path, text| {
        // Whitespace at the ends is never part of a token, and a field
        // whose check trims it can hold any amount of it.
        if found.is_none() && board_core::holds_token(text.trim()) {
            found = Some(path);
        }
    });
    found.map_or(Ok(()), |field| {
        Err(token_refused(method, &field.to_string()))
    })
}

/// The refusal of a token in caller text, with its log event.
pub(crate) fn token_refused(method: &str, field: &str) -> ApiError {
    tracing::warn!(method, field, "write.token_refused");
    ApiError::token_in_text(field)
}

fn log_session_mismatch(agent: AgentId, method: &str, session: &str, expected: &str) {
    if expected != session {
        let expected_session = if board_core::is_valid_client_session(expected) {
            expected
        } else {
            "<redacted>"
        };
        tracing::warn!(
            actor = %agent,
            method,
            client_session = %session,
            expected_session = %expected_session,
            "actor.session_mismatch"
        );
    }
}

/// Refuses exec channels whose `env` names `FLEET_*`, `CLAUDE_*` or
/// `BOARD_DATABASE_*` variables in a new registration or update (the
/// orchestrator's decision): boardd never passes them; naming one is a
/// mistake to report, not to drop without a word.
fn refuse_scrubbed_env(
    channels: &[board_core::DeliveryChannelRegistration],
) -> Result<(), ApiError> {
    let names: Vec<&str> = channels
        .iter()
        .flat_map(board_core::delivery::scrubbed_env_names)
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    Err(ApiError::invalid_request(format!(
        "exec channel env names {}: boardd never passes FLEET_* or CLAUDE_* variables (or \
         BOARD_DATABASE_* ones) to a delivery process; remove them (give a relay fleet \
         settings in a wrapper script)",
        names.join(", ")
    )))
}

fn event_board_selectors(boards: &[BoardRef]) -> Result<impl Iterator<Item = &BoardRef>, ApiError> {
    if boards.len() > limits::MAX_UNIFIED_BOARDS {
        return Err(ApiError::invalid_request(format!(
            "at most {} event board selectors are allowed",
            limits::MAX_UNIFIED_BOARDS,
        )));
    }
    let mut seen = HashSet::with_capacity(boards.len());
    Ok(boards.iter().filter(move |board| seen.insert(*board)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use board_store::{Store, StoreError};
    use board_store_sqlite::SqliteStore;

    use super::*;

    #[tokio::test]
    async fn writer_stop_suppresses_only_stop_errors() {
        use board_store_sqlite::test_support::{CommitFault, set_commit_fault};

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("board.db")).unwrap();
        let cases = [
            (StoreError::Unauthorized, false),
            (StoreError::NotFound { what: "agent" }, false),
            (
                StoreError::Conflict(board_core::ConflictReason::ItemDone),
                false,
            ),
            (
                StoreError::Forbidden(board_store::ForbiddenReason::WaitTargetOnly),
                false,
            ),
            (StoreError::LocalAdminRequired, false),
            (StoreError::Invalid(String::new()), false),
            (StoreError::TokenInText { field: "title" }, false),
            (StoreError::SnapshotRequired, false),
            (StoreError::Unavailable(String::new()), true),
            (StoreError::WriteOutcomeUnknown, true),
            (StoreError::SchemaMismatch(String::new()), false),
            (StoreError::Unsupported("operation"), false),
            (StoreError::QueryBudget(String::new()), false),
            (StoreError::QueryBusy(String::new()), false),
            (StoreError::Internal(String::new()), false),
        ];
        for stopped in [false, true] {
            if stopped {
                set_commit_fault(&store, CommitFault::OpenTransaction);
                assert_eq!(
                    store.maintain_deliveries(Timestamp::now()).await,
                    Err(StoreError::WriteOutcomeUnknown)
                );
            }
            assert_eq!(*store.writer_stop().unwrap().borrow(), stopped);
            for (error, is_stop_error) in &cases {
                assert_eq!(
                    is_stopped_write(&store, error),
                    stopped && *is_stop_error,
                    "{error:?}, stopped={stopped}"
                );
            }
        }
    }

    #[test]
    fn schema_mismatch_maps_to_non_retryable_unavailable() {
        let err = StoreError::SchemaMismatch("mismatch".into());
        assert_eq!(store_error_class(&err), "schema_mismatch");
        let mapped = map_store_error(err);
        assert_eq!(mapped.code, board_protocol::ErrorCode::Unavailable);
        assert!(!mapped.retryable);
    }

    /// `query_items`' `today` is the daemon's UTC
    /// date or one day before or after it; anything else is refused, and no
    /// `today` means the UTC date. The bounds hold at both ends of a UTC day.
    #[test]
    fn query_today_is_the_utc_date_or_one_day_around_it() {
        let date = |raw: &str| board_core::DueDate::parse(raw).unwrap();
        let day = date("2026-11-16").days() * 86_400_000;
        for now in [Timestamp(day), Timestamp(day + 86_399_999)] {
            assert_eq!(query_today(None, now).unwrap(), date("2026-11-16"));
            for near in ["2026-11-15", "2026-11-16", "2026-11-17"] {
                assert_eq!(query_today(Some(date(near)), now).unwrap(), date(near));
            }
            for far in ["2026-11-14", "2026-11-18", "1970-01-01", "9999-12-31"] {
                let error = query_today(Some(date(far)), now).unwrap_err();
                assert_eq!(
                    error.code,
                    board_protocol::ErrorCode::InvalidRequest,
                    "{far}"
                );
            }
        }
    }

    /// The shape of a stopped query names fields, operators and groupings
    /// only: filter values, a label group's name and a
    /// free-form field's key are untrusted text and never reach the log.
    #[test]
    fn a_query_stop_logs_names_and_never_values() {
        use board_core::filter::{Condition, FilterExpr, FilterField, FilterOp, GroupBy, Term};
        let condition = |field, key: Option<&str>, op, values: &[&str]| Condition {
            field,
            key: key.map(str::to_owned),
            op,
            values: values.iter().map(|value| (*value).to_owned()).collect(),
        };
        let expr = FilterExpr {
            all: vec![
                Term::Condition(condition(
                    FilterField::Owner,
                    None,
                    FilterOp::Is,
                    &["@secret-agent"],
                )),
                Term::Any {
                    any: vec![
                        condition(
                            FilterField::Title,
                            None,
                            FilterOp::Contains,
                            &["hidden title"],
                        ),
                        condition(
                            FilterField::Label,
                            None,
                            FilterOp::AnyOf,
                            &["private-label"],
                        ),
                    ],
                },
                Term::Condition(condition(
                    FilterField::Field,
                    Some("secret-key"),
                    FilterOp::Is,
                    &["secret-value"],
                )),
                Term::Condition(condition(
                    FilterField::Priority,
                    None,
                    FilterOp::AtLeast,
                    &["high"],
                )),
            ],
        };
        let filter = QueryShape::filter(&expr);
        assert_eq!(
            filter,
            "owner:is,title:contains|label:any_of,field:is,priority:at_least"
        );
        let grouping = QueryShape::grouping(&GroupBy::LabelGroup("secret-group".to_owned()));
        assert_eq!(grouping, "label_group");
        for secret in [
            "secret-agent",
            "hidden title",
            "private-label",
            "secret-key",
            "secret-value",
            "high",
            "secret-group",
        ] {
            assert!(!filter.contains(secret), "{secret} reached the shape");
            assert!(!grouping.contains(secret), "{secret} reached the shape");
        }
    }

    /// The stop log writes at most one line in each interval, and the next
    /// line counts the stops it skipped.
    #[test]
    fn the_stop_log_is_rate_limited_and_counts_what_it_skips() {
        let limit = StopLogLimit::new();
        // The clock starts at 1 ms: 0 means "no line yet".
        assert_eq!(limit.permit(1), Some(0), "the first stop writes a line");
        assert_eq!(limit.permit(2), None);
        assert_eq!(limit.permit(STOP_LOG_INTERVAL_MS), None);
        assert_eq!(limit.permit(STOP_LOG_INTERVAL_MS + 1), Some(2));
        assert_eq!(limit.permit(STOP_LOG_INTERVAL_MS + 2), None);
        assert_eq!(limit.permit(3 * STOP_LOG_INTERVAL_MS), Some(1));
    }

    fn metadata() -> DaemonMeta {
        DaemonMeta {
            version: "test".to_owned(),
            build: "test-build".to_owned(),
            pid: 1,
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        }
    }

    #[test]
    fn event_selectors_resolve_each_normalized_slug_once() {
        let boards = ["Team", "team"].map(|slug| slug.parse().unwrap());
        assert_eq!(super::event_board_selectors(&boards).unwrap().count(), 1);
    }

    /// #174 Table S, S3: a store `Unavailable` in `events_after` (the read
    /// of every event stream page and of the stdio wake) never carries the
    /// store's own text to the client, and stays retryable.
    #[tokio::test]
    async fn events_after_unavailable_has_a_fixed_text() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(Arc::clone(&store), metadata());
        // `events_after` needs an agent (the event streams read as one).
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(0),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        store
            .register_agent(
                &admin,
                NewAgent {
                    name: board_core::AgentName::parse("reader").unwrap(),
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new(Sha256::digest(b"bat_reader").into()),
            )
            .await
            .unwrap();
        let reader = board.authenticate("bat_reader").await.unwrap();
        let marker = "sqlite-diagnostic-marker-9c1e";
        for budgeted in [true, false] {
            crate::test_support::fail_next_events_after(
                &board,
                StoreError::Unavailable(format!("database is locked: {marker}")),
            );
            let body: Request = serde_json::from_value(serde_json::json!({
                "method": "events_after",
                "params": {
                    "after": board_core::Cursor::start(store.store_id()),
                    "limit": 1,
                    "budgeted": budgeted,
                },
            }))
            .unwrap();
            let error = board.dispatch(body, &reader.actor()).await.unwrap_err();
            let wire = serde_json::to_string(&error).unwrap();
            assert!(
                !wire.contains(marker),
                "the store's text reached the wire: {wire}"
            );
            assert_eq!(error.code, board_protocol::ErrorCode::Unavailable, "{wire}");
            assert!(error.retryable, "{wire}");
        }
    }

    /// A credential authenticated before a rotation or a disable is no longer
    /// valid afterwards, so the HTTP layer refuses to answer under it.
    #[tokio::test]
    async fn still_valid_rejects_a_credential_revoked_after_authentication() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(Arc::clone(&store), metadata());
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(0),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let digest = |token: &str| TokenDigest::new(Sha256::digest(token.as_bytes()).into());
        let mut ids = Vec::new();
        for name in ["rotated", "disabled"] {
            let agent = store
                .register_agent(
                    &admin,
                    NewAgent {
                        name: board_core::AgentName::parse(name).unwrap(),
                        parent: None,
                        ttl_secs: None,
                        kind: AgentKind::Agent,
                        display_name: None,
                        harness: None,
                        harness_ref: None,
                        delivery_channels: Vec::new(),
                    },
                    digest(&format!("bat_{name}")),
                )
                .await
                .unwrap()
                .value;
            ids.push(agent.id);
        }

        let rotated = board.authenticate("bat_rotated").await.unwrap();
        let disabled = board.authenticate("bat_disabled").await.unwrap();
        board.still_valid(&rotated).await.unwrap();
        board.still_valid(&disabled).await.unwrap();

        store
            .rotate_agent_token(&admin, ids[0], digest("bat_rotated_2"))
            .await
            .unwrap();
        store.disable_agent(&admin, ids[1]).await.unwrap();

        for auth in [&rotated, &disabled] {
            let error = board.still_valid(auth).await.unwrap_err();
            assert_eq!(error.code, board_protocol::ErrorCode::Unauthorized);
        }
    }

    /// A disable that the store refuses with `Unsupported` ends known: the
    /// agent's credential flags clear and its token stays valid.
    #[tokio::test]
    async fn a_disable_refused_as_unsupported_leaves_the_credential_state_known() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(Arc::clone(&store), metadata());
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(0),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        store
            .register_agent(
                &admin,
                NewAgent {
                    name: board_core::AgentName::parse("kept").unwrap(),
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new(Sha256::digest(b"bat_kept").into()),
            )
            .await
            .unwrap();
        let kept = board.authenticate("bat_kept").await.unwrap();
        crate::test_support::refuse_next_credential_change_with(
            &board,
            StoreError::Unsupported("cancel agent deliveries"),
        );
        let request: Request = serde_json::from_value(serde_json::json!({
            "method": "disable_agent",
            "params": { "agent": "kept" },
        }))
        .unwrap();
        let error = board
            .dispatch(request, &ActorRef::LocalAdmin)
            .await
            .unwrap_err();
        assert_eq!(error.code, board_protocol::ErrorCode::Unsupported);
        assert!(
            !*kept.revoked.borrow(),
            "the refused disable left a flag set"
        );
        board.still_valid(&kept).await.unwrap();
        crate::test_support::refuse_next_credential_change_with(
            &board,
            StoreError::SchemaMismatch("schema version changed".into()),
        );
        let request2: Request = serde_json::from_value(serde_json::json!({
            "method": "disable_agent",
            "params": { "agent": "kept" },
        }))
        .unwrap();
        let error2 = board
            .dispatch(request2, &ActorRef::LocalAdmin)
            .await
            .unwrap_err();
        assert_eq!(error2.code, board_protocol::ErrorCode::Unavailable);
        assert!(!error2.retryable);
        assert!(
            !*kept.revoked.borrow(),
            "the schema-refused disable left a flag set"
        );
        board.still_valid(&kept).await.unwrap();
    }

    /// Two rotations finishing out of commit order must not revoke the newer
    /// token: revocation follows the committed state, per credential.
    #[tokio::test]
    async fn late_revocation_never_trips_the_current_token() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(Arc::clone(&store), metadata());
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(0),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let digest = |token: &str| TokenDigest::new(Sha256::digest(token.as_bytes()).into());
        let agent = store
            .register_agent(
                &admin,
                NewAgent {
                    name: board_core::AgentName::parse("rotating").unwrap(),
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                digest("bat_first"),
            )
            .await
            .unwrap()
            .value;
        let first = board.authenticate("bat_first").await.unwrap();
        store
            .rotate_agent_token(&admin, agent.id, digest("bat_second"))
            .await
            .unwrap();
        let second = board.authenticate("bat_second").await.unwrap();

        // The revocation of the first rotation runs late, after the second
        // token is already current and in use.
        board.revoke_stale(agent.id).await.unwrap();
        board.revoke_stale(agent.id).await.unwrap();
        assert!(*first.revoked.borrow(), "the replaced token is revoked");
        assert!(!*second.revoked.borrow(), "the current token stays live");
        board.still_valid(&second).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn last_seen_updates_once_per_minute_without_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        let store = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(store.clone(), metadata());
        let (token, digest) = issue_token();
        let registered = store
            .register_agent(
                &WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    now: Timestamp(0),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                NewAgent {
                    name: board_core::AgentName::parse("telemetry").unwrap(),
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                digest,
            )
            .await
            .unwrap();
        let first = board.authenticate(&token).await.unwrap();
        let seen = first.agent.last_seen_at.unwrap();
        assert!(seen.0 > 0);
        assert_eq!(
            board.authenticate(&token).await.unwrap().agent.last_seen_at,
            Some(seen)
        );
        {
            let mut identities = board.identities.lock().unwrap();
            identities.get_mut(&registered.value.id).unwrap().last_touch =
                Instant::now().checked_sub(Duration::from_secs(61));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
        let refreshed = board.authenticate(&token).await.unwrap();
        assert!(refreshed.agent.last_seen_at.unwrap() > seen);
        assert_eq!(store.head().await.unwrap(), registered.cursor);
        drop(board);
        Arc::try_unwrap(store).unwrap().close().await.unwrap();
    }

    /// A store error that is a permanent gap answers `unsupported` (HTTP 501,
    /// not retryable, reason `store_unsupported`); a transient store error
    /// answers a retryable `unavailable`.
    #[tokio::test]
    async fn a_permanent_store_gap_answers_unsupported_and_a_transient_one_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || SqliteStore::open(&path))
                .await
                .unwrap()
                .unwrap(),
        );
        let board = Board::new(Arc::clone(&store), metadata());
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(0),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        store
            .register_agent(
                &admin,
                NewAgent {
                    name: board_core::AgentName::parse("reader").unwrap(),
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new(Sha256::digest(b"bat_reader").into()),
            )
            .await
            .unwrap();
        let reader = board.authenticate("bat_reader").await.unwrap();
        let cases = [
            (
                StoreError::Unsupported("item queries"),
                board_protocol::ErrorCode::Unsupported,
                501,
                false,
                Some("store_unsupported"),
            ),
            (
                StoreError::Unavailable("database is locked".to_owned()),
                board_protocol::ErrorCode::Unavailable,
                503,
                true,
                None,
            ),
        ];
        for (store_error, code, status, retryable, reason) in cases {
            crate::test_support::fail_next_events_after(&board, store_error);
            let body: Request = serde_json::from_value(serde_json::json!({
                "method": "events_after",
                "params": {
                    "after": board_core::Cursor::start(store.store_id()),
                    "limit": 1,
                    "budgeted": false,
                },
            }))
            .unwrap();
            let error = board.dispatch(body, &reader.actor()).await.unwrap_err();
            let wire = serde_json::to_string(&error).unwrap();
            assert_eq!(error.code, code, "{wire}");
            assert_eq!(error.code.http_status(), status, "{wire}");
            assert_eq!(error.retryable, retryable, "{wire}");
            assert_eq!(
                error.details.as_ref().and_then(|d| d["reason"].as_str()),
                reason,
                "{wire}"
            );
            if reason.is_some() {
                assert_eq!(error.message, "item queries is not supported by this store");
            }
        }
    }

    #[test]
    fn activity_me_requires_a_viewer() {
        assert_eq!(
            activity_source("me", None).err().map(|error| error.code),
            Some(board_protocol::ErrorCode::Forbidden)
        );
    }

    #[test]
    fn store_errors_keep_protocol_codes_and_conflict_details() {
        let cases = [
            (
                StoreError::Unauthorized,
                board_protocol::ErrorCode::Unauthorized,
            ),
            (
                StoreError::NotFound { what: "item" },
                board_protocol::ErrorCode::NotFound,
            ),
            (
                StoreError::Invalid("bad input".to_owned()),
                board_protocol::ErrorCode::InvalidRequest,
            ),
            (
                StoreError::SnapshotRequired,
                board_protocol::ErrorCode::SnapshotRequired,
            ),
            (
                StoreError::Unavailable("writer closed".to_owned()),
                board_protocol::ErrorCode::Unavailable,
            ),
            (
                StoreError::Unsupported("wiki pages"),
                board_protocol::ErrorCode::Unsupported,
            ),
        ];
        for (store_error, expected_code) in cases {
            assert_eq!(map_store_error(store_error).code, expected_code);
        }

        let conflict =
            map_store_error(StoreError::Conflict(board_core::ConflictReason::LastStatus));
        assert_eq!(conflict.code, board_protocol::ErrorCode::Conflict);
        assert_eq!(
            conflict.conflict_reason(),
            Some(board_core::ConflictReason::LastStatus)
        );
    }

    #[test]
    fn value_capped_rejects_over_eight_mib_without_building_value() {
        let big = "a".repeat(limits::MAX_RPC_RESPONSE_BYTES);
        // JSON quotes add 2 bytes -> strictly over MAX_RPC_RESPONSE_BYTES.
        let err = value_capped(&big).expect_err("payload over 8 MiB must be refused");
        assert_eq!(err.code, board_protocol::ErrorCode::Unavailable);
        assert!(err.retryable, "oversized read reply must be retryable");

        let exact = "a".repeat(limits::MAX_RPC_RESPONSE_BYTES - 2);
        let ok = value_capped(&exact).expect("payload at exact 8 MiB ceiling must succeed");
        assert!(ok.is_string());
    }

    #[test]
    fn unread_cache_rejects_stale_fill_when_concurrent_event_commits() {
        let (inbox_tx, inbox_rx) = tokio::sync::broadcast::channel(16);
        let (_event_tx, event_rx) = tokio::sync::broadcast::channel(16);
        let cache = UnreadCache::new(
            board_store::InboxFeed::new(inbox_rx),
            board_store::EventFeed::new(event_rx),
        );
        let agent = AgentId::new();
        let initial_gen = cache.generation();
        cache.set_if_gen(agent, 2, initial_gen);
        assert_eq!(cache.get(agent), Some(2));

        // Reader captures generation before a slow store read.
        let read_gen = cache.generation();
        // A concurrent commit publishes an inbox event before set_if_gen runs.
        let _ = inbox_tx.send(Arc::new(board_core::InboxEvent {
            recipient: agent,
            seq: board_core::Seq(1),
            tag: board_core::EventTag(1),
            at: Timestamp(1),
            redacted: false,
            body: board_core::InboxEventBody::DeliveryFailed {
                channel: String::new(),
                batch: String::new(),
                message_ids: Vec::new(),
            },
        }));

        // Stale fill from the overlapping read is rejected atomically.
        cache.set_if_gen(agent, 2, read_gen);
        assert_eq!(
            cache.get(agent),
            None,
            "stale fill must not overwrite a concurrent commit"
        );

        // Fresh read after the commit caches cleanly.
        let next_gen = cache.generation();
        assert_ne!(next_gen, read_gen);
        cache.set_if_gen(agent, 3, next_gen);
        assert_eq!(cache.get(agent), Some(3));
    }

    #[test]
    fn unread_cache_bounds_drain_and_bypasses_cache_on_overflow() {
        let total = UNREAD_FEED_DRAIN_CAP * 2 + 8;
        let (inbox_tx, inbox_rx) = tokio::sync::broadcast::channel(total + 16);
        let (_event_tx, event_rx) = tokio::sync::broadcast::channel(16);
        let cache = UnreadCache::new(
            board_store::InboxFeed::new(inbox_rx),
            board_store::EventFeed::new(event_rx),
        );
        let agent = AgentId::new();
        let g0 = cache.generation();
        cache.set_if_gen(agent, 1, g0);
        assert_eq!(cache.get(agent), Some(1));

        // Fill more than two bounded drain caps of events.
        for i in 1..=total {
            let seq = u64::try_from(i).unwrap_or(0);
            let _ = inbox_tx.send(Arc::new(board_core::InboxEvent {
                recipient: agent,
                seq: board_core::Seq(seq),
                tag: board_core::EventTag(1),
                at: Timestamp(1),
                redacted: false,
                body: board_core::InboxEventBody::DeliveryFailed {
                    channel: String::new(),
                    batch: String::new(),
                    message_ids: Vec::new(),
                },
            }));
        }

        // First drain hits cap (256 drained, 264 left): cache cleared.
        let g1 = cache.generation();
        // Second drain hits cap again (256 drained, 8 left): refuses to cache 99.
        cache.set_if_gen(agent, 99, g1);
        // Third drain empties the remaining 8 events and returns None.
        assert_eq!(cache.get(agent), None);
        // Now caught up: next read caches cleanly.
        let g2 = cache.generation();
        cache.set_if_gen(agent, 7, g2);
        assert_eq!(cache.get(agent), Some(7));
    }
}
