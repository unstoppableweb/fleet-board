//! `events/stream` (ADR 0002, "M2 Events"; the draft's push delivery).
//!
//! One loop for each stream, on the poll code: read one page after the
//! cursor, send its events, and when the log has nothing more, wait until
//! it moves or the heartbeat is due. A stream holds at most one page, and
//! reads the next one only after the transport took the previous events,
//! so a slow reader never makes it buffer: the board's hub is pull-based
//! and never waits for a stream, and a stream that falls behind resumes
//! by seq, or reports a gap. A send that the transport does not take in
//! time ends the stream; the client reconnects with its last cursor.

use std::time::Duration;

use board_protocol::{ApiError, ErrorCode as ApiCode};
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use rmcp::model::{CustomNotification, ServerNotification};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{EventCursor, POLL_DEADLINE, Request, open, read_page, watch};
use crate::backend::Backend;

/// The draft's correlation key: the `events/stream` request id.
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// Daemon errors in a row that end a stream.
const MAX_ERRORS: u32 = 3;

/// A stream's clock: the heartbeat interval and the send deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTiming {
    /// A heartbeat is sent after this long without another notification
    /// (the draft asks for one at least every 30 s).
    pub heartbeat: Duration,
    /// The longest one notification may wait for the transport.
    pub send_deadline: Duration,
    /// A test's control of the idle wait's heartbeat: with it, the idle
    /// wait's heartbeat fires only on [`ManualHeartbeat::beat`] and never
    /// on the clock. Built only with `test-support`.
    #[cfg(feature = "test-support")]
    pub manual_heartbeat: Option<ManualHeartbeat>,
}

impl Default for StreamTiming {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            send_deadline: Duration::from_secs(30),
            #[cfg(feature = "test-support")]
            manual_heartbeat: None,
        }
    }
}

/// A test's heartbeat for the idle wait of each stream that uses it
/// ([`StreamTiming::manual_heartbeat`]). Built only with `test-support`.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy)]
pub struct ManualHeartbeat(&'static tokio::sync::Notify);

#[cfg(feature = "test-support")]
impl ManualHeartbeat {
    /// A new control. It lives until the process ends.
    #[must_use]
    pub fn new() -> Self {
        Self(Box::leak(Box::new(tokio::sync::Notify::new())))
    }

    /// Fires the heartbeat of each stream that waits idle with this
    /// control at the time of the call. A stream that does not wait idle
    /// at that time does not keep the beat.
    pub fn beat(&self) {
        self.0.notify_waiters();
    }
}

#[cfg(feature = "test-support")]
impl Default for ManualHeartbeat {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "test-support")]
impl PartialEq for ManualHeartbeat {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

#[cfg(feature = "test-support")]
impl Eq for ManualHeartbeat {}

/// The idle wait's heartbeat: the clock.
#[cfg(not(feature = "test-support"))]
fn heartbeat_due<'a>(
    beat: std::pin::Pin<&'a mut tokio::time::Sleep>,
    _: &StreamTiming,
) -> std::pin::Pin<&'a mut tokio::time::Sleep> {
    beat
}

/// The idle wait's heartbeat: the clock, or a test's manual heartbeat. The
/// manual heartbeat's wait registers when this call makes it, before the
/// idle wait polls any branch.
#[cfg(feature = "test-support")]
fn heartbeat_due<'a>(
    beat: std::pin::Pin<&'a mut tokio::time::Sleep>,
    timing: &StreamTiming,
) -> futures::future::Either<
    tokio::sync::futures::Notified<'static>,
    std::pin::Pin<&'a mut tokio::time::Sleep>,
> {
    match timing.manual_heartbeat {
        Some(manual) => futures::future::Either::Left(manual.0.notified()),
        None => futures::future::Either::Right(beat),
    }
}

/// Why a stream stopped before it could send its final result.
#[derive(Clone)]
enum End {
    /// The client cancelled the request.
    Cancelled,
    /// The transport did not take a notification in time, or is closed.
    Gone,
    /// Every stream of the agent must end (a revocation or a shutdown).
    Ended(ApiError),
    /// [`MAX_ERRORS`] daemon errors in a row; `terminated` was sent.
    Failed,
    /// The revocation watch failed (not a revocation): the stream cannot
    /// know that its credential still holds, so it stops at once and ends
    /// with a retryable error, never the normal result (#174 Table S, S1).
    Blind(ApiError),
    /// The revocation watch cannot watch any more and is deciding how the
    /// stream ends ([`Backend::revoked`] set `closed`): nothing more goes
    /// out, and the watch's end replaces this one (#174 re-check 4).
    Closed,
}

/// The end watch of one stream: a shutdown, a revocation that the backend
/// watches in [`Backend::ended`], or a revocation of the stream's credential
/// ([`Backend::revoked`]). Made once per stream and shared by every wait and
/// send, so it also runs while the stream sends a page (R3-D02).
type EndWatch<'a> = Shared<BoxFuture<'a, End>>;

/// Sends a stream's notifications, each within the send deadline.
struct Sender<'a, B> {
    backend: &'a B,
    context: &'a RequestContext<RoleServer>,
    id: Value,
    timing: StreamTiming,
    end: EndWatch<'a>,
    /// Set by the revocation watch as soon as it cannot watch
    /// ([`Backend::revoked`]).
    closed: watch::Receiver<bool>,
}

/// Returns once the revocation watch set `closed`. The watch runs in the
/// stream's own task (inside its end future), so it can set `closed` only
/// while that future is polled: a select that polls the end first and this
/// right after it sees a `closed` set in the same poll. A watch that ends
/// (or a backend that never watches) drops its sender: that is not a
/// closure, so this then never returns.
async fn closed(closed: &watch::Receiver<bool>) {
    let mut closed = closed.clone();
    if closed.wait_for(|closed| *closed).await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl<B: Backend> Sender<'_, B> {
    /// Sends one `notifications/events/*` with the subscription id. A
    /// revocation or a shutdown stops the send. So does a revocation watch
    /// that cannot watch any more (`closed`): no event, gap notice,
    /// heartbeat or error goes out after it (#174 re-check 4, D01).
    ///
    /// ONE select does it, in this order on every poll: the end watch
    /// (which may set `closed`), then `closed`, then the send. So a
    /// `closed` set in this poll wins before the send runs, and a send that
    /// waits (rmcp's queue is full) checks again each time it resumes.
    /// rmcp commits a notification when it enqueues it (its first ready
    /// poll); a frame enqueued before `closed` is seen still leaves.
    async fn send(&self, method: &'static str, params: Value) -> Result<(), End> {
        tokio::select! {
            biased;
            end = self.end.clone() => Err(end),
            () = closed(&self.closed) => Err(End::Closed),
            sent = self.send_last(method, params) => sent,
        }
    }

    /// Whether the revocation watch set `closed`.
    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Sends one notification within the send deadline, also after the
    /// stream ended (the `terminated` that says why).
    async fn send_last(&self, method: &'static str, mut params: Value) -> Result<(), End> {
        if let Value::Object(object) = &mut params {
            object.insert("_meta".to_owned(), json!({ SUBSCRIPTION_ID: self.id }));
        }
        let notification =
            ServerNotification::CustomNotification(CustomNotification::new(method, Some(params)));
        tokio::select! {
            biased;
            () = self.context.ct.cancelled() => Err(End::Cancelled),
            sent = tokio::time::timeout(
                self.timing.send_deadline,
                self.context.peer.send_notification(notification),
            ) => match sent {
                Ok(Ok(())) => Ok(()),
                // Stalled or closed: nothing more can reach the reader.
                Ok(Err(_)) | Err(_) => Err(End::Gone),
            },
        }
    }

    /// The `terminated` notification: the subscription ended, and why.
    async fn terminated(&self, error: &ApiError) {
        let _ = self
            .send_last(
                "notifications/events/terminated",
                json!({ "error": stream_error(error) }),
            )
            .await;
    }

    async fn active(&self, cursor: &EventCursor, truncated: bool) -> Result<(), End> {
        self.send(
            "notifications/events/active",
            json!({ "cursor": cursor.encode(), "truncated": truncated }),
        )
        .await
    }

    async fn error(&self, method: &'static str, error: &ApiError) -> Result<(), End> {
        self.send(method, json!({ "error": stream_error(error) }))
            .await
    }
}

/// A read that did not finish within [`POLL_DEADLINE`] (retryable).
fn deadline_error() -> ApiError {
    ApiError::new(
        ApiCode::Timeout,
        format!("the read did not finish in {} s", POLL_DEADLINE.as_secs()),
    )
}

/// A daemon error as the draft's nested `error` (redacted).
/// The same code and `data` (`reason`, `retryable`, `details`) as a poll's
/// JSON-RPC error ([`super::daemon_error`]), so a client handles both alike.
fn stream_error(error: &ApiError) -> Value {
    let error = super::daemon_error(error.clone());
    json!({
        "code": error.code.0,
        "message": error.message,
        "data": error.data,
    })
}

/// Whether a daemon error ends the subscription, not only one read.
fn ends_subscription(error: &ApiError) -> bool {
    matches!(error.code, ApiCode::Unauthorized | ApiCode::Forbidden)
}

/// Runs one `events/stream` until the client cancels it, the transport
/// stops taking notifications, the agent's credential is revoked or the
/// daemon shuts down. An invalid subscription is a JSON-RPC error, before
/// any notification.
/// `permit` is the stream's slot under the agent's and the daemon's caps;
/// the stream frees it as soon as its revocation watch cannot watch, not
/// after the watch has decided how it ends (#174 re-check 4).
pub(crate) async fn run<B: Backend, P: Send>(
    backend: &B,
    params: Option<Value>,
    context: &RequestContext<RoleServer>,
    timing: StreamTiming,
    permit: P,
) -> Result<Value, ErrorData> {
    let request = Request::parse(params)?;
    // The stream is bound to the credential it starts with: the epoch is
    // noted before the startup reads, so a credential change during them
    // ends the stream (#174 gate, item 3).
    let epoch = backend.credential_epoch();
    // The start has the limits of a poll: its deadline, and an end at once
    // on a revocation or a shutdown.
    let opened = tokio::select! {
        biased;
        error = backend.ended() => return Err(super::daemon_error(error)),
        // A cancellation during the start frees the permit at once.
        () = context.ct.cancelled() => return Err(super::daemon_error(ApiError::unavailable(
            "the client cancelled the stream",
            true,
        ))),
        opened = tokio::time::timeout(
            POLL_DEADLINE,
            async {
                let opened = open(backend, &request, super::Bound::To(epoch)).await?;
                if matches!(&request.parsed.subscription, super::Subscription::Board(_)) {
                    backend.note_board_subscription(&opened.cursor.targets.boards)
                        .await.map_err(super::daemon_error)?;
                }
                Ok::<_, ErrorData>(opened)
            },
        ) => match opened {
            Ok(opened) => opened?,
            Err(_) => return Err(super::daemon_error(deadline_error())),
        },
    };
    // The start's reads are bound to the epoch noted above, and the epoch is
    // checked again before `active` (#174 Table S, S2).
    if backend.credential_epoch() != epoch {
        return Err(super::daemon_error(ApiError::unauthorized(
            "the agent credential changed while the stream started",
        )));
    }
    let (watch_closed, closed) = watch::channel(false);
    // The revocation watch alone: once it set `closed`, only its end (or a
    // cancellation) decides how the stream ends (#174 re-check 5).
    let revoked: EndWatch<'_> = async move {
        let error = backend.revoked(watch_closed).await;
        if error.code == ApiCode::Unauthorized {
            End::Ended(error)
        } else {
            End::Blind(error)
        }
    }
    .boxed()
    .shared();
    let end = {
        let revoked = revoked.clone();
        async move {
            tokio::select! {
                error = backend.ended() => End::Ended(error),
                end = revoked => end,
            }
        }
    }
    .boxed()
    .shared();
    let sender = Sender {
        backend,
        context,
        id: serde_json::to_value(&context.id).unwrap_or(Value::Null),
        timing,
        end,
        closed,
    };
    let mut end = follow(&sender, &request, &opened, epoch).await;
    if sender.is_closed() && !matches!(end, End::Cancelled) {
        // The watch cannot watch: the stream frees its permit now, and the
        // watch's end (it decides between a revocation and a lost
        // connection) replaces whatever ended the stream. Only a
        // cancellation can interrupt that bounded decision: a daemon
        // shutdown during it does not (#174 re-checks 4 and 5).
        drop(permit);
        end = tokio::select! {
            biased;
            () = context.ct.cancelled() => End::Cancelled,
            end = revoked => end,
        };
    }
    let outcome = match &end {
        End::Cancelled => "cancelled",
        End::Closed => "closed",
        End::Gone => "gone",
        End::Ended(error) if ends_subscription(error) => "terminated",
        End::Ended(_) => "ended",
        End::Failed => "failed",
        End::Blind(_) => "blind",
    };
    // Never log arguments, cursors or payloads.
    tracing::debug!(outcome, "mcp.events.stream");
    match end {
        // Base MCP: no response to a cancelled request.
        End::Cancelled => Err(ErrorData::new(
            rmcp::model::ErrorCode::INTERNAL_ERROR,
            "the client cancelled the stream",
            None,
        )),
        // The watch failed: a retryable error, so the client reconnects with
        // its cursor (S1).
        End::Blind(error) => Err(super::daemon_error(error)),
        // Not reached: a closed stream takes the watch's end above.
        End::Closed => Err(super::daemon_error(ApiError::unavailable(
            "the stream cannot watch its credential; reconnect with the cursor",
            true,
        ))),
        End::Ended(error) if ends_subscription(&error) => {
            sender.terminated(&error).await;
            Ok(json!({ "_meta": {} }))
        }
        // A credential change still pending at the backend's bound: the
        // retryable error, never an ordinary result, also when the change
        // ends while this last frame waits to leave.
        End::Ended(error) if error == ApiError::credential_change_pending() => {
            Err(super::daemon_error(error))
        }
        // A shutdown, or a reader that is gone: the subscription still
        // holds, and the client reconnects with its cursor.
        End::Ended(_) | End::Gone | End::Failed => Ok(json!({ "_meta": {} })),
    }
}

/// The stream loop; it returns only when the stream must stop.
async fn follow<B: Backend>(
    sender: &Sender<'_, B>,
    request: &Request,
    opened: &super::Opened,
    epoch: u64,
) -> End {
    let backend = sender.backend;
    let context = sender.context;
    let heartbeat = sender.timing.heartbeat;
    // The stream is bound to the credential it started with (#174 review
    // run 2, R2-D04): a refresh, or a revocation, ends it.
    let rebound = || {
        (backend.credential_epoch() != epoch).then(|| {
            End::Ended(ApiError::unauthorized(
                "the agent credential changed during the stream",
            ))
        })
    };
    let mut cursor = opened.cursor.resumed();
    if let Err(end) = sender.active(&cursor, false).await {
        return end;
    }
    let beat = tokio::time::sleep(heartbeat);
    tokio::pin!(beat);
    let mut errors = 0;
    // Read first: a cursor from a reconnect may have events waiting.
    let mut read = true;
    // After a daemon error, wait for the next tick before the next read.
    let mut backoff = false;
    loop {
        if let Some(end) = rebound() {
            return end;
        }
        if read {
            read = false;
            // A delete or a purge that starts after this read drops the
            // rest of the page (R2-D01).
            let noted = backend.redaction_generation().map(|(_, finished)| finished);
            let page = tokio::select! {
                biased;
                end = sender.end.clone() => return end,
                () = closed(&sender.closed) => return End::Closed,
                () = context.ct.cancelled() => return End::Cancelled,
                page = tokio::time::timeout(
                    POLL_DEADLINE,
                    read_page(backend, request, opened, &cursor, super::Bound::To(epoch)),
                ) => page.unwrap_or_else(|_| Err(deadline_error())),
            };
            match page {
                Ok(page) => {
                    errors = 0;
                    let sent = !page.events.is_empty() || page.truncated;
                    // Each gap where it occurs: `active` with the cursor of its
                    // last skipped entry, before the events after it.
                    let mut gaps = page.gaps.iter().peekable();
                    let mut last_sent = None;
                    let mut redacted = false;
                    for (index, event) in page.events.into_iter().enumerate() {
                        if redaction_started(backend, noted) {
                            redacted = true;
                            break;
                        }
                        // A credential change while the page is sent ends
                        // the stream before the next frame (R3-D02). The
                        // check runs right before each send, with no await
                        // between them: a change during a gap notice's send
                        // is seen before the event after it (#174 r4,
                        // R4-D03).
                        while let Some((_, at)) = gaps.next_if(|(before, _)| *before == index) {
                            if let Some(end) = rebound() {
                                return end;
                            }
                            if let Err(end) = sender.active(at, true).await {
                                return end;
                            }
                        }
                        if let Some(end) = rebound() {
                            return end;
                        }
                        if let Err(end) = sender.send("notifications/events/event", event).await {
                            return end;
                        }
                        last_sent = page.positions.get(index).copied();
                    }
                    if redacted {
                        // The page may hold removed text: read it again,
                        // redacted, from the last event sent.
                        settle(backend).await;
                        if let Some(at) = last_sent {
                            cursor = cursor.at(at);
                        }
                        beat.as_mut().reset(Instant::now() + heartbeat);
                        read = true;
                        continue;
                    }
                    for (_, at) in gaps {
                        if let Some(end) = rebound() {
                            return end;
                        }
                        if let Err(end) = sender.active(at, true).await {
                            return end;
                        }
                    }
                    cursor = page.next;
                    if sent {
                        beat.as_mut().reset(Instant::now() + heartbeat);
                    }
                    // Pages that send nothing (events that the filters drop)
                    // never go past the heartbeat: a backlog of full pages
                    // (R2-D05), and partial pages that each wake brings, as
                    // the biased wait polls the wake first (R3-D05). The
                    // deadline, not `is_elapsed`: the timer is not polled
                    // while the stream reads.
                    if beat.deadline() <= Instant::now() {
                        if let Err(end) = sender
                            .send(
                                "notifications/events/heartbeat",
                                json!({ "cursor": cursor.encode() }),
                            )
                            .await
                        {
                            return end;
                        }
                        beat.as_mut().reset(Instant::now() + heartbeat);
                    }
                    if page.has_more {
                        read = true;
                        continue;
                    }
                }
                Err(error) => {
                    if let Some(end) = failed(sender, &error, &mut errors).await {
                        return end;
                    }
                    backoff = true;
                }
            }
        }
        // The idle wait polls the end watch and `closed` too, so a watch that
        // loses its connection while nothing is sent ends the stream at once
        // (#174 re-check 4).
        tokio::select! {
            biased;
            end = sender.end.clone() => return end,
            () = closed(&sender.closed) => return End::Closed,
            () = context.ct.cancelled() => return End::Cancelled,
            moved = backend.log_moved(watch(&cursor)), if !backoff => match moved {
                Ok(()) => read = true,
                Err(error) => {
                    if let Some(end) = failed(sender, &error, &mut errors).await {
                        return end;
                    }
                    backoff = true;
                }
            },
            () = heartbeat_due(beat.as_mut(), &sender.timing) => {
                if backoff {
                    backoff = false;
                    read = true;
                } else if let Err(end) = sender
                    .send("notifications/events/heartbeat", json!({ "cursor": cursor.encode() }))
                    .await
                {
                    return end;
                }
                beat.as_mut().reset(Instant::now() + heartbeat);
            }
        }
    }
}

/// Whether a delete or a purge started after the page read that noted
/// `noted` (the generation's `finished` count then).
fn redaction_started<B: Backend>(backend: &B, noted: Option<u64>) -> bool {
    noted.is_some_and(|noted| {
        backend
            .redaction_generation()
            .is_some_and(|(started, _)| started != noted)
    })
}

/// Waits, at most [`POLL_DEADLINE`], until no redacting write is between
/// its start and its commit, so the next read sees the redacted rows.
async fn settle<B: Backend>(backend: &B) {
    let settled = async {
        while backend
            .redaction_generation()
            .is_some_and(|(started, finished)| started != finished)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let _ = tokio::time::timeout(POLL_DEADLINE, settled).await;
}

/// Counts a daemon error. A revocation ends the subscription at once;
/// other errors are reported and retried, and [`MAX_ERRORS`] in a row end
/// it. `None` while the stream goes on.
async fn failed<B: Backend>(
    sender: &Sender<'_, B>,
    error: &ApiError,
    errors: &mut u32,
) -> Option<End> {
    if ends_subscription(error) {
        return Some(End::Ended(error.clone()));
    }
    *errors += 1;
    if *errors >= MAX_ERRORS {
        // The `terminated` for the errors goes out only while the watch
        // still watches: a `closed` (or an end) seen first wins, and the
        // watch's end replaces this one (#174 re-check 4).
        return Some(tokio::select! {
            biased;
            end = sender.end.clone() => end,
            () = closed(&sender.closed) => End::Closed,
            () = sender.terminated(error) => End::Failed,
        });
    }
    sender
        .error("notifications/events/error", error)
        .await
        .err()
}
