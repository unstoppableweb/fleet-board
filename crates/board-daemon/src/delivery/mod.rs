//! Durable delivery worker. Request handlers enqueue probes; only this pool does I/O.

mod channels;
mod process;
#[cfg(test)]
mod tests;

pub use channels::{Attempt, DeliveryChannel, ExecChannel, FleetChannel, WebhookChannel};

use board_core::{
    AgentId, AgentRef, DeliveryChannelRegistration, DeliveryContent, DeliveryFailureReason,
    DeliveryPayload, Timestamp, Topic,
};
use board_protocol::{
    ApiError,
    delivery::{TestDeliveryOutcome, TestDeliveryResult},
};
use board_store::{
    BATCH_FAILING_LIMIT_MS, ChannelProbe, DeliveryBatch, DeliveryOutcome, ItemVisibility, Store,
    StoreError, VisibilityScope, WAIT_BACKOFF_CAP_MS,
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::Instant,
};

/// Daemon-only security configuration for worker transports.
#[derive(Debug, Clone)]
pub struct DeliveryConfig {
    /// Canonical `BOARD_HOME` used to load per-agent secret references.
    pub home: PathBuf,
    /// Explicit opt-in to non-loopback webhook targets over HTTPS.
    pub allow_remote_https: bool,
    /// Resolved executable used by fleet delivery, if one was found.
    pub fleet_bin: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct DeliveryCounts {
    held: AtomicU64,
    unresolved: AtomicU64,
}

impl DeliveryCounts {
    pub(crate) fn snapshot(&self) -> (u64, u64) {
        (
            self.held.load(Ordering::Relaxed),
            self.unresolved.load(Ordering::Relaxed),
        )
    }
}

/// How long `test_delivery` waits for its probe. A probe that could not
/// finish by then does not start, so it never runs after its caller stopped
/// waiting (the client waits a little longer than this).
pub(crate) const PROBE_DEADLINE: Duration = Duration::from_secs(140);

#[derive(Debug)]
pub(crate) struct Probe {
    /// Who asked: re-checked when the probe starts, since it may wait.
    pub requester: board_core::ActorRef,
    /// When the requester stops waiting (`PROBE_DEADLINE` after it asked).
    pub deadline: tokio::time::Instant,
    pub agent: AgentRef,
    pub channel: board_core::DeliveryChannel,
    pub session: String,
    /// Resolved fleet executable for this fleet test, if available.
    pub fleet_bin: Option<String>,
    /// The result, or the retryable `unavailable` error when the channel is
    /// busy ([`busy`]).
    pub reply: oneshot::Sender<Result<TestDeliveryResult, ApiError>>,
}

/// The answer to a `test_delivery` probe whose channel the worker does not
/// admit now: a job of the channel runs, a child of an earlier one is not
/// reaped, or the reservation cap is reached.
fn busy() -> ApiError {
    ApiError::unavailable("the channel is busy; retry later", true)
}

#[derive(Debug)]
struct Transports {
    webhook: WebhookChannel,
    // One shared fleet adapter, so what it learns about the installed `fleet`
    // (whether it has send options) outlives a single attempt.
    fleet: Arc<FleetChannel>,
}

/// A backstop over a whole attempt: DNS and secret loading as well as the
/// HTTP connection, and fleet's CLI round trips. Each channel enforces the
/// registration's timeout itself; this adds the post-exit output drain (which
/// must not turn a finished exec relay into a retry) and a margin.
fn attempt_timeout(registration: &DeliveryChannelRegistration) -> Duration {
    Duration::from_secs(u64::from(registration.timeout_secs()))
        + process::DRAIN_GRACE
        + Duration::from_secs(1)
}

fn remaining(
    registration: &DeliveryChannelRegistration,
    job: Option<&channels::FleetJob<'_>>,
    now: tokio::time::Instant,
) -> Duration {
    match (registration, job) {
        (DeliveryChannelRegistration::Fleet { .. }, Some(job)) => {
            (job.deadline + process::DRAIN_GRACE + Duration::from_secs(1))
                .saturating_duration_since(now)
        }
        _ => attempt_timeout(registration),
    }
}

/// One attempt of a payload that holds no comment text (a channel probe).
/// A stale handoff returns [`Attempt::Wait`] so the probe records no failure.
/// `Err`: a child of the attempt is not reaped within the bound, so the
/// probe records nothing ([`Halt::Unreaped`]).
#[expect(
    clippy::too_many_arguments,
    reason = "a probe uses the same transport inputs and check as a batch"
)]
async fn attempt(
    webhook: &WebhookChannel,
    fleet: &channels::FleetJob<'_>,
    registration: &DeliveryChannelRegistration,
    channel_id: &str,
    agent: &AgentRef,
    payload: &DeliveryPayload,
    key: &str,
    check: &SendCheck<'_>,
) -> Result<Attempt, process::Overdue> {
    attempt_checked(
        &ExecChannel::real(),
        webhook,
        fleet,
        registration,
        channel_id,
        agent,
        payload,
        key,
        None,
        check,
    )
    .await
    .or_else(|halt| match halt {
        Halt::Stale => Ok(Attempt::Wait),
        Halt::Unreaped(overdue) => Err(overdue),
    })
}

/// Why an attempt has no outcome to record.
#[derive(Debug)]
enum Halt {
    /// The handoff check refused some or all of the payload.
    Stale,
    /// A child that the attempt dropped was not reaped within
    /// [`process::REAP_BOUND`]. The worker records nothing (a batch stays in
    /// flight, and the store's reclaim of its lease decides its outcome), and
    /// the job hands the reaps to the scheduler, which keeps the channel
    /// `Held` until they are confirmed ([`Reservations`]): the channel is
    /// admitted again only after the reap, so no job can overlap that child.
    Unreaped(process::Overdue),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendStop {
    Stale,
    Timeout,
}

impl SendStop {
    fn preflight(self) -> Attempt {
        match self {
            Self::Stale => Attempt::Wait,
            Self::Timeout => Attempt::retry(channels::failure(DeliveryFailureReason::Timeout)),
        }
    }
}

/// One attempt, or why it has no outcome to record ([`Halt`]).
///
/// The attempt runs inside a reap scope ([`process::REAP_SCOPE`]): a child
/// that the backstop's cut drops is killed, and its reap joins the scope.
/// The worker waits for those reaps before it returns an outcome, so the
/// caller records a retry only after every child of the attempt is reaped.
/// A cut after a child was spawned is `maybe_started` (the child may have
/// delivered); a cut before any spawn stays `timeout`.
#[expect(
    clippy::too_many_arguments,
    reason = "one attempt needs the transports, the batch fields and the check"
)]
async fn attempt_checked(
    exec: &ExecChannel,
    webhook: &WebhookChannel,
    fleet: &channels::FleetJob<'_>,
    registration: &DeliveryChannelRegistration,
    channel_id: &str,
    agent: &AgentRef,
    payload: &DeliveryPayload,
    key: &str,
    mention_source: Option<&str>,
    check: &SendCheck<'_>,
) -> Result<Attempt, Halt> {
    if registration.validate().is_err() {
        return Ok(Attempt::refused());
    }
    let timeout = remaining(registration, Some(fleet), tokio::time::Instant::now());
    #[cfg(test)]
    let timeout = if process::seams().hold_attempt_timeout {
        Duration::MAX
    } else {
        timeout
    };
    let run = async {
        match registration {
            DeliveryChannelRegistration::Unknown => Ok(Attempt::refused()),
            // A process channel checks right before the start, and again
            // after it, right before it writes the payload.
            DeliveryChannelRegistration::Exec { .. } => {
                #[cfg(test)]
                check.hold(PauseAt::BeforeTheCheck).await;
                check.current()?;
                #[cfg(test)]
                check.hold(PauseAt::AfterTheCheck).await;
                exec.deliver_checked(registration, agent, payload, check)
                    .await
            }
            DeliveryChannelRegistration::Webhook { .. } => {
                webhook
                    .deliver_checked(registration, agent, payload, key, check)
                    .await
            }
            // The fleet channel checks right before each `send` (its
            // older-fleet fallback runs `session show` first).
            DeliveryChannelRegistration::Fleet { .. } => {
                fleet
                    .deliver_checked(registration, channel_id, payload, mention_source, check)
                    .await
            }
        }
    };
    let scope = Arc::new(process::ReapScope::default());
    let cut = process::REAP_SCOPE
        .scope(Arc::clone(&scope), async move {
            // The attempt's future drops here, inside the scope, also when
            // the backstop cuts it, so a dropped child's reap joins it.
            tokio::time::timeout(timeout, run).await
        })
        .await;
    if let Err(overdue) = scope.settle().await {
        tracing::error!(channel = channel_id, "delivery.reap_overdue");
        return Err(Halt::Unreaped(overdue));
    }
    match cut {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(SendStop::Stale)) => Err(Halt::Stale),
        Ok(Err(SendStop::Timeout)) => Ok(Attempt::retry(channels::failure(
            DeliveryFailureReason::Timeout,
        ))),
        Err(_) => Ok(Attempt::retry(channels::failure(if scope.spawned() {
            DeliveryFailureReason::MaybeStarted
        } else {
            DeliveryFailureReason::Timeout
        }))),
    }
}

const DECISION_BUDGET: Duration = Duration::from_secs(5);

async fn preparation<T>(hosted: bool, read: impl Future<Output = T>) -> Option<T> {
    if !hosted {
        return Some(read.await);
    }
    let by = tokio::time::Instant::now() + DECISION_BUDGET;
    let result = tokio::time::timeout_at(by, read).await.ok()?;
    (tokio::time::Instant::now() < by).then_some(result)
}

fn hosted_deadline(
    store: &dyn Store,
    channel: &board_core::DeliveryChannel,
    job: &channels::FleetJob<'_>,
) -> Option<Instant> {
    store
        .admin_grants_only()
        .then(|| match channel.registration {
            DeliveryChannelRegistration::Fleet { .. } => job.deadline,
            _ => {
                Instant::now() + Duration::from_secs(u64::from(channel.registration.timeout_secs()))
            }
        })
}

/// One synchronous decision permits one start, pipe write or HTTP frame.
pub(crate) struct SendCheck<'a> {
    /// `None`: the payload holds no comment text (a channel probe).
    store: Option<Arc<dyn Store>>,
    generation: u64,
    /// The receiver's disable epoch and the value the worker noted before
    /// its store check. A changed epoch makes the attempt stale.
    disable: Option<(&'a Hold, u64)>,
    /// When the receiver's credential expires: from then on, nothing is sent.
    expires_at: Option<Timestamp>,
    /// Hosted mode: the recipient's grants and the boards of the payload's
    /// items, watched since before the attempt read its item names and its
    /// comment preview. An end of any of them makes the attempt stale.
    reads: Option<Arc<board_store::ReadWatch>>,
    hosted_deadline: Option<Instant>,
    shutdown: Option<&'a watch::Receiver<bool>>,
    pause: Option<&'a SendPause>,
}

impl SendCheck<'_> {
    pub(crate) const ALWAYS: SendCheck<'static> = SendCheck {
        store: None,
        generation: 0,
        disable: None,
        expires_at: None,
        reads: None,
        hosted_deadline: None,
        shutdown: None,
        pause: None,
    };

    fn current(&self) -> Result<(), SendStop> {
        if self.shutdown.is_some_and(|shutdown| *shutdown.borrow()) {
            return Err(SendStop::Stale);
        }
        self.payload(self.disable, None)
    }

    fn payload(
        &self,
        disable: Option<(&Hold, u64)>,
        command: Option<Instant>,
    ) -> Result<(), SendStop> {
        let current = self
            .store
            .as_ref()
            .is_none_or(|store| store.redaction_generation().started == self.generation)
            && disable
                .is_none_or(|(hold, noted)| hold.epochs().epoch.load(Ordering::SeqCst) == noted)
            && self.expires_at.is_none_or(|at| Timestamp::now() < at)
            && self.reads.as_ref().is_none_or(|watch| watch.is_open());
        if let Some(by) = self.hosted_deadline
            && Instant::now() >= command.map_or(by, |end| end.min(by))
        {
            return Err(SendStop::Timeout);
        }
        current.then_some(()).ok_or(SendStop::Stale)
    }

    /// The webhook runs the payload check when the transport polls the body.
    /// The check keeps its agent's registry entry while it is alive.
    fn owned(&self) -> impl Fn() -> Result<(), SendStop> + Send + Sync + 'static + use<> {
        let disable = self
            .disable
            .map(|(hold, noted)| (hold.registry.hold(hold.agent), noted));
        let check = SendCheck {
            store: self.store.clone(),
            generation: self.generation,
            disable: None,
            expires_at: self.expires_at,
            reads: self.reads.clone(),
            hosted_deadline: self.hosted_deadline,
            shutdown: None,
            pause: None,
        };
        move || check.payload(disable.as_ref().map(|(hold, noted)| (hold, *noted)), None)
    }

    /// The pause's hold for the webhook body, when it holds there: the body
    /// reports it and waits on it in its first poll.
    pub(crate) fn body_hold(&self) -> Option<(oneshot::Sender<()>, oneshot::Receiver<()>)> {
        self.pause
            .filter(|pause| pause.at == PauseAt::AtTheBody)
            .and_then(|pause| pause.slot.lock().ok().and_then(|mut slot| slot.take()))
    }

    #[cfg(test)]
    async fn hold(&self, at: PauseAt) {
        let probe = process::seams().probe_pause;
        if let Some(pause) = self.pause.or(probe.as_deref())
            && pause.at == at
        {
            pause.hold().await;
        }
    }
}

/// The disable epochs of the agents, kept in memory by the daemon. A disable
/// raises its agent's epoch, and marks it pending, before its store commit;
/// it ends pending when the store call returns. An `update_agent` channel
/// removal or replacement raises the same epoch and holds it pending until
/// its store call returns. The delivery worker notes
/// the epoch, once no disable is pending, before it reads the agent's state
/// in the store, and [`SendCheck`] compares it at each hand-off: so a disable
/// that commits after that read is seen there, with no await. A restart
/// loses the epochs; the store's own check (a disable cancels the agent's
/// deliveries in its transaction) covers a disable committed before it.
/// An agent's entry stays in the registry while a hold on it is alive.
#[derive(Debug, Clone, Default)]
pub(crate) struct Disables(Arc<std::sync::Mutex<HashMap<AgentId, Arc<Epochs>>>>);

/// One agent's disable state: the epoch that the send check reads with no
/// lock, and the same state on a watch channel for a worker that waits.
#[derive(Debug)]
struct Epochs {
    epoch: Arc<AtomicU64>,
    state: watch::Sender<DisableState>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DisableState {
    epoch: u64,
    pending: usize,
}

impl Epochs {
    /// Raises the epoch, and adds `pending` disables in flight.
    fn raise(&self, pending: usize) {
        self.state.send_modify(|state| {
            state.epoch += 1;
            state.pending += pending;
            self.epoch.store(state.epoch, Ordering::SeqCst);
        });
    }
}

impl Disables {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<AgentId, Arc<Epochs>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn hold(&self, agent: AgentId) -> Hold {
        let epochs = Arc::clone(self.entries().entry(agent).or_insert_with(|| {
            Arc::new(Epochs {
                epoch: Arc::default(),
                state: watch::channel(DisableState::default()).0,
            })
        }));
        Hold {
            registry: self.clone(),
            agent,
            epochs: Some(epochs),
        }
    }

    /// The agent's epochs, for the worker.
    fn watch(&self, agent: AgentId, shutdown: watch::Receiver<bool>) -> EpochWatch {
        let hold = self.hold(agent);
        let state = hold.epochs().state.subscribe();
        EpochWatch {
            hold,
            state,
            shutdown,
        }
    }

    pub(crate) fn live_agents(&self) -> Vec<AgentId> {
        self.entries().keys().copied().collect()
    }

    /// Starts one disable or channel removal or replacement of `agent`, before
    /// its store call. Drop the guard when the store call returns, committed or not.
    pub(crate) fn begin(&self, agent: AgentId) -> DisableGuard {
        let hold = self.hold(agent);
        hold.epochs().raise(1);
        DisableGuard(hold)
    }

    /// Raises the epoch of `agent` if its registry entry is held.
    pub(crate) fn raise(&self, agent: AgentId) {
        if let Some(epochs) = self.entries().get(&agent) {
            epochs.raise(0);
        }
    }

    /// How many agents have an entry.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries().len()
    }
}

/// A hold on one agent's entry. The entry leaves the registry with its
/// last hold; holds are made and dropped under the registry's lock.
#[derive(Debug)]
struct Hold {
    registry: Disables,
    agent: AgentId,
    epochs: Option<Arc<Epochs>>,
}

impl Hold {
    fn epochs(&self) -> &Epochs {
        self.epochs
            .as_deref()
            .unwrap_or_else(|| unreachable!("a live hold owns its epochs"))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut entries = self.registry.entries();
        drop(self.epochs.take());
        if entries
            .get(&self.agent)
            .is_some_and(|epochs| Arc::strong_count(epochs) == 1)
        {
            entries.remove(&self.agent);
        }
    }
}

/// A worker's view of one agent's epochs.
#[derive(Debug)]
struct EpochWatch {
    hold: Hold,
    state: watch::Receiver<DisableState>,
    shutdown: watch::Receiver<bool>,
}

impl EpochWatch {
    /// The agent's epoch once no disable is pending, or `None` on shutdown.
    async fn settled(&mut self) -> Option<u64> {
        tokio::select! {
            biased;
            _ = self.shutdown.wait_for(|stopping| *stopping) => None,
            state = self.state.wait_for(|state| state.pending == 0) => {
                state.ok().map(|state| state.epoch)
            }
        }
    }
}

/// One disable in flight ([`Disables::begin`]).
#[derive(Debug)]
pub(crate) struct DisableGuard(Hold);

impl Drop for DisableGuard {
    fn drop(&mut self) {
        self.0
            .epochs()
            .state
            .send_modify(|state| state.pending = state.pending.saturating_sub(1));
    }
}

/// Where a test's [`SendPause`] holds an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseAt {
    #[cfg(test)]
    BeforeEpoch,
    #[cfg(test)]
    Redaction,
    #[cfg(test)]
    Reload,
    #[cfg(test)]
    Scope,
    /// Right before the check that runs before the transport starts.
    #[cfg(test)]
    BeforeTheCheck,
    /// After that check: the time that a connect or a process start takes,
    /// before the transport takes the payload.
    #[cfg(test)]
    AfterTheCheck,
    /// In the webhook body's first poll, before its check: hyper polls the
    /// body only once it has a connection (after the connect and a TLS
    /// handshake).
    AtTheBody,
}

/// A test's hold on a delivery at its send, used once: it reports that the
/// send is due and waits for the test to let it go. `None` in production.
#[derive(Debug)]
pub(crate) struct SendPause {
    slot: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    at: PauseAt,
    /// A second hold, used once: in a stale retry's gate, after the channel
    /// lookup and before the claim check.
    retry: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl SendPause {
    /// The pause right before the check, the receiver that hears when the
    /// send is due, and the sender that lets it go.
    #[cfg(test)]
    pub(crate) fn new() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::at(PauseAt::BeforeTheCheck)
    }

    /// [`Self::new`], with the hold after the check: a stand-in for the
    /// transport's start, before it takes the payload.
    #[cfg(test)]
    pub(crate) fn after_the_check() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::at(PauseAt::AfterTheCheck)
    }

    /// [`Self::new`], with the hold in the webhook body's first poll, after
    /// the connect and before the body's own check.
    #[cfg(test)]
    pub(crate) fn at_the_body() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::at(PauseAt::AtTheBody)
    }

    #[cfg(test)]
    fn at(at: PauseAt) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (due, due_receiver) = oneshot::channel();
        let (resume, resume_receiver) = oneshot::channel();
        (
            Self {
                slot: std::sync::Mutex::new(Some((due, resume_receiver))),
                at,
                retry: std::sync::Mutex::new(None),
            },
            due_receiver,
            resume,
        )
    }

    /// Arms the hold in a stale retry's gate: the receiver hears when the
    /// retry's channel lookup is done, and the sender lets it go.
    #[cfg(test)]
    pub(crate) fn hold_the_retry(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (due, due_receiver) = oneshot::channel();
        let (resume, resume_receiver) = oneshot::channel();
        if let Ok(mut slot) = self.retry.lock() {
            *slot = Some((due, resume_receiver));
        }
        (due_receiver, resume)
    }

    #[cfg(test)]
    async fn hold(&self) {
        Self::take_and_hold(&self.slot).await;
    }

    async fn hold_retry(&self) {
        Self::take_and_hold(&self.retry).await;
    }

    async fn take_and_hold(
        slot: &std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    ) {
        let taken = slot.lock().ok().and_then(|mut slot| slot.take());
        if let Some((due, resume)) = taken {
            let _ = due.send(());
            let _ = resume.await;
        }
    }
}

fn retry_delay(attempt: u32) -> Duration {
    let cap = 1000_u64
        .saturating_mul(
            1_u64
                .checked_shl(attempt.saturating_sub(1).min(20))
                .unwrap_or(u64::MAX),
        )
        .min(300_000);
    Duration::from_millis(rand::random_range(0..=cap))
}

struct PreparedAttempt {
    generation: u64,
    epoch: u64,
    expires_at: Option<Timestamp>,
    reads: Option<Arc<board_store::ReadWatch>>,
    mention_source: Option<board_core::CommentBody>,
}

/// One claimed batch: its attempts and its outcome. `Some`: a child of the
/// channel is not reaped within the bound, so nothing is recorded and the
/// scheduler keeps the channel `Held` until the reaps end.
#[expect(
    clippy::too_many_arguments,
    reason = "one batch needs the transports, the generation, the receiver epoch and a test pause"
)]
async fn deliver_batch(
    store: Arc<dyn Store>,
    exec: ExecChannel,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    mut batch: DeliveryBatch,
    mut generation: u64,
    mut epochs: EpochWatch,
    pause: Option<Arc<SendPause>>,
) -> Option<process::Overdue> {
    let hosted = store.admin_grants_only();
    if hosted && *epochs.shutdown.borrow() {
        return None;
    }
    let fleet = match start_job(&fleet, &batch.channel.registration).await {
        Ok(Ok(job)) => job,
        Ok(Err(attempt)) => {
            finish_batch(store.as_ref(), &batch, attempt).await;
            return None;
        }
        Err(overdue) => return Some(overdue),
    };
    // Restart the lease clock now, or stop if the batch was reclaimed,
    // finished or cancelled since the claim, so it is never sent twice.
    if !store
        .renew_delivery(&batch, Timestamp::now())
        .await
        .unwrap_or(false)
    {
        return None;
    }
    if batch.failing_ms >= u64::try_from(BATCH_FAILING_LIMIT_MS).unwrap_or(u64::MAX) {
        let _ = store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp::now())
            .await;
        return None;
    }
    match settle_pending_repoint(
        store.as_ref(),
        &fleet,
        batch.agent.id,
        &mut batch.channel,
        hosted.then_some(&epochs.shutdown),
    )
    .await
    {
        RepointSettlement::Stale => return None,
        RepointSettlement::Deferred(attempt) => {
            finish_batch(store.as_ref(), &batch, attempt).await;
            return None;
        }
        RepointSettlement::Unreaped(overdue) => return Some(overdue),
        RepointSettlement::Ready(Some(session)) => batch.payload.session = session,
        RepointSettlement::Ready(None) => {}
    }
    let mut prepare = async |batch: &mut DeliveryBatch,
                             epochs: &mut EpochWatch,
                             previous: Option<PreparedAttempt>| {
        #[cfg(test)]
        if let Some(pause) = &pause
            && pause.at == PauseAt::BeforeEpoch
        {
            pause.hold().await;
        }
        let retry = previous.is_some();
        let store = store.as_ref();
        let (epoch, expires_at) = if let Some(previous) = previous {
            let epoch = if let Some(watch) = previous.reads {
                tokio::select! {
                    biased;
                    _ = epochs.shutdown.wait_for(|stopping| *stopping) => return None,
                    _ = watch.revoked() => {}
                }
                Some(epochs.settled().await?)
            } else {
                None
            };
            (epoch, previous.expires_at)
        } else {
            let epoch = epochs.settled().await?;
            let receiver = store
                .get_agent(&board_core::AgentLookup::Id(batch.agent.id))
                .await
                .ok()?;
            if receiver.state != board_core::AgentState::Active
                || (hosted
                    && !receiver.delivery_channels.iter().any(|channel| {
                        channel.id == batch.channel.id
                            && channel.registration == batch.channel.registration
                            && channel.pending_session.is_none()
                    }))
                || !store.delivery_is_current(batch).await.ok()?
            {
                return None;
            }
            (Some(epoch), receiver.expires_at)
        };
        while store.redaction_generation().started != generation {
            #[cfg(test)]
            if let Some(pause) = &pause
                && pause.at == PauseAt::Redaction
            {
                pause.hold().await;
            }
            generation = crate::hub::settled_generation(store).await;
            #[cfg(test)]
            if let Some(pause) = &pause
                && pause.at == PauseAt::Reload
            {
                pause.hold().await;
            }
            match store.delivery_batch(&batch.channel.id, &batch.key).await {
                Ok(Some(stored))
                    if stored.channel.id == batch.channel.id
                        && stored.key == batch.key
                        && stored.attempt == batch.attempt
                        && stored.agent.id == batch.agent.id
                        && stored.payload.agent.id == batch.agent.id =>
                {
                    let session = std::mem::take(&mut batch.payload.session);
                    batch.payload = stored.payload;
                    batch.payload.session = session;
                }
                Ok(Some(_) | None) | Err(_) => return None,
            }
        }
        // In hosted mode, register a watch on the recipient's grants and
        // the payload's items before reading item names and the comment
        // preview. The attempt becomes stale if a grant ends. If the
        // recipient reads the source board, the attempt becomes stale
        // when a watched item leaves that board or is deleted there.
        let reads = if store.admin_grants_only() {
            #[cfg(test)]
            if let Some(pause) = &pause
                && pause.at == PauseAt::Scope
            {
                pause.hold().await;
            }
            let mut items: Vec<_> = batch
                .payload
                .messages
                .iter()
                .filter_map(|message| message.reference.as_ref()?.item)
                .collect();
            items.sort_unstable();
            items.dedup();
            let scope =
                VisibilityScope::hosted(batch.agent.id, Vec::new(), ItemVisibility::Items(items));
            let Ok(watch) = store.watch_visibility(scope).await else {
                return None;
            };
            let payload = batch.payload.clone();
            let content = batch.channel.registration.content();
            match store
                .scope_delivery_items(batch.agent.id, payload, content)
                .await
            {
                Ok(payload) => batch.payload = payload,
                Err(_) => return None,
            }
            Some(watch)
        } else {
            None
        };
        let mention_source = if matches!(
            batch.channel.registration,
            DeliveryChannelRegistration::Fleet {
                content: DeliveryContent::Summary,
                format_json: false,
                ..
            }
        ) && let Some((_, comment)) =
            batch.payload.newest_summary_comment(Topic::Mentioned)
        {
            // Hosted mode reads the body only through the recipient's
            // current grant on the comment's board.
            if reads.is_some() {
                store
                    .get_comment_for_member(comment, batch.agent.id)
                    .await
                    .ok()
                    .filter(|comment| !comment.is_deleted() && !comment.redacted)
                    .map(|comment| comment.body)
            } else {
                store.get_live_comment_body(comment).await.ok().flatten()
            }
        } else {
            None
        };
        let epoch = match epoch {
            Some(epoch) => epoch,
            None => epochs.settled().await?,
        };
        if !store.renew_delivery(batch, Timestamp::now()).await.ok()?
            || (retry && !current_destination(store, batch, pause.as_deref()).await)
        {
            return None;
        }
        Some(PreparedAttempt {
            generation,
            epoch,
            expires_at,
            reads,
            mention_source,
        })
    };
    let mut previous = None;
    let result = loop {
        let Some(prepared) = preparation(hosted, prepare(&mut batch, &mut epochs, previous)).await
        else {
            break Attempt::Wait;
        };
        let prepared = prepared?;
        let expires_at = prepared.expires_at;
        // An expired receiver gets nothing more. The expiry sweep cancels
        // its deliveries in its disable transaction, but only when it runs:
        // from `expires_at` on, this check and the send check stop it first.
        if expires_at.is_some_and(|at| Timestamp::now() >= at) {
            return None;
        }
        let check = SendCheck {
            store: Some(Arc::clone(&store)),
            generation: prepared.generation,
            disable: Some((&epochs.hold, prepared.epoch)),
            expires_at,
            reads: prepared.reads.clone(),
            hosted_deadline: hosted_deadline(store.as_ref(), &batch.channel, &fleet),
            shutdown: hosted.then_some(&epochs.shutdown),
            pause: pause.as_deref(),
        };
        match attempt_checked(
            &exec,
            &webhook,
            &fleet,
            &batch.channel.registration,
            &batch.channel.id,
            &batch.agent,
            &batch.payload,
            &batch.key,
            prepared
                .mention_source
                .as_ref()
                .map(board_core::CommentBody::as_str),
            &check,
        )
        .await
        {
            Ok(result) => break result,
            Err(Halt::Stale) => previous = Some(prepared),
            // A child is not reaped: record nothing (no retry can overlap it).
            Err(Halt::Unreaped(overdue)) => return Some(overdue),
        }
    };
    finish_batch(store.as_ref(), &batch, result).await;
    None
}

async fn finish_batch(store: &dyn Store, batch: &DeliveryBatch, result: Attempt) {
    let now = Timestamp::now();
    let failure = result.failure().cloned();
    let outcome = match result {
        Attempt::Delivered => DeliveryOutcome::Delivered,
        Attempt::Dead(_) => DeliveryOutcome::Dead,
        Attempt::Retry { retry_after, .. } => {
            let delay = retry_delay(batch.attempt).max(retry_after.unwrap_or_default());
            let delay = i64::try_from(delay.as_millis()).unwrap_or(300_000);
            DeliveryOutcome::Retry {
                next_at: Timestamp(now.0.saturating_add(delay)),
            }
        }
        Attempt::Wait => {
            let cap = Duration::from_millis(u64::try_from(WAIT_BACKOFF_CAP_MS).unwrap_or(u64::MAX));
            let delay = retry_delay(batch.attempt).min(cap);
            let delay = i64::try_from(delay.as_millis()).unwrap_or(WAIT_BACKOFF_CAP_MS);
            DeliveryOutcome::Wait {
                next_at: Timestamp(now.0.saturating_add(delay)),
            }
        }
    };
    if store
        .finish_delivery_with_failure(batch, outcome, failure, now)
        .await
        .is_err()
    {
        // The durable in-flight lease is reclaimed later or on restart. Do not
        // log store error text, which can contain registration parameters.
        tracing::error!(channel = batch.channel.id, "delivery.record.failed");
    }
}

async fn current_destination(
    store: &dyn Store,
    batch: &DeliveryBatch,
    pause: Option<&SendPause>,
) -> bool {
    let unchanged = latest_delivery_channel(store, batch.agent.id, &batch.channel.id)
        .await
        .is_some_and(|latest| {
            (!store.admin_grants_only()
                || matches!(
                    latest.state,
                    board_core::DeliveryChannelState::Ok
                        | board_core::DeliveryChannelState::Retrying
                ))
                && latest.registration == batch.channel.registration
                && latest.pending_session.is_none()
        });
    if let Some(pause) = pause {
        pause.hold_retry().await;
    }
    unchanged && store.delivery_is_current(batch).await.unwrap_or(false)
}

enum RepointSettlement {
    Deferred(Attempt),
    /// The persisted channel is current; a successful repoint supplies the
    /// session that should also be written into the frozen payload.
    Ready(Option<String>),
    /// The channel changed again or the store could not confirm settlement.
    Stale,
    /// A lookup's child is not reaped within the bound: nothing is settled
    /// or sent, the repoint stays pending, and the channel goes `Held`.
    Unreaped(process::Overdue),
}

async fn start_job<'a>(
    fleet: &'a FleetChannel,
    registration: &DeliveryChannelRegistration,
) -> Result<Result<channels::FleetJob<'a>, Attempt>, process::Overdue> {
    if !matches!(registration, DeliveryChannelRegistration::Fleet { .. }) {
        return Ok(fleet.start_job(registration).await);
    }
    preflight(
        channels::FLEET_COMMAND_TIMEOUT,
        fleet.start_job(registration),
    )
    .await
}

async fn preflight<T>(
    timeout: Duration,
    command: impl Future<Output = Result<T, Attempt>>,
) -> Result<Result<T, Attempt>, process::Overdue> {
    let backstop = timeout + process::DRAIN_GRACE + Duration::from_secs(1);
    let scope = Arc::new(process::ReapScope::default());
    let result = process::REAP_SCOPE
        .scope(Arc::clone(&scope), tokio::time::timeout(backstop, command))
        .await;
    if let Err(overdue) = scope.settle().await {
        tracing::error!("delivery.reap_overdue");
        return Err(overdue);
    }
    Ok(result.unwrap_or_else(|_| {
        Err(Attempt::retry(channels::failure(
            DeliveryFailureReason::Timeout,
        )))
    }))
}

async fn lookup(
    fleet: &channels::FleetJob<'_>,
    registration: &DeliveryChannelRegistration,
    session: &str,
    shutdown: Option<&watch::Receiver<bool>>,
) -> Result<Option<(String, String)>, RepointSettlement> {
    if shutdown.is_some_and(|stopping| *stopping.borrow()) {
        return Err(RepointSettlement::Stale);
    }
    preflight(
        FleetChannel::lookup_timeout(),
        fleet.show_session_scope(registration, session),
    )
    .await
    .map_err(RepointSettlement::Unreaped)?
    .map_err(RepointSettlement::Deferred)
}

async fn latest_delivery_channel(
    store: &dyn Store,
    agent_id: AgentId,
    channel_id: &str,
) -> Option<board_core::DeliveryChannel> {
    let agent = store
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await
        .ok()?;
    if agent.state != board_core::AgentState::Active {
        return None;
    }
    agent
        .delivery_channels
        .into_iter()
        .find(|channel| channel.id == channel_id)
}

fn accepted_repoint_since(
    channel: &board_core::DeliveryChannel,
    previous_session: Option<&str>,
) -> Option<String> {
    if channel.pending_session.is_some() || channel.repoint_refused.is_some() {
        return None;
    }
    let DeliveryChannelRegistration::Fleet { session, .. } = &channel.registration else {
        return None;
    };
    (previous_session != Some(session.as_str())).then(|| session.clone())
}

/// Verifies and settles a pending fleet session before sending a batch or
/// recovery probe. If a prior attempt already settled the request, refreshes
/// the batch channel from durable agent state so a retry never restores stale
/// `pending_session` data.
async fn settle_pending_repoint(
    store: &dyn Store,
    fleet: &channels::FleetJob<'_>,
    agent_id: AgentId,
    channel: &mut board_core::DeliveryChannel,
    shutdown: Option<&watch::Receiver<bool>>,
) -> RepointSettlement {
    let Some(pending) = channel.pending_session.clone() else {
        return RepointSettlement::Ready(None);
    };
    let previous_session = match &channel.registration {
        DeliveryChannelRegistration::Fleet { session, .. } => Some(session.clone()),
        _ => None,
    };
    let Some(latest) = latest_delivery_channel(store, agent_id, &channel.id).await else {
        return RepointSettlement::Stale;
    };
    if latest.pending_session.as_deref() != Some(&pending) {
        if latest.pending_session.is_some() {
            return RepointSettlement::Stale;
        }
        let accepted = accepted_repoint_since(&latest, previous_session.as_deref());
        *channel = latest;
        return RepointSettlement::Ready(accepted);
    }
    *channel = latest;
    let DeliveryChannelRegistration::Fleet {
        session: current, ..
    } = &channel.registration
    else {
        return RepointSettlement::Stale;
    };
    let current = current.clone();
    let lookups = async {
        Ok::<_, RepointSettlement>((
            lookup(fleet, &channel.registration, &current, shutdown).await?,
            lookup(fleet, &channel.registration, &pending, shutdown).await?,
        ))
    };
    let (current_scope, pending_scope) = match lookups.await {
        Ok(found) => found,
        Err(other) => return other,
    };
    let refusal = match (current_scope, pending_scope) {
        (Some(current), Some(next)) if current == next => None,
        (Some(_), Some(_)) => Some(board_core::RepointRefusedReason::OtherWorktree),
        _ => Some(board_core::RepointRefusedReason::SessionUnknown),
    };
    let settled = match refusal {
        Some(reason) => {
            store
                .refuse_fleet_repoint(
                    agent_id,
                    channel.id.clone(),
                    pending.clone(),
                    reason,
                    Timestamp::now(),
                )
                .await
        }
        None => {
            store
                .accept_fleet_repoint(
                    agent_id,
                    channel.id.clone(),
                    pending.clone(),
                    Timestamp::now(),
                )
                .await
        }
    };
    let settled = match settled {
        Ok(true) => true,
        Ok(false) => false,
        Err(_) => {
            tracing::error!(channel = channel.id, "delivery.repoint.settle.failed");
            false
        }
    };
    if !settled {
        let Some(latest) = latest_delivery_channel(store, agent_id, &channel.id).await else {
            return RepointSettlement::Stale;
        };
        if latest.pending_session.is_some() {
            return RepointSettlement::Stale;
        }
        let accepted = accepted_repoint_since(&latest, previous_session.as_deref());
        *channel = latest;
        return RepointSettlement::Ready(accepted);
    }
    let Some(latest) = latest_delivery_channel(store, agent_id, &channel.id).await else {
        return RepointSettlement::Stale;
    };
    if latest.pending_session.is_some() {
        return RepointSettlement::Stale;
    }
    let accepted = accepted_repoint_since(&latest, previous_session.as_deref());
    *channel = latest;
    RepointSettlement::Ready(accepted)
}

/// Whether the probe's requester may still act: a token rotated, revoked or
/// disabled while the probe waited for its channel must not run it.
async fn requester_still_valid(store: &dyn Store, requester: &board_core::ActorRef) -> bool {
    if requester.is_local_admin() {
        return true;
    }
    let board_core::ActorRef::Agent {
        agent,
        token_digest,
    } = requester
    else {
        return false;
    };
    #[cfg(test)]
    if let Some(pause) = process::seams().credential_read {
        let gate = pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((ready, resume)) = gate {
            let _ = ready.send(());
            let _ = resume.await;
        }
    }
    store
        .agent_by_token(token_digest)
        .await
        .ok()
        .flatten()
        .is_some_and(|current| {
            current.id == agent.id
                && current.state == board_core::AgentState::Active
                && current.expires_at.is_none_or(|at| Timestamp::now() < at)
        })
}

/// Whether a manual probe can no longer run in time: its caller stopped
/// waiting, or the whole attempt (its backstop, not just the channel's
/// timeout) and a reap past it ([`process::REAP_BOUND`]) cannot end before
/// the caller's deadline.
fn too_late(probe: &Probe, job: Option<&channels::FleetJob<'_>>) -> bool {
    let now = tokio::time::Instant::now();
    #[cfg(test)]
    let now = process::seams().probe_now.unwrap_or(now)
        + Duration::from_millis(process::seams().probe_elapsed.load(Ordering::Relaxed));
    let limit = remaining(&probe.channel.registration, job, now) + process::REAP_BOUND;
    probe.reply.is_closed() || now + limit > probe.deadline
}

/// The test pause before a late answer that reads the cursor, that is, of a
/// probe whose caller still waits: taken once (tests).
#[cfg(test)]
async fn late_answer_pause(probe: &Probe) {
    if probe.reply.is_closed() {
        return;
    }
    let pause = process::seams().late_answer.and_then(|gap| {
        gap.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    });
    if let Some((paused, go)) = pause {
        let _ = paused.send(());
        let _ = go.await;
    }
}

/// A late probe answers retrying only while its caller waits and the store can supply a cursor.
async fn answer_late(store: &Arc<dyn Store>, probe: Probe) {
    #[cfg(test)]
    late_answer_pause(&probe).await;
    if !probe.reply.is_closed()
        && let Ok(cursor) = store.head().await
    {
        let fleet_bin = if matches!(
            &probe.channel.registration,
            DeliveryChannelRegistration::Fleet { .. }
        ) {
            probe.fleet_bin
        } else {
            None
        };
        let _ = probe.reply.send(Ok(TestDeliveryResult {
            channel: probe.channel.id,
            outcome: TestDeliveryOutcome::Retrying,
            cursor,
            replayed: false,
            fleet_bin,
            failure: None,
        }));
    }
}

/// One `test_delivery` probe. `Some`: a child of the attempt is not reaped
/// within the bound (as [`deliver_batch`]).
async fn deliver_probe(
    store: Arc<dyn Store>,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    probe: Probe,
    mut epochs: EpochWatch,
) -> Option<process::Overdue> {
    if store.admin_grants_only() && (*epochs.shutdown.borrow() || too_late(&probe, None)) {
        answer_late(&store, probe).await;
        return None;
    }
    let fleet = match start_job(&fleet, &probe.channel.registration).await {
        Ok(job) => job,
        Err(overdue) => {
            answer_late(&store, probe).await;
            return Some(overdue);
        }
    };
    let late = || match &fleet {
        Ok(job) => too_late(&probe, Some(job)),
        Err(_) => probe.reply.is_closed() || tokio::time::Instant::now() >= probe.deadline,
    };
    let epoch = if late() {
        None
    } else {
        preparation(store.admin_grants_only(), epochs.settled())
            .await
            .flatten()
    };
    let Some(epoch) = epoch else {
        answer_late(&store, probe).await;
        return None;
    };
    let mut payload =
        DeliveryPayload::test(probe.agent.clone(), probe.channel.registration.content());
    payload.session.clone_from(&probe.session);
    let key = format!("test-{}", rand::random::<u64>());
    let receiver = if requester_still_valid(store.as_ref(), &probe.requester).await {
        store
            .get_agent(&board_core::AgentLookup::Id(probe.agent.id))
            .await
            .ok()
            .filter(|agent| {
                agent.state == board_core::AgentState::Active
                    && agent.expires_at.is_none_or(|at| Timestamp::now() < at)
                    && agent.delivery_channels.iter().any(|channel| {
                        channel.id == probe.channel.id
                            && channel.registration == probe.channel.registration
                            && (!store.admin_grants_only() || channel.pending_session.is_none())
                    })
            })
    } else {
        None
    };
    if receiver.is_some() && late() {
        answer_late(&store, probe).await;
        return None;
    }
    let mut overdue = None;
    let transport = if let (Some(receiver), Ok(job)) = (&receiver, &fleet) {
        let check = SendCheck {
            store: None,
            generation: 0,
            disable: Some((&epochs.hold, epoch)),
            expires_at: receiver.expires_at,
            reads: None,
            hosted_deadline: hosted_deadline(store.as_ref(), &probe.channel, job),
            shutdown: store.admin_grants_only().then_some(&epochs.shutdown),
            pause: None,
        };
        match attempt(
            &webhook,
            job,
            &probe.channel.registration,
            &probe.channel.id,
            &probe.agent,
            &payload,
            &key,
            &check,
        )
        .await
        {
            Ok(result) => Some(result),
            Err(reaps) => {
                overdue = Some(reaps);
                None
            }
        }
    } else {
        receiver.and(fleet.err())
    };
    let mut outcome = match &transport {
        Some(Attempt::Delivered) => TestDeliveryOutcome::Delivered,
        Some(Attempt::Retry { .. } | Attempt::Wait) => TestDeliveryOutcome::Retrying,
        // A child is not reaped: `retrying` with no failure,
        // and nothing is recorded.
        None if overdue.is_some() => TestDeliveryOutcome::Retrying,
        // A stale requester or channel runs nothing: dead, with no failure to record.
        Some(Attempt::Dead(_)) | None => TestDeliveryOutcome::Dead,
    };
    let failure = transport.as_ref().and_then(Attempt::failure).cloned();
    if let Some(failure) = &failure
        && store
            .delivery_probe_failed(
                probe.agent.id,
                &probe.channel.id,
                failure.clone(),
                Timestamp::now(),
            )
            .await
            .is_err()
    {
        tracing::error!(channel = probe.channel.id, "delivery.record.failed");
    }
    if outcome == TestDeliveryOutcome::Delivered
        && store
            .test_delivery_succeeded(probe.agent.id, &probe.channel.id, Timestamp::now())
            .await
            .is_err()
    {
        outcome = TestDeliveryOutcome::Retrying;
    }
    if let Ok(cursor) = store.head().await {
        let fleet_bin = if matches!(
            &probe.channel.registration,
            DeliveryChannelRegistration::Fleet { .. }
        ) {
            probe.fleet_bin
        } else {
            None
        };
        let _ = probe.reply.send(Ok(TestDeliveryResult {
            channel: probe.channel.id,
            outcome,
            cursor,
            replayed: false,
            fleet_bin,
            failure,
        }));
    }
    overdue
}

/// Runs a scheduled recovery probe. A claim advances `next_probe_at`, so any
/// outcome other than a successful send can be left for the next interval.
/// `Some`: a child is not reaped within the bound (as [`deliver_batch`]).
async fn deliver_channel_probe(
    store: Arc<dyn Store>,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    probe: ChannelProbe,
    mut epochs: EpochWatch,
) -> Option<process::Overdue> {
    let hosted = store.admin_grants_only();
    if hosted && *epochs.shutdown.borrow() {
        return None;
    }
    let fleet = match start_job(&fleet, &probe.channel.registration).await {
        Ok(job) => job,
        Err(overdue) => return Some(overdue),
    };
    let epoch = preparation(hosted, epochs.settled()).await??;
    let receiver = store
        .get_agent(&board_core::AgentLookup::Id(probe.agent.id))
        .await
        .ok()
        .filter(|agent| {
            agent.state == board_core::AgentState::Active
                && agent.expires_at.is_none_or(|at| Timestamp::now() < at)
        })?;
    let mut channel = receiver.delivery_channels.into_iter().find(|channel| {
        channel.id == probe.channel.id
            && channel.state == board_core::DeliveryChannelState::Degraded
            && channel.registration == probe.channel.registration
    })?;
    let record_failure = async |attempt: &Attempt| {
        if let Some(failure) = attempt.failure() {
            let _ = store
                .delivery_probe_failed(
                    probe.agent.id,
                    &probe.channel.id,
                    failure.clone(),
                    Timestamp::now(),
                )
                .await;
        }
    };
    let fleet = match fleet {
        Ok(job) => job,
        Err(attempt) => {
            record_failure(&attempt).await;
            return None;
        }
    };
    if channel.pending_session.is_some() {
        match settle_pending_repoint(
            store.as_ref(),
            &fleet,
            probe.agent.id,
            &mut channel,
            hosted.then_some(&epochs.shutdown),
        )
        .await
        {
            RepointSettlement::Ready(_) => {}
            RepointSettlement::Stale => return None,
            RepointSettlement::Deferred(attempt) => {
                if hosted {
                    record_failure(&attempt).await;
                }
                return None;
            }
            RepointSettlement::Unreaped(overdue) => return Some(overdue),
        }
    }
    if channel.state != board_core::DeliveryChannelState::Degraded {
        return None;
    }
    let mut payload = DeliveryPayload::test(probe.agent.clone(), channel.registration.content());
    payload.session = probe.session;
    let key = format!("probe-{}", rand::random::<u64>());
    let check = SendCheck {
        store: None,
        generation: 0,
        disable: Some((&epochs.hold, epoch)),
        expires_at: receiver.expires_at,
        reads: None,
        hosted_deadline: hosted_deadline(store.as_ref(), &channel, &fleet),
        shutdown: hosted.then_some(&epochs.shutdown),
        pause: None,
    };
    let result = match attempt(
        &webhook,
        &fleet,
        &channel.registration,
        &channel.id,
        &probe.agent,
        &payload,
        &key,
        &check,
    )
    .await
    {
        Ok(result) => result,
        // A child is not reaped: record nothing.
        Err(overdue) => return Some(overdue),
    };
    if result == Attempt::Delivered {
        let _ = store
            .test_delivery_succeeded(probe.agent.id, &channel.id, Timestamp::now())
            .await;
    } else {
        record_failure(&result).await;
    }
    None
}

/// The most channels one agent can have (`NewAgent` validation), so one
/// nudge claims all of its degraded channels.
const MAX_AGENT_CHANNELS: u32 = 64;

/// How many due channels one scheduled claim leases into the queue.
const RECOVERY_BATCH: u32 = 16;

fn is_stopped_write(store: &dyn Store, error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Unavailable(_) | StoreError::WriteOutcomeUnknown
    ) && crate::board::writer_stopped(store)
}

/// Leases degraded channels for recovery probes into the queue: up to
/// `RECOVERY_BATCH` due ones (`agent: None`), or every degraded channel of a
/// nudged agent. A channel already queued is not queued twice. Returns
/// whether a scheduled claim filled its batch, so more may be due.
async fn claim_channel_probes(
    store: &dyn Store,
    queue: &mut VecDeque<ChannelProbe>,
    agent: Option<AgentId>,
) -> bool {
    let limit = if agent.is_some() {
        MAX_AGENT_CHANNELS
    } else {
        RECOVERY_BATCH
    };
    let probes = match store
        .claim_channel_probes(Timestamp::now(), agent, limit)
        .await
    {
        Ok(probes) => probes,
        Err(error) => {
            if !is_stopped_write(store, &error) {
                tracing::error!("delivery.probe.claim_failed");
            }
            return false;
        }
    };
    let full = u32::try_from(probes.len()).unwrap_or(u32::MAX) >= limit;
    for probe in probes {
        if !queue
            .iter()
            .any(|queued| queued.channel.id == probe.channel.id)
        {
            queue.push_back(probe);
        }
    }
    agent.is_none() && full
}

/// A pass serves at most [`NUDGES_PER_PASS`] nudges, including the one the wait took.
async fn serve_nudges(
    store: &dyn Store,
    nudges: &mut mpsc::Receiver<AgentId>,
    carried_nudge: &mut Option<AgentId>,
    queue: &mut VecDeque<ChannelProbe>,
    shutdown: &watch::Receiver<bool>,
) {
    for _ in 0..NUDGES_PER_PASS {
        if *shutdown.borrow() {
            break;
        }
        let Some(agent) = carried_nudge.take().or_else(|| nudges.try_recv().ok()) else {
            break;
        };
        #[cfg(test)]
        step("nudge");
        claim_channel_probes(store, queue, Some(agent)).await;
    }
}

/// Starts queued recovery probes in the free recovery slots. A probe of a
/// busy channel is dropped, never waited for: the claim advanced its
/// `next_probe_at`, so it comes back at its next interval.
fn start_channel_probes(
    store: &Arc<dyn Store>,
    transports: &Transports,
    reservations: &mut Reservations,
    queue: &mut VecDeque<ChannelProbe>,
    tasks: &mut Jobs,
    disables: &Disables,
    shutdown: &watch::Receiver<bool>,
) {
    while tasks.len() < RECOVERY_SLOTS {
        // The shutdown guard is held during a start.
        let stopping = shutdown.borrow();
        if *stopping {
            queue.clear();
            break;
        }
        let Some(probe) = queue.pop_front() else {
            break;
        };
        if reservations.busy(&probe.channel.id) {
            continue;
        }
        #[cfg(test)]
        step("recovery");
        let channel = probe.channel.id.clone();
        let epochs = disables.watch(probe.agent.id, shutdown.clone());
        reservations.start(
            tasks,
            channel,
            deliver_channel_probe(
                Arc::clone(store),
                transports.webhook.clone(),
                Arc::clone(&transports.fleet),
                probe,
                epochs,
            ),
        );
        drop(stopping);
        #[cfg(test)]
        if let Some(shutdown) = process::seams().shutdown_after_probe_start {
            shutdown.send_replace(true);
        }
    }
}

/// Starts waiting `test_delivery` probes in the free probe slots, in order.
/// Returns probes that cannot finish by their deadlines without starting
/// them or answering busy. A live probe of a busy channel is
/// answered at once; a started probe keeps its reservation until it ends.
fn start_probes(
    store: &Arc<dyn Store>,
    transports: &Transports,
    reservations: &mut Reservations,
    waiting: &mut VecDeque<Probe>,
    tasks: &mut Jobs,
    disables: &Disables,
    shutdown: &watch::Receiver<bool>,
) -> Vec<Probe> {
    let mut late = Vec::new();
    for probe in std::mem::take(waiting) {
        // The shutdown guard is held during a start.
        let stopping = shutdown.borrow();
        if *stopping {
            waiting.clear();
            break;
        }
        if too_late(&probe, None) {
            late.push(probe);
            continue;
        }
        if reservations.busy(&probe.channel.id) {
            let _ = probe.reply.send(Err(busy()));
        } else if tasks.len() < PROBE_SLOTS {
            let channel = probe.channel.id.clone();
            let epochs = disables.watch(probe.agent.id, shutdown.clone());
            reservations.start(
                tasks,
                channel,
                deliver_probe(
                    Arc::clone(store),
                    transports.webhook.clone(),
                    Arc::clone(&transports.fleet),
                    probe,
                    epochs,
                ),
            );
            drop(stopping);
            #[cfg(test)]
            if let Some(shutdown) = process::seams().shutdown_after_probe_start {
                shutdown.send_replace(true);
            }
        } else {
            waiting.push_back(probe);
        }
    }
    late
}

/// Admits one `test_delivery` request from the request queue. A probe of a
/// busy channel is answered at once ([`busy`]), also when the waiting queue
/// is full; past [`PROBE_QUEUE`] waiting probes another probe is refused at
/// once (retryable), as a full request queue refuses it.
fn admit(reservations: &mut Reservations, waiting: &mut VecDeque<Probe>, probe: Probe) {
    #[cfg(test)]
    step("probe");
    if reservations.busy(&probe.channel.id) {
        let _ = probe.reply.send(Err(busy()));
    } else if waiting.len() < PROBE_QUEUE {
        waiting.push_back(probe);
    } else {
        let refused = ApiError::unavailable("delivery worker is busy", true);
        let _ = probe.reply.send(Err(refused));
    }
}

/// A waiting probe that cannot finish before its caller's deadline holds no
/// waiting place. Returns those probes for the caller to answer.
fn drop_late(waiting: &mut VecDeque<Probe>) -> Vec<Probe> {
    let mut late = Vec::new();
    for _ in 0..waiting.len() {
        let Some(probe) = waiting.pop_front() else {
            break;
        };
        if too_late(&probe, None) {
            late.push(probe);
        } else {
            waiting.push_back(probe);
        }
    }
    late
}

/// Reads at most [`PROBES_INSPECTED_PER_PASS`] requests and admits at most
/// [`PROBE_SLOTS`] live ones per pass, including busy answers and refusals.
/// Dead or late requests hold no place; a late caller still waiting gets the
/// retrying answer after the pass has admitted and started its probes. No
/// waiting probe starts after shutdown.
#[expect(
    clippy::too_many_arguments,
    reason = "probe admission uses both queues, the receiver registry and shutdown"
)]
async fn drain_probes(
    store: &Arc<dyn Store>,
    transports: &Transports,
    reservations: &mut Reservations,
    incoming: impl Iterator<Item = Probe>,
    waiting: &mut VecDeque<Probe>,
    tasks: &mut Jobs,
    shutdown: &watch::Receiver<bool>,
    disables: &Disables,
) {
    if *shutdown.borrow() {
        return;
    }
    let mut late = drop_late(waiting);
    let mut admitted = 0;
    for (offset, probe) in incoming.enumerate() {
        let inspected = offset + 1;
        if too_late(&probe, None) {
            late.push(probe);
        } else {
            admit(reservations, waiting, probe);
            admitted += 1;
        }
        if admitted == PROBE_SLOTS || inspected == PROBES_INSPECTED_PER_PASS {
            break;
        }
    }
    late.extend(start_probes(
        store,
        transports,
        reservations,
        waiting,
        tasks,
        disables,
        shutdown,
    ));
    for probe in late {
        answer_late(store, probe).await;
    }
}

/// The test pause in the maintenance await: taken once, at a pass where a
/// waiting manual probe can start; that pass runs its maintenance.
#[cfg(test)]
fn maintenance_pause(
    waiting: &VecDeque<Probe>,
    tasks: &Jobs,
) -> Option<(oneshot::Sender<()>, oneshot::Receiver<()>)> {
    if waiting.is_empty() || tasks.len() >= PROBE_SLOTS {
        return None;
    }
    process::seams()
        .maintenance?
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// Concurrent outbox deliveries.
const DELIVERY_SLOTS: usize = 8;
/// Concurrent `test_delivery` probes. Probes have their own slots, so no
/// number of probes can hold back outbox deliveries.
const PROBE_SLOTS: usize = 2;
/// A pass reads at most this many probe requests, live or not.
const PROBES_INSPECTED_PER_PASS: usize = 8;
/// A pass serves at most this many ready recovery nudges, as it admits at
/// most [`PROBE_SLOTS`] manual requests.
const NUDGES_PER_PASS: usize = 2;
/// Concurrent recovery probes of degraded channels, separate from the
/// `test_delivery` slots so neither holds the other back. Due probes are
/// claimed again as soon as the queue drains, not only once a minute, so
/// the 15-minute interval holds as long as probes finish within it.
const RECOVERY_SLOTS: usize = 4;
/// `test_delivery` probes that wait in the worker for a probe slot. The
/// worker reads its request queue (as many again) at all times: past this, a
/// probe of a free channel is refused, and a probe of a busy one gets its
/// busy answer at once.
const PROBE_QUEUE: usize = 32;

/// The most outstanding reservations, `Running` and `Held` together. The
/// slots allow at most 14 `Running` ones, so the cap is reached only with
/// held channels, and it leaves room for 50 of them.
const MAX_RESERVATIONS: usize = 64;
const _: () = assert!(MAX_RESERVATIONS > DELIVERY_SLOTS + PROBE_SLOTS + RECOVERY_SLOTS);

/// The worker's jobs of one kind: each returns the reaps that passed the
/// bound, if any.
type Jobs = JoinSet<Option<process::Overdue>>;

/// A channel's state in the scheduler. A channel with no entry is
/// `Available`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reservation {
    /// A job of the channel runs: a batch, a manual or a recovery probe.
    Running,
    /// A child of an ended job is not reaped yet, or its state is unknown.
    Held,
}

/// The scheduler's one admission gate. A job of a channel starts only after
/// the channel is reserved (`Running`), and no job ever waits for another
/// job of its channel. The channel is `Available` again only when its job
/// ended with every child reaped, or when the reaps of the `Held` channel
/// ended. A panic, a cancellation or an unknown state keeps it `Held` (fail
/// closed), also after the channel is deleted. The state is process-local:
/// a restart begins with none (docs/ARCHITECTURE.md §8.5).
#[derive(Debug)]
struct Reservations {
    channels: HashMap<String, Reservation>,
    /// The channel of each job and each reap task.
    tasks: HashMap<tokio::task::Id, String>,
    /// The overdue reaps of `Held` channels. The scheduler polls this set in
    /// its wait, so each confirmed reap wakes it.
    reaps: JoinSet<u64>,
    cap: usize,
    /// Whether the cap was reached at the last check (logged once).
    capped: bool,
    counts: Arc<DeliveryCounts>,
}

impl Reservations {
    fn new(counts: Arc<DeliveryCounts>) -> Self {
        #[cfg(test)]
        let cap = process::seams().cap.unwrap_or(MAX_RESERVATIONS);
        #[cfg(not(test))]
        let cap = MAX_RESERVATIONS;
        Self {
            channels: HashMap::new(),
            tasks: HashMap::new(),
            reaps: JoinSet::new(),
            cap,
            capped: false,
            counts,
        }
    }

    /// Whether no new reservation can be made: `Running` + `Held` is at the
    /// cap (fail closed).
    fn full(&mut self) -> bool {
        let full = self.channels.len() >= self.cap;
        if full && !self.capped {
            tracing::warn!("delivery.reservation_cap");
        }
        self.capped = full;
        full
    }

    /// The channels whose rows the store must not claim or report due now:
    /// every `Running` or `Held` one. At the cap the caller claims nothing.
    fn excluded(&self) -> board_store::ChannelExclusion {
        self.channels.keys().cloned().collect()
    }

    /// Whether a job of `channel` cannot start now.
    fn busy(&mut self, channel: &str) -> bool {
        self.channels.contains_key(channel) || self.full()
    }

    /// Reserves `channel` and starts its job. The caller checked
    /// [`Self::busy`] with no await since.
    fn start(
        &mut self,
        jobs: &mut Jobs,
        channel: String,
        job: impl Future<Output = Option<process::Overdue>> + Send + 'static,
    ) {
        self.channels.insert(channel.clone(), Reservation::Running);
        let id = jobs.spawn(with_seams(job)).id();
        self.tasks.insert(id, channel);
    }

    /// A job ended: with no overdue reap its channel is free; with one, it
    /// is `Held` until the reaps end; a failed job keeps it `Held`.
    fn job_ended(
        &mut self,
        ended: Result<(tokio::task::Id, Option<process::Overdue>), tokio::task::JoinError>,
    ) {
        match ended {
            Ok((id, None)) => self.release(id),
            Ok((id, Some(overdue))) => {
                if let Some(channel) = self.tasks.remove(&id) {
                    self.hold(channel.clone());
                    let reap = self.reaps.spawn(overdue.wait()).id();
                    self.tasks.insert(reap, channel);
                }
            }
            Err(error) => self.unresolved(error.id(), 0),
        }
    }

    /// A `Held` channel's reaps ended: free only if each one confirmed its
    /// reap.
    fn reap_ended(&mut self, ended: Result<(tokio::task::Id, u64), tokio::task::JoinError>) {
        match ended {
            Ok((id, 0)) => self.release(id),
            Ok((id, unresolved)) => self.unresolved(id, unresolved),
            Err(error) => self.unresolved(error.id(), 1),
        }
    }

    fn hold(&mut self, channel: String) {
        if self.channels.insert(channel, Reservation::Held) != Some(Reservation::Held) {
            self.counts.held.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn release(&mut self, task: tokio::task::Id) {
        if let Some(channel) = self.tasks.remove(&task)
            && self.channels.remove(&channel) == Some(Reservation::Held)
        {
            self.counts.held.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Keeps the task's channel `Held` for the life of the process.
    fn unresolved(&mut self, task: tokio::task::Id, failed_reaps: u64) {
        if let Some(channel) = self.tasks.remove(&task) {
            let unresolved = self
                .counts
                .unresolved
                .fetch_add(failed_reaps, Ordering::Relaxed)
                + failed_reaps;
            tracing::error!(
                channel = channel.as_str(),
                unresolved,
                "delivery.reap_unresolved"
            );
            self.hold(channel);
        }
    }
}

/// A job, with the scheduler task's test seams (tests).
#[cfg(test)]
fn with_seams<F: Future>(job: F) -> impl Future<Output = F::Output> {
    process::SEAMS.scope(process::seams(), job)
}

/// Records a scheduler step for a test that asks for them.
#[cfg(test)]
fn step(name: &'static str) {
    if let Some(steps) = process::seams().steps {
        let _ = steps.send(name);
    }
}

/// A job (no seams outside tests).
#[cfg(not(test))]
const fn with_seams<F: Future>(job: F) -> F {
    job
}

/// Joins every finished job and confirmed reap, without waiting, so that the
/// reservations match the jobs that ended. Returns whether it joined any.
fn join_ended(
    reservations: &mut Reservations,
    recovery_tasks: &mut Jobs,
    probe_tasks: &mut Jobs,
    tasks: &mut Jobs,
) -> bool {
    let mut joined = false;
    while let Some(ended) = reservations.reaps.try_join_next_with_id() {
        reservations.reap_ended(ended);
        joined = true;
    }
    for jobs in [recovery_tasks, probe_tasks, tasks] {
        while let Some(ended) = jobs.try_join_next_with_id() {
            reservations.job_ended(ended);
            joined = true;
        }
    }
    joined
}

/// The most passes in a row that start again because the second join of the
/// pass ended a job.
const MAX_JOIN_RESTARTS: usize = 4;

/// The second join of a pass. Returns whether the pass starts again: it does
/// when the join ended a job, at most [`MAX_JOIN_RESTARTS`] times in a row.
fn second_join(
    reservations: &mut Reservations,
    recovery_tasks: &mut Jobs,
    probe_tasks: &mut Jobs,
    tasks: &mut Jobs,
    restarts: &mut usize,
) -> bool {
    let joined = join_ended(reservations, recovery_tasks, probe_tasks, tasks);
    if joined && *restarts < MAX_JOIN_RESTARTS {
        *restarts += 1;
        return true;
    }
    *restarts = 0;
    false
}

/// Runs at most eight deliveries, two probes and four recovery probes at
/// once, each of a channel that no other job holds ([`Reservations`]).
/// Each pass joins ready completions, runs maintenance (when due), claims
/// deliveries, serves recovery nudges, joins ready completions again (a pass
/// that finds one starts again, at most four times in a row), starts
/// recovery and manual probes, then queries due work and waits. A pass that
/// starts again runs its claim step first, when a delivery slot is free; after
/// four restarts in a row, the pass starts its probes without another claim
/// step.
/// Inbox and board feeds are subscribed before querying the durable outbox,
/// closing the query/sleep race. Timers exist only for due retries and
/// minute-scale lease/retention maintenance.
pub(crate) async fn run(
    store: Arc<dyn Store>,
    disables: Disables,
    config: DeliveryConfig,
    counts: Arc<DeliveryCounts>,
    mut probes: mpsc::Receiver<Probe>,
    mut nudges: mpsc::Receiver<AgentId>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut inbox = store.inbox_feed();
    let mut events = store.feed();
    let fleet_bin = config.fleet_bin;
    let transports = Transports {
        webhook: WebhookChannel {
            home: config.home,
            allow_remote_https: config.allow_remote_https,
        },
        fleet: Arc::new(FleetChannel::new(fleet_bin)),
    };
    let mut reservations = Reservations::new(counts);
    let mut tasks = Jobs::new();
    let mut probe_tasks = Jobs::new();
    let mut recovery_tasks = Jobs::new();
    #[cfg(test)]
    let scheduler = process::seams().scheduler;
    #[cfg(test)]
    if let Some(seed) = &scheduler {
        seed.prepare(&mut reservations, &mut tasks, &mut recovery_tasks)
            .await;
    }
    let mut recovery_queue = VecDeque::new();
    let mut waiting = VecDeque::new();
    let mut nudges_open = true;
    // Whether due probes may be waiting: set by each maintenance tick, and
    // kept while scheduled claims come back full.
    let mut probes_due = false;
    // The manual probe that the wait took, for the next pass's probe step.
    let mut carried: Option<Probe> = None;
    let mut carried_nudge: Option<AgentId> = None;
    let mut maintenance = Timestamp(0);
    let mut restarts = 0;
    while !*shutdown.borrow() {
        join_ended(
            &mut reservations,
            &mut recovery_tasks,
            &mut probe_tasks,
            &mut tasks,
        );
        let now = Timestamp::now();
        #[cfg(test)]
        let pause = maintenance_pause(&waiting, &probe_tasks);
        #[cfg(test)]
        let maintenance_due = now >= maintenance || pause.is_some();
        #[cfg(not(test))]
        let maintenance_due = now >= maintenance;
        if maintenance_due {
            if let Err(error) = store.maintain_deliveries(now).await
                && !is_stopped_write(store.as_ref(), &error)
            {
                tracing::error!("delivery.maintenance.failed");
            }
            #[cfg(test)]
            if let Some((paused, go)) = pause {
                let _ = paused.send(());
                let _ = go.await;
            }
            #[cfg(test)]
            let maintenance_interval = process::seams().maintenance_interval_ms.unwrap_or(60_000);
            #[cfg(not(test))]
            let maintenance_interval = 60_000;
            maintenance = Timestamp(now.0.saturating_add(maintenance_interval));
        }
        let mut store_failed = false;
        // The time of the last claim that found nothing to claim.
        let mut idle_claim_at: Option<Timestamp> = None;
        #[cfg(test)]
        step("claims");
        while tasks.len() < DELIVERY_SLOTS && !*shutdown.borrow() && !reservations.full() {
            // Noted before the claim reads the frozen payload.
            let generation = store.redaction_generation().finished;
            let claim_at = Timestamp::now();
            match store
                .claim_delivery(claim_at, &reservations.excluded())
                .await
            {
                Ok(Some(batch)) => {
                    // The store never returns an excluded channel; never
                    // start a second job of a channel if it did.
                    if reservations.busy(&batch.channel.id) {
                        tracing::error!(channel = batch.channel.id, "delivery.claim_excluded");
                        continue;
                    }
                    let channel = batch.channel.id.clone();
                    let epochs = disables.watch(batch.agent.id, shutdown.clone());
                    reservations.start(
                        &mut tasks,
                        channel,
                        deliver_batch(
                            Arc::clone(&store),
                            ExecChannel::real(),
                            transports.webhook.clone(),
                            Arc::clone(&transports.fleet),
                            batch,
                            generation,
                            epochs,
                            None,
                        ),
                    );
                }
                Ok(None) => {
                    idle_claim_at = Some(claim_at);
                    break;
                }
                Err(_) => {
                    store_failed = true;
                    break;
                }
            }
        }
        probes_due |= maintenance_due;
        if probes_due && recovery_queue.is_empty() && !*shutdown.borrow() {
            probes_due = claim_channel_probes(store.as_ref(), &mut recovery_queue, None).await;
        }
        serve_nudges(
            store.as_ref(),
            &mut nudges,
            &mut carried_nudge,
            &mut recovery_queue,
            &shutdown,
        )
        .await;
        #[cfg(test)]
        if let Some(seed) = &scheduler {
            seed.before_second_join().await;
        }
        let held = reservations.channels.len();
        if second_join(
            &mut reservations,
            &mut recovery_tasks,
            &mut probe_tasks,
            &mut tasks,
            &mut restarts,
        ) {
            continue;
        }
        // A channel released after the claim may hold a batch due now that
        // the claim could not take: that is no skipped head.
        if reservations.channels.len() < held {
            idle_claim_at = None;
        }
        start_channel_probes(
            &store,
            &transports,
            &mut reservations,
            &mut recovery_queue,
            &mut recovery_tasks,
            &disables,
            &shutdown,
        );
        drain_probes(
            &store,
            &transports,
            &mut reservations,
            std::iter::from_fn(|| carried.take().or_else(|| probes.try_recv().ok())),
            &mut waiting,
            &mut probe_tasks,
            &shutdown,
            &disables,
        )
        .await;
        #[cfg(test)]
        if let Some(seed) = &scheduler {
            seed.observe(&reservations, &recovery_tasks);
        }
        let now = Timestamp::now();
        let delivery_due = if tasks.len() < DELIVERY_SLOTS && !store_failed && !reservations.full()
        {
            store
                .next_delivery_due(&reservations.excluded())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let due = delivery_due.map_or(maintenance, |due| due.min(maintenance));
        // A batch due when a claim found nothing, and not hidden by the
        // exclusion, is one the claim skipped (a damaged record): wait as
        // after a store failure, not at zero delay. The maintenance deadline
        // is no batch.
        let skipped_due = idle_claim_at
            .zip(delivery_due)
            .is_some_and(|(at, due)| due.0 <= at.0);
        #[cfg(test)]
        let skipped_wait = process::seams()
            .skipped_wait
            .unwrap_or(Duration::from_secs(1));
        #[cfg(not(test))]
        let skipped_wait = Duration::from_secs(1);
        let delay = if store_failed || skipped_due {
            skipped_wait
        } else {
            Duration::from_millis(u64::try_from(due.0.saturating_sub(now.0)).unwrap_or(0))
        };
        // The test pause between the due query and the wait: once, at a pass
        // with no other wake pending, a `Held` reap pending and a batch due
        // that the exclusion hides. Checked only while the pause is unused,
        // so no later pass reads a feed message here.
        #[cfg(test)]
        if let Some(gap) = process::seams().gap.filter(|gap| {
            gap.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        }) {
            use futures::FutureExt as _;
            // A feed message read here is a wake: run the pass again, as the
            // wait would.
            if inbox.recv().now_or_never().is_some() || events.recv().now_or_never().is_some() {
                continue;
            }
            let quiet = tasks.is_empty()
                && probe_tasks.is_empty()
                && recovery_tasks.is_empty()
                && !reservations.reaps.is_empty()
                && probes.is_empty()
                && matches!(
                    store
                        .next_delivery_due(&board_store::ChannelExclusion::new())
                        .await,
                    Ok(Some(_))
                );
            let pause = if quiet {
                gap.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            } else {
                None
            };
            if let Some((paused, go)) = pause {
                let _ = paused.send(());
                let _ = go.await;
            }
        }
        #[cfg(test)]
        if probe_tasks.len() == PROBE_SLOTS
            && let Some(gap) = process::seams().full_probe_wait
        {
            let pause = gap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some((paused, go)) = pause {
                let _ = paused.send(());
                let _ = go.await;
            }
        }
        #[cfg(test)]
        process::wait_event(process::WaitEvent::Delay(delay));
        let retry_at = tokio::time::Instant::now() + delay;
        tokio::select! {
            biased;
            _ = shutdown.changed() => {},
            Some(ended) = tasks.join_next_with_id() => reservations.job_ended(ended),
            Some(ended) = probe_tasks.join_next_with_id() => reservations.job_ended(ended),
            Some(ended) = recovery_tasks.join_next_with_id() => reservations.job_ended(ended),
            Some(ended) = reservations.reaps.join_next_with_id() => reservations.reap_ended(ended),
            agent = nudges.recv(), if nudges_open && carried_nudge.is_none() => match agent {
                Some(agent) => carried_nudge = Some(agent),
                None => nudges_open = false,
            },
            // Only takes the probe: the next pass admits it after its claims.
            probe = probes.recv(), if carried.is_none() => {
                if probe.is_none() {
                    break;
                }
                carried = probe;
            }
            result = inbox.recv() => {
                #[cfg(test)]
                process::wait_event(process::WaitEvent::Wake("inbox"));
                if result.is_err() { inbox = store.inbox_feed(); }
            },
            result = events.recv() => { if result.is_err() { events = store.feed(); } },
            () = tokio::time::sleep_until(retry_at) => {
                #[cfg(test)]
                process::wait_event(process::WaitEvent::Wake("sleep"));
            },
        }
        if store_failed && !*shutdown.borrow() {
            let _ = tokio::time::timeout_at(retry_at, shutdown.changed()).await;
        }
    }
    // Drop the carried probe, waiting probes and request queue before joining active jobs.
    drop(carried);
    drop(waiting);
    drop(probes);
    while tasks.join_next().await.is_some() {}
    while probe_tasks.join_next().await.is_some() {}
    while recovery_tasks.join_next().await.is_some() {}
}

impl crate::Board {
    /// Starts the one worker pool for this daemon. Only boardd enables outbound I/O.
    pub fn start_delivery(
        &self,
        config: DeliveryConfig,
    ) -> Result<tokio::task::JoinHandle<()>, ApiError> {
        if self
            .gaps
            .features
            .contains(&board_protocol::feature::INBOX_DELIVERY)
        {
            tracing::info!("delivery worker not started: the store does not serve delivery");
            self.start_expiry_sweeper();
            return Ok(tokio::spawn(async {}));
        }
        let (sender, receiver) = mpsc::channel(PROBE_QUEUE);
        let (nudge_sender, nudges) = mpsc::channel(64);
        self.delivery
            .set(sender)
            .map_err(|_| ApiError::internal("delivery worker already started"))?;
        self.delivery_nudges
            .set(nudge_sender)
            .map_err(|_| ApiError::internal("delivery worker already started"))?;
        self.start_expiry_sweeper();
        Ok(tokio::spawn(with_seams(run(
            Arc::clone(self.store()),
            self.disables.clone(),
            config,
            Arc::clone(&self.delivery_counts),
            receiver,
            nudges,
            self.shutdown_receiver(),
        ))))
    }
}
