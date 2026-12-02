//! Durable delivery worker. Request handlers enqueue probes; only this pool does I/O.

mod channels;
mod process;
#[cfg(test)]
mod tests;

pub(crate) use channels::Stale;
pub use channels::{Attempt, DeliveryChannel, ExecChannel, FleetChannel, WebhookChannel};

use board_core::{
    AgentId, AgentRef, DeliveryChannelRegistration, DeliveryFailureReason, DeliveryPayload,
    Timestamp,
};
use board_protocol::{
    ApiError,
    delivery::{TestDeliveryOutcome, TestDeliveryResult},
};
use board_store::{
    BATCH_FAILING_LIMIT_MS, ChannelProbe, DeliveryBatch, DeliveryOutcome, Store,
    WAIT_BACKOFF_CAP_MS,
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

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
    pub reply: oneshot::Sender<TestDeliveryResult>,
}

#[derive(Debug)]
struct Transports {
    webhook: WebhookChannel,
    // One shared fleet adapter, so what it learns about the installed `fleet`
    // (whether it has send options) outlives a single attempt.
    fleet: Arc<FleetChannel>,
    // Weak entries avoid retaining a mutex forever for removed channels. Only
    // the scheduler owns this map; task-held Arcs keep live locks available.
    locks: HashMap<String, Weak<Mutex<()>>>,
}
impl Transports {
    fn lock(&mut self, key: &str) -> Arc<Mutex<()>> {
        self.locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = self.locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        self.locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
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

/// One attempt of a payload that holds no comment text (a channel probe).
async fn attempt(
    webhook: &WebhookChannel,
    fleet: &FleetChannel,
    registration: &DeliveryChannelRegistration,
    channel_id: &str,
    agent: &AgentRef,
    payload: &DeliveryPayload,
    key: &str,
) -> Attempt {
    attempt_checked(
        webhook,
        fleet,
        registration,
        channel_id,
        agent,
        payload,
        key,
        &SendCheck::always(),
    )
    .await
    .unwrap_or_else(|Stale| Attempt::retry(channels::failure(DeliveryFailureReason::Network)))
}

/// One attempt, or [`Stale`] when `check` finds, right before the channel
/// hands the payload off, that a comment delete or purge began after the
/// worker checked it. A stale attempt sends nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "one attempt needs both transports, the batch fields and the check"
)]
async fn attempt_checked(
    webhook: &WebhookChannel,
    fleet: &FleetChannel,
    registration: &DeliveryChannelRegistration,
    channel_id: &str,
    agent: &AgentRef,
    payload: &DeliveryPayload,
    key: &str,
    check: &SendCheck<'_>,
) -> Result<Attempt, Stale> {
    if registration.validate().is_err() {
        return Ok(Attempt::refused());
    }
    let timeout = check
        .pause
        .and_then(|pause| pause.attempt_timeout)
        .unwrap_or_else(|| attempt_timeout(registration));
    let run = async {
        match registration {
            DeliveryChannelRegistration::Unknown => Ok(Attempt::refused()),
            // A process channel checks right before the start, and again
            // after it, right before it writes the payload.
            DeliveryChannelRegistration::Exec { .. } => {
                check.current().await?;
                ExecChannel
                    .deliver_checked(registration, agent, payload, check)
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
                    .deliver_checked(registration, channel_id, payload, check)
                    .await
            }
        }
    };
    tokio::time::timeout(timeout, run)
        .await
        .unwrap_or_else(|_| {
            // A known cut stays a cut when the timeout ends the run during the
            // child's clean-up: part of the payload went out.
            Ok(if check.progress.is_cut() {
                Attempt::Cut
            } else {
                Attempt::retry(channels::failure(DeliveryFailureReason::Timeout))
            })
        })
}

/// Checks, right before a channel hands a payload off, that no comment
/// delete or purge began after the worker read or checked it: the
/// webhook's DNS lookup, client set-up and secret load can take seconds, and
/// a delete that commits meanwhile must not see its text sent after it.
/// [`Self::current`] runs before the transport starts (no connect or process
/// start for a stale payload); [`Self::is_current`] runs again when the
/// transport takes the payload, with no await after it: in the webhook body
/// when hyper polls it, and after a process starts, right before the write.
pub(crate) struct SendCheck<'a> {
    /// `None`: the payload holds no comment text (a channel probe).
    store: Option<Arc<dyn Store>>,
    generation: u64,
    pause: Option<&'a SendPause>,
    /// What the attempt's process runs did to the payload: a known cut stays
    /// a cut whatever ends the attempt.
    progress: process::Progress,
}

impl SendCheck<'_> {
    /// A check that always passes: the payload holds no comment text.
    pub(crate) const fn always() -> SendCheck<'static> {
        SendCheck {
            store: None,
            generation: 0,
            pause: None,
            progress: process::Progress::new(),
        }
    }

    pub(crate) async fn current(&self) -> Result<(), Stale> {
        self.hold(PauseAt::BeforeTheCheck).await;
        if !self.is_current() {
            return Err(Stale);
        }
        self.hold(PauseAt::AfterTheCheck).await;
        Ok(())
    }

    /// Whether the payload is still current: no comment delete or purge
    /// began since the worker noted the generation. No await.
    pub(crate) fn is_current(&self) -> bool {
        self.store
            .as_ref()
            .is_none_or(|store| store.redaction_generation().started == self.generation)
    }

    /// [`Self::is_current`], owned, for a request body that runs it when the
    /// transport polls the body.
    pub(crate) fn owned(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let (store, generation) = (self.store.clone(), self.generation);
        move || {
            store
                .as_ref()
                .is_none_or(|store| store.redaction_generation().started == generation)
        }
    }

    /// The pause's hold for the webhook body, when it holds there: the body
    /// reports it and waits on it in its first poll.
    pub(crate) fn body_hold(&self) -> Option<(oneshot::Sender<()>, oneshot::Receiver<()>)> {
        self.pause
            .filter(|pause| pause.at == PauseAt::AtTheBody)
            .and_then(|pause| pause.slot.lock().ok().and_then(|mut slot| slot.take()))
    }

    async fn hold(&self, at: PauseAt) {
        if let Some(pause) = self.pause
            && pause.at == at
        {
            pause.hold().await;
        }
    }
}

/// Where a test's [`SendPause`] holds an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseAt {
    /// Right before the check that runs before the transport starts.
    BeforeTheCheck,
    /// After that check: the time that a connect or a process start takes,
    /// before the transport takes the payload.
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
    /// A third hold, used once: in [`finish_unsent`], before its store write.
    unsent: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Used once: right after the repoint check, before the lease renewal.
    repointed: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Used once: right after the worker's first claim check.
    claimed: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Used once: after a payload reload and its claim check.
    reloaded: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Used once: after a Cut finish that failed, before it is tried again.
    cut_retry: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// A shorter attempt timeout for a test (the fleet one is a minute).
    attempt_timeout: Option<Duration>,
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
                unsent: std::sync::Mutex::new(None),
                repointed: std::sync::Mutex::new(None),
                claimed: std::sync::Mutex::new(None),
                reloaded: std::sync::Mutex::new(None),
                cut_retry: std::sync::Mutex::new(None),
                attempt_timeout: None,
            },
            due_receiver,
            resume,
        )
    }

    /// Arms one of the holds below: the receiver hears when the worker is
    /// there, and the sender lets it go.
    #[cfg(test)]
    fn arm(
        slot: &std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (due, due_receiver) = oneshot::channel();
        let (resume, resume_receiver) = oneshot::channel();
        if let Ok(mut slot) = slot.lock() {
            *slot = Some((due, resume_receiver));
        }
        (due_receiver, resume)
    }

    /// Arms the hold right after the repoint check.
    #[cfg(test)]
    pub(crate) fn hold_the_repoint(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::arm(&self.repointed)
    }

    /// Arms the hold right after the worker's first claim check.
    #[cfg(test)]
    pub(crate) fn hold_the_claim(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::arm(&self.claimed)
    }

    /// Arms the hold after a payload reload.
    #[cfg(test)]
    pub(crate) fn hold_the_reload(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::arm(&self.reloaded)
    }

    /// Arms the hold after a failed Cut finish, before it is tried again.
    #[cfg(test)]
    pub(crate) fn hold_the_cut_retry(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::arm(&self.cut_retry)
    }

    async fn hold_repointed(&self) {
        Self::take_and_hold(&self.repointed).await;
    }

    async fn hold_claimed(&self) {
        Self::take_and_hold(&self.claimed).await;
    }

    async fn hold_reloaded(&self) {
        Self::take_and_hold(&self.reloaded).await;
    }

    async fn hold_cut_retry(&self) {
        Self::take_and_hold(&self.cut_retry).await;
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

    /// Arms the hold in [`finish_unsent`]: the receiver hears when the
    /// finish is due, and the sender lets it go.
    #[cfg(test)]
    pub(crate) fn hold_the_unsent(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (due, due_receiver) = oneshot::channel();
        let (resume, resume_receiver) = oneshot::channel();
        if let Ok(mut slot) = self.unsent.lock() {
            *slot = Some((due, resume_receiver));
        }
        (due_receiver, resume)
    }

    async fn hold(&self) {
        Self::take_and_hold(&self.slot).await;
    }

    async fn hold_unsent(&self) {
        Self::take_and_hold(&self.unsent).await;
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

async fn deliver_batch(
    store: Arc<dyn Store>,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    lock: Arc<Mutex<()>>,
    mut batch: DeliveryBatch,
    mut generation: u64,
    pause: Option<Arc<SendPause>>,
) {
    let _guard = lock.lock().await;
    // The claim may have waited for the channel (a probe holds it for at most
    // one attempt): restart the lease clock now, or stop if the batch was
    // reclaimed, finished or cancelled meanwhile, so it is never sent twice.
    // A failed renewal needs no finish: in its own transaction it re-arms
    // the rows that a repoint took from this attempt. A store error sent
    // nothing either, so the attempt ends as unsent, not left to the
    // maintenance pass (which cuts a lease that runs out).
    let renewed = store.renew_delivery(&batch, Timestamp::now()).await;
    if renewed.is_err() {
        return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await;
    }
    if !renewed.unwrap_or(false) {
        return;
    }
    if batch.failing_ms >= u64::try_from(BATCH_FAILING_LIMIT_MS).unwrap_or(u64::MAX) {
        let _ = store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp::now())
            .await;
        return;
    }
    match settle_pending_repoint(
        store.as_ref(),
        fleet.as_ref(),
        batch.agent.id,
        &mut batch.channel,
    )
    .await
    {
        RepointSettlement::Stale => {
            return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await;
        }
        RepointSettlement::Ready(Some(session)) => batch.payload.session = session,
        RepointSettlement::Ready(None) => {}
    }
    if let Some(pause) = &pause {
        pause.hold_repointed().await;
    }
    // Renew again: the repoint check can take two `fleet session show`
    // calls. The renewal also checks that the claim is still current; a
    // failed one re-arms, in its own transaction, the rows that a repoint
    // took from this attempt.
    match store.renew_delivery(&batch, Timestamp::now()).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(_) => return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await,
    }
    if let Some(pause) = &pause {
        pause.hold_claimed().await;
    }
    // A comment delete or purge that began to commit after the claim may
    // have rewritten this frozen payload: never hand off the copy
    // claimed before it. Reload the stored payload once the redaction
    // settles, and keep the session that the repoint settlement chose.
    // The channel checks again right before it hands the payload off: a
    // stale attempt sent nothing, and the worker reloads and tries again.
    let mut retry = false;
    let result = loop {
        let mut reloaded = false;
        while store.redaction_generation().started != generation {
            generation = crate::hub::settled_generation(store.as_ref()).await;
            match store.delivery_batch(&batch.key).await {
                Ok(Some(stored)) => {
                    let session = std::mem::take(&mut batch.payload.session);
                    batch.payload = stored.payload;
                    batch.payload.session = session;
                }
                Ok(None) | Err(_) => {
                    return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await;
                }
            }
            // The reload reads the batch by key whatever its state: a cut
            // or a cancel can have ended this claim, so check it after each
            // reload.
            if !still_claimed(store.as_ref(), &batch, pause.as_deref()).await {
                return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await;
            }
            reloaded = true;
            if let Some(pause) = &pause {
                pause.hold_reloaded().await;
            }
        }
        // A stale attempt can outlast the claim: a retry with no reload
        // checks it too. Otherwise send nothing more: a cancelled or cut
        // batch is never sent.
        if std::mem::replace(&mut retry, true)
            && !reloaded
            && !still_claimed(store.as_ref(), &batch, pause.as_deref()).await
        {
            return finish_unsent(store.as_ref(), &batch, pause.as_deref()).await;
        }
        let check = SendCheck {
            store: Some(Arc::clone(&store)),
            generation,
            pause: pause.as_deref(),
            progress: process::Progress::new(),
        };
        // A stop after the first byte is a cut whatever raised the
        // generation: the receiver can act on the part it got. A stop before
        // the first byte (`Stale`) sent nothing: reload and retry.
        if let Ok(result) = attempt_checked(
            &webhook,
            &fleet,
            &batch.channel.registration,
            &batch.channel.id,
            &batch.agent,
            &batch.payload,
            &batch.key,
            &check,
        )
        .await
        {
            break result;
        }
    };
    let now = Timestamp::now();
    let failure = result.failure().cloned();
    let outcome = match result {
        Attempt::Delivered => DeliveryOutcome::Delivered,
        Attempt::Dead(_) => DeliveryOutcome::Dead,
        Attempt::Cut => DeliveryOutcome::Cut,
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
    // A Cut finish is tried again a few times while the worker still holds
    // the channel: it is idempotent. If it never commits, the in-flight
    // lease stays, so no claim takes the batch, and the maintenance pass cuts
    // it after the attempt timeout (or the next start does).
    let mut delay = Duration::from_millis(100);
    for tries_left in (0..=FINISH_RETRIES).rev() {
        if store
            .finish_delivery_with_failure(&batch, outcome, failure.clone(), now)
            .await
            .is_ok()
        {
            return;
        }
        // Do not log store error text, which can contain registration
        // parameters.
        tracing::error!(channel = batch.channel.id, "delivery.record.failed");
        if outcome != DeliveryOutcome::Cut || tries_left == 0 {
            return;
        }
        if let Some(pause) = &pause {
            pause.hold_cut_retry().await;
        }
        tokio::time::sleep(delay).await;
        delay = delay.saturating_mul(4);
    }
}

/// How many times a failed Cut finish or unsent finish is tried again (with
/// waits of 0.1 s, 0.4 s and 1.6 s, plus the store's own busy wait each
/// time).
const FINISH_RETRIES: u32 = 3;

/// Whether the batch is still this attempt's to send, checked before a
/// send after a reload or a stale attempt: the lease renews (which also
/// checks that the batch is in flight on an active channel of an active
/// agent), the channel was not repointed meanwhile, and the claim is still
/// current. A mark-read can cancel the batch during the channel lookup, so
/// the claim check runs after it, and no other await follows that check
/// before the attempt starts.
async fn still_claimed(
    store: &dyn Store,
    batch: &DeliveryBatch,
    pause: Option<&SendPause>,
) -> bool {
    let unchanged = store
        .renew_delivery(batch, Timestamp::now())
        .await
        .unwrap_or(false)
        && latest_delivery_channel(store, batch.agent.id, &batch.channel.id)
            .await
            .is_some_and(|latest| {
                latest.registration == batch.channel.registration
                    && latest.pending_session.is_none()
            });
    if let Some(pause) = pause {
        pause.hold_retry().await;
    }
    unchanged && store.delivery_is_current(batch).await.unwrap_or(false)
}

/// Ends an attempt that returns before it sends anything, with one store
/// write that checks the claim and acts on it, tried again a few times: a
/// finish as a wait. When the batch is no longer this claim's (a repoint, a
/// read or a channel change cancelled it while it was in flight), that write
/// re-arms at once the rows that the cancel took from the attempt (§8.5). A
/// repoint that commits before that write is honored there, so no
/// check-then-act window is left in the worker. A batch that is still
/// current goes back for a later attempt, with no failure counted: nothing
/// went out, so it must not be left to the maintenance pass, which cuts a
/// lease that runs out.
async fn finish_unsent(store: &dyn Store, batch: &DeliveryBatch, pause: Option<&SendPause>) {
    if let Some(pause) = pause {
        pause.hold_unsent().await;
    }
    let cap = Duration::from_millis(u64::try_from(WAIT_BACKOFF_CAP_MS).unwrap_or(u64::MAX));
    let later = i64::try_from(retry_delay(batch.attempt).min(cap).as_millis())
        .unwrap_or(WAIT_BACKOFF_CAP_MS);
    let mut delay = Duration::from_millis(100);
    for tries_left in (0..=FINISH_RETRIES).rev() {
        let now = Timestamp::now();
        let next_at = Timestamp(now.0.saturating_add(later));
        if store
            .finish_delivery(batch, DeliveryOutcome::Wait { next_at }, now)
            .await
            .is_ok()
        {
            return;
        }
        tracing::error!(channel = batch.channel.id, "delivery.record.failed");
        if tries_left == 0 {
            return;
        }
        tokio::time::sleep(delay).await;
        delay = delay.saturating_mul(4);
    }
}

enum RepointSettlement {
    /// The persisted channel is current; a successful repoint supplies the
    /// session that should also be written into the frozen payload.
    Ready(Option<String>),
    /// The channel changed again or the store could not confirm settlement.
    Stale,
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
    fleet: &FleetChannel,
    agent_id: AgentId,
    channel: &mut board_core::DeliveryChannel,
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
    let current_scope = fleet
        .show_session_scope(&channel.registration, &current)
        .await;
    let pending_scope = fleet
        .show_session_scope(&channel.registration, &pending)
        .await;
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
    store
        .agent_by_token(token_digest)
        .await
        .ok()
        .flatten()
        .is_some_and(|current| {
            current.id == agent.id && current.state == board_core::AgentState::Active
        })
}

async fn deliver_probe(
    store: Arc<dyn Store>,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    lock: Arc<Mutex<()>>,
    probe: Probe,
) {
    let _guard = lock.lock().await;
    let fleet_bin = if matches!(
        &probe.channel.registration,
        DeliveryChannelRegistration::Fleet { .. }
    ) {
        probe.fleet_bin
    } else {
        None
    };
    // Run only if the whole attempt (its backstop, not just the channel's
    // timeout) can finish before the requester stops waiting.
    let attempt_limit = attempt_timeout(&probe.channel.registration);
    if probe.reply.is_closed() || tokio::time::Instant::now() + attempt_limit > probe.deadline {
        if let Ok(cursor) = store.head().await {
            let _ = probe.reply.send(TestDeliveryResult {
                channel: probe.channel.id,
                outcome: TestDeliveryOutcome::Retrying,
                cursor,
                replayed: false,
                fleet_bin,
                failure: None,
            });
        }
        return;
    }
    let mut payload =
        DeliveryPayload::test(probe.agent.clone(), probe.channel.registration.content());
    payload.session = probe.session;
    let key = format!("test-{}", rand::random::<u64>());
    let current = requester_still_valid(store.as_ref(), &probe.requester).await
        && store
            .get_agent(&board_core::AgentLookup::Id(probe.agent.id))
            .await
            .is_ok_and(|agent| {
                agent.state == board_core::AgentState::Active
                    && agent.delivery_channels.iter().any(|channel| {
                        channel.id == probe.channel.id
                            && channel.registration == probe.channel.registration
                    })
            });
    let transport = if current {
        Some(
            attempt(
                &webhook,
                &fleet,
                &probe.channel.registration,
                &probe.channel.id,
                &probe.agent,
                &payload,
                &key,
            )
            .await,
        )
    } else {
        None
    };
    let mut outcome = match &transport {
        Some(Attempt::Delivered) => TestDeliveryOutcome::Delivered,
        Some(Attempt::Retry { .. } | Attempt::Wait) => TestDeliveryOutcome::Retrying,
        // A stale requester or channel runs nothing: dead, with no failure to
        // record. A probe holds no stored text, so it is never cut.
        Some(Attempt::Dead(_) | Attempt::Cut) | None => TestDeliveryOutcome::Dead,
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
        let _ = probe.reply.send(TestDeliveryResult {
            channel: probe.channel.id,
            outcome,
            cursor,
            replayed: false,
            fleet_bin,
            failure,
        });
    }
}

/// Runs a scheduled recovery probe. A claim advances `next_probe_at`, so any
/// outcome other than a successful send can be left for the next interval.
async fn deliver_channel_probe(
    store: Arc<dyn Store>,
    webhook: WebhookChannel,
    fleet: Arc<FleetChannel>,
    lock: Arc<Mutex<()>>,
    probe: ChannelProbe,
) {
    let _guard = lock.lock().await;
    let Some(mut channel) = store
        .get_agent(&board_core::AgentLookup::Id(probe.agent.id))
        .await
        .ok()
        .filter(|agent| agent.state == board_core::AgentState::Active)
        .and_then(|agent| {
            agent.delivery_channels.into_iter().find(|channel| {
                channel.id == probe.channel.id
                    && channel.state == board_core::DeliveryChannelState::Degraded
                    && channel.registration == probe.channel.registration
            })
        })
    else {
        return;
    };
    if channel.pending_session.is_some()
        && matches!(
            settle_pending_repoint(store.as_ref(), fleet.as_ref(), probe.agent.id, &mut channel)
                .await,
            RepointSettlement::Stale
        )
    {
        return;
    }
    let still_current = store
        .get_agent(&board_core::AgentLookup::Id(probe.agent.id))
        .await
        .is_ok_and(|agent| {
            agent.state == board_core::AgentState::Active
                && agent.delivery_channels.iter().any(|current| {
                    current.id == channel.id
                        && current.state == board_core::DeliveryChannelState::Degraded
                        && current.registration == channel.registration
                })
        });
    if !still_current {
        return;
    }
    let mut payload = DeliveryPayload::test(probe.agent.clone(), channel.registration.content());
    payload.session = probe.session;
    let key = format!("probe-{}", rand::random::<u64>());
    let result = attempt(
        &webhook,
        &fleet,
        &channel.registration,
        &channel.id,
        &probe.agent,
        &payload,
        &key,
    )
    .await;
    if result == Attempt::Delivered {
        let _ = store
            .test_delivery_succeeded(probe.agent.id, &channel.id, Timestamp::now())
            .await;
    } else if let Some(failure) = result.failure() {
        // Record why the degraded channel still fails, for `agent show`.
        let _ = store
            .delivery_probe_failed(
                probe.agent.id,
                &channel.id,
                failure.clone(),
                Timestamp::now(),
            )
            .await;
    }
}

/// The most channels one agent can have (`NewAgent` validation), so one
/// nudge claims all of its degraded channels.
const MAX_AGENT_CHANNELS: u32 = 64;

/// How many due channels one scheduled claim leases into the queue.
const RECOVERY_BATCH: u32 = 16;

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
    let Ok(probes) = store
        .claim_channel_probes(Timestamp::now(), agent, limit)
        .await
    else {
        tracing::error!("delivery.probe.claim_failed");
        return false;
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

/// Starts queued recovery probes in the free recovery slots.
fn start_channel_probes(
    store: &Arc<dyn Store>,
    transports: &mut Transports,
    queue: &mut VecDeque<ChannelProbe>,
    tasks: &mut tokio::task::JoinSet<()>,
) {
    while tasks.len() < RECOVERY_SLOTS {
        let Some(probe) = queue.pop_front() else {
            break;
        };
        let lock = transports.lock(&probe.channel.id);
        tasks.spawn(deliver_channel_probe(
            Arc::clone(store),
            transports.webhook.clone(),
            Arc::clone(&transports.fleet),
            lock,
            probe,
        ));
    }
}

/// Concurrent outbox deliveries.
const DELIVERY_SLOTS: usize = 8;
/// Concurrent `test_delivery` probes. Probes have their own slots, so no
/// number of probes can hold back outbox deliveries.
const PROBE_SLOTS: usize = 2;
/// Concurrent recovery probes of degraded channels, separate from the
/// `test_delivery` slots so neither holds the other back. Due probes are
/// claimed again as soon as the queue drains, not only once a minute, so
/// the 15-minute interval holds as long as probes finish within it.
const RECOVERY_SLOTS: usize = 4;

/// Runs at most eight deliveries, two probes and four recovery probes at once. Inbox and board feeds are subscribed
/// before querying the durable outbox, closing the query/sleep race. Timers
/// exist only for due retries and minute-scale lease/retention maintenance.
pub(crate) async fn run(
    store: Arc<dyn Store>,
    config: DeliveryConfig,
    mut probes: mpsc::Receiver<Probe>,
    mut nudges: mpsc::Receiver<AgentId>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut inbox = store.inbox_feed();
    let mut events = store.feed();
    let fleet_bin = config.fleet_bin;
    let mut transports = Transports {
        webhook: WebhookChannel {
            home: config.home,
            allow_remote_https: config.allow_remote_https,
        },
        fleet: Arc::new(FleetChannel::new(fleet_bin)),
        locks: HashMap::new(),
    };
    let mut tasks = tokio::task::JoinSet::new();
    let mut probe_tasks = tokio::task::JoinSet::new();
    let mut recovery_tasks = tokio::task::JoinSet::new();
    let mut recovery_queue = VecDeque::new();
    let mut nudges_open = true;
    // Whether due probes may be waiting: set by each maintenance tick, and
    // kept while scheduled claims come back full.
    let mut probes_due = false;
    let mut maintenance = Timestamp(0);
    while !*shutdown.borrow() {
        let now = Timestamp::now();
        let maintenance_due = now >= maintenance;
        if maintenance_due {
            if store.maintain_deliveries(now).await.is_err() {
                tracing::error!("delivery.maintenance.failed");
            }
            maintenance = Timestamp(now.0.saturating_add(60_000));
        }
        while probe_tasks.len() < PROBE_SLOTS && !*shutdown.borrow() {
            let Ok(probe) = probes.try_recv() else {
                break;
            };
            let lock = transports.lock(&probe.channel.id);
            probe_tasks.spawn(deliver_probe(
                Arc::clone(&store),
                transports.webhook.clone(),
                Arc::clone(&transports.fleet),
                lock,
                probe,
            ));
        }
        probes_due |= maintenance_due;
        if probes_due && recovery_queue.is_empty() {
            probes_due = claim_channel_probes(store.as_ref(), &mut recovery_queue, None).await;
        }
        start_channel_probes(
            &store,
            &mut transports,
            &mut recovery_queue,
            &mut recovery_tasks,
        );
        let mut store_failed = false;
        while tasks.len() < DELIVERY_SLOTS && !*shutdown.borrow() {
            // Noted before the claim reads the frozen payload.
            let generation = store.redaction_generation().finished;
            match store
                .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
                .await
            {
                Ok(Some(batch)) => {
                    let lock = transports.lock(&batch.channel.id);
                    tasks.spawn(deliver_batch(
                        Arc::clone(&store),
                        transports.webhook.clone(),
                        Arc::clone(&transports.fleet),
                        lock,
                        batch,
                        generation,
                        None,
                    ));
                }
                Ok(None) => break,
                Err(_) => {
                    store_failed = true;
                    break;
                }
            }
        }
        let now = Timestamp::now();
        let due = if tasks.len() < DELIVERY_SLOTS && !store_failed {
            store
                .next_delivery_due(&board_store::ChannelExclusion::new())
                .await
                .ok()
                .flatten()
                .map_or(maintenance, |due| due.min(maintenance))
        } else {
            maintenance
        };
        let delay = if store_failed {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(u64::try_from(due.0.saturating_sub(now.0)).unwrap_or(0))
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => {},
            result = tasks.join_next(), if !tasks.is_empty() => {
                if result.is_some_and(|result| result.is_err()) {
                    tracing::error!("delivery.task.failed");
                }
            }
            result = probe_tasks.join_next(), if !probe_tasks.is_empty() => {
                if result.is_some_and(|result| result.is_err()) {
                    tracing::error!("delivery.probe.failed");
                }
            }
            probe = probes.recv(), if probe_tasks.len() < PROBE_SLOTS => {
                if let Some(probe) = probe {
                    let lock = transports.lock(&probe.channel.id);
                    probe_tasks.spawn(deliver_probe(
                        Arc::clone(&store),
                        transports.webhook.clone(),
                        Arc::clone(&transports.fleet),
                        lock,
                        probe,
                    ));
                } else {
                    break;
                }
            }
            result = recovery_tasks.join_next(), if !recovery_tasks.is_empty() => {
                if result.is_some_and(|result| result.is_err()) {
                    tracing::error!("delivery.recovery.failed");
                }
            }
            agent = nudges.recv(), if nudges_open => match agent {
                Some(agent) => {
                    claim_channel_probes(store.as_ref(), &mut recovery_queue, Some(agent)).await;
                }
                None => nudges_open = false,
            },
            result = inbox.recv() => { if result.is_err() { inbox = store.inbox_feed(); } },
            result = events.recv() => { if result.is_err() { events = store.feed(); } },
            () = tokio::time::sleep(delay) => {},
        }
    }
    // Stop claiming, finish bounded attempts and their outcome transactions.
    // If the process itself is killed, the next start cuts each attempt that
    // was in flight (fail closed).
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
        let (sender, receiver) = mpsc::channel(32);
        let (nudge_sender, nudges) = mpsc::channel(64);
        self.delivery
            .set(sender)
            .map_err(|_| ApiError::internal("delivery worker already started"))?;
        self.delivery_nudges
            .set(nudge_sender)
            .map_err(|_| ApiError::internal("delivery worker already started"))?;
        self.start_expiry_sweeper();
        Ok(tokio::spawn(run(
            Arc::clone(self.store()),
            config,
            receiver,
            nudges,
            self.shutdown_receiver(),
        )))
    }
}
