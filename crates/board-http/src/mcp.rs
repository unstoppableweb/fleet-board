//! `/mcp`: MCP over Streamable HTTP, stateless (ADR 0002, "HTTP: `/mcp` on
//! boardd"). Served only with `boardd --mcp-http`.
//!
//! `guard` has already authenticated the request as an agent (never the
//! local administrator). Each request gets its own MCP server over a backend
//! bound to that agent: every tool goes through `Board::dispatch` with the
//! agent's credential, and a read or a replay re-checks the credential before
//! it answers, as `/api/v1/rpc` does. The agent's call and wait caps are
//! shared across its requests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::http::{self, StatusCode, header};
use axum::response::{IntoResponse, Response};
use board_core::{
    AgentId, AgentLookup, BoardId, BoardRef, Cursor, EventBody, IdempotencyKey, InboxEventBody,
    ItemChange, ItemId, ItemKind, ItemRef, MessageSummary, Status, StatusCategory, StatusId,
    StatusName, StatusSnapshot, Topic,
};
use board_daemon::{Authenticated, Board, InboxHubItem};
use board_mcp::{
    Backend, DaemonLimits, InboxWaitFilter, InboxWaitMatch, LogWatch, McpServer, MissedFlag,
    SharedLimits, StreamTiming, TaskCondition, TaskWaitEnd, TaskWaitTarget, Toolsets,
};
use board_protocol::rpc::{
    GetAgentMethod, GetAgentParams, GetBoardMethod, GetBoardParams, GetItemMethod, GetItemParams,
    ListInboxMethod, ListInboxParams, ListStatusesMethod, ListStatusesParams, Method,
};
use board_protocol::{
    ApiError, ErrorCode, EventEnvelope, InboxEventEnvelope, Manifest, Request, RequestBody,
    RequestMeta,
};
use board_store::{EventFilter, VisibilityScope};
use futures::StreamExt as _;
use rmcp::model::{CancelledNotificationParam, RequestId};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use super::{
    LastCheck, ReplyKind, api_error, first_run_unchecked, is_placeholder_attachment_delete,
    needs_credential_recheck, percent_decode_utf8, release_deadline, wait_revoked, wait_shutdown,
};

/// The `/mcp` request body cap (ADR 0002, "Limits"), refused before parsing.
pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Request bodies being read at once, for one agent and for the daemon
/// (ADR 0002, "Limits"). An upload holds its permit only while its body is
/// read, before the call caps apply.
pub(crate) const MAX_AGENT_UPLOADS: usize = 16;
/// See [`MAX_AGENT_UPLOADS`].
pub(crate) const MAX_DAEMON_UPLOADS: usize = 256;
/// The longest a request body may take to arrive (ADR 0002, "Limits").
pub(crate) const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The `WWW-Authenticate` challenge on a `/mcp` 401 (ADR 0002, "Errors").
pub(crate) const CHALLENGE: &str = "Bearer realm=\"fleet-board\"";

/// Per-agent call and wait caps, shared by every request of the agent, with
/// one daemon-wide wait cap.
#[derive(Debug)]
pub(crate) struct McpLimits {
    agents: Mutex<HashMap<AgentId, SharedLimits>>,
    daemon: DaemonLimits,
    /// Tool calls in progress, by agent and JSON-RPC request id, so a
    /// `notifications/cancelled` (a separate stateless request, which rmcp
    /// ignores) can end its call. Each entry carries a generation, so a
    /// finished call never removes a newer one with the same id.
    calls: Mutex<HashMap<(AgentId, RequestId), (u64, CancellationToken)>>,
    generation: AtomicU64,
    /// Request bodies being read, per agent and for the daemon.
    uploads: Mutex<HashMap<AgentId, Arc<Semaphore>>>,
    daemon_uploads: Arc<Semaphore>,
    /// The longest a request body may take to arrive ([`BODY_READ_TIMEOUT`];
    /// a test sets its own, so its checks do not race real time).
    body_timeout: std::time::Duration,
    /// The `events/stream` clock (a test shortens the send deadline).
    stream_timing: StreamTiming,
    /// The longest a stream frame, an open wait or a stream waits for the
    /// outcome of a pending credential change ([`CHANGE_WAIT`]).
    credential_wait: std::time::Duration,
}

/// The `/mcp` settings a test may change, so its checks never race real
/// time and never need the full caps.
#[derive(Debug, Clone, Copy)]
pub struct McpTuning {
    /// The request body deadline.
    pub body_timeout: std::time::Duration,
    /// The `events/stream` heartbeat and send deadline.
    pub stream_timing: StreamTiming,
    /// The daemon-wide cap on open event streams.
    pub daemon_streams: usize,
    /// The longest a stream frame, an open wait or a stream waits for the
    /// outcome of a pending credential change of its agent before it ends
    /// retryable ([`CHANGE_WAIT`], 10 s by default).
    pub credential_wait: std::time::Duration,
}

impl Default for McpTuning {
    fn default() -> Self {
        Self {
            body_timeout: BODY_READ_TIMEOUT,
            stream_timing: StreamTiming::default(),
            daemon_streams: board_mcp::MAX_DAEMON_STREAMS,
            credential_wait: CHANGE_WAIT,
        }
    }
}

impl McpLimits {
    /// The waits that `agent` has open now (0 for an agent with no limits
    /// yet). A read only, for tests.
    #[cfg(feature = "test-support")]
    pub(crate) fn open_waits(&self, agent: AgentId) -> usize {
        self.agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&agent)
            .map_or(0, SharedLimits::open_waits)
    }

    pub(crate) fn new() -> Self {
        Self::with_tuning(McpTuning::default())
    }

    pub(crate) fn with_tuning(tuning: McpTuning) -> Self {
        let McpTuning {
            body_timeout,
            stream_timing,
            daemon_streams,
            credential_wait,
        } = tuning;
        Self {
            agents: Mutex::new(HashMap::new()),
            daemon: DaemonLimits::with_streams(daemon_streams),
            calls: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            uploads: Mutex::new(HashMap::new()),
            daemon_uploads: Arc::new(Semaphore::new(MAX_DAEMON_UPLOADS)),
            body_timeout,
            stream_timing,
            credential_wait,
        }
    }

    /// The permits an upload holds while its body is read, or `None` over
    /// the agent's or the daemon's cap.
    fn upload(
        &self,
        agent: AgentId,
    ) -> Option<(
        tokio::sync::OwnedSemaphorePermit,
        tokio::sync::OwnedSemaphorePermit,
    )> {
        let per_agent = Arc::clone(
            self.uploads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(agent)
                .or_insert_with(|| Arc::new(Semaphore::new(MAX_AGENT_UPLOADS))),
        );
        let agent_permit = per_agent.try_acquire_owned().ok()?;
        let daemon_permit = Arc::clone(&self.daemon_uploads).try_acquire_owned().ok()?;
        Some((agent_permit, daemon_permit))
    }

    fn calls(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(AgentId, RequestId), (u64, CancellationToken)>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers a tool call in progress; the call ends when the guard drops.
    /// `None` when the agent already has a call in progress with this id:
    /// a cancellation must name exactly one call.
    fn register(
        &self,
        agent: AgentId,
        id: RequestId,
    ) -> Option<(CallRegistration<'_>, CancellationToken)> {
        let token = CancellationToken::new();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let key = (agent, id);
        match self.calls().entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => return None,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((generation, token.clone()));
            }
        }
        let registration = CallRegistration {
            limits: self,
            key,
            generation,
        };
        Some((registration, token))
    }

    /// The token of the agent's own call with this request id, if it runs.
    fn token(&self, agent: AgentId, id: RequestId) -> Option<CancellationToken> {
        self.calls()
            .get(&(agent, id))
            .map(|(_, token)| token.clone())
    }

    /// Cancels the agent's own call with this request id, if it runs.
    fn cancel(&self, agent: AgentId, id: RequestId) {
        if let Some(token) = self.token(agent, id) {
            token.cancel();
        }
    }

    fn for_agent(&self, agent: AgentId) -> SharedLimits {
        let mut agents = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        agents
            .entry(agent)
            .or_insert_with(|| SharedLimits::for_agent(&self.daemon))
            .clone()
    }
}

/// Removes a finished call from [`McpLimits`] on drop.
struct CallRegistration<'a> {
    limits: &'a McpLimits,
    key: (AgentId, RequestId),
    generation: u64,
}

impl Drop for CallRegistration<'_> {
    fn drop(&mut self) {
        let mut calls = self.limits.calls();
        if calls
            .get(&self.key)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            calls.remove(&self.key);
        }
    }
}

/// Serves one `/mcp` request for `auth`. Every response, early refusals
/// included, passes through [`redact_response`].
pub(crate) async fn serve(
    board: Arc<Board>,
    limits: &McpLimits,
    auth: Authenticated,
    request: http::Request<Body>,
    hold: Option<crate::test_support::Hold>,
) -> Response {
    let hosted = board.hosted_read_member(&auth.actor()).is_some();
    let calls = Arc::new(Calls::default());
    let reply = serve_request(board, limits, auth, request, hold, Arc::clone(&calls)).await;
    let mut response = redact_response(reply).await;
    if hosted {
        let check = calls.release();
        response.extensions_mut().insert(LastCheck::Hosted {
            kind: check.kind.unwrap_or(ReplyKind::Global),
            item_deletes_watched: check.item_deletes_watched == Some(true),
            deadline: Some(check.deadline.unwrap_or_else(release_deadline)),
            noted: calls.generation(),
            visibility: check.visibility.clone(),
            own: check.own,
        });
    }
    response
}

async fn serve_request(
    board: Arc<Board>,
    limits: &McpLimits,
    auth: Authenticated,
    request: http::Request<Body>,
    hold: Option<crate::test_support::Hold>,
    calls: Arc<Calls>,
) -> Response {
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BODY_BYTES as u64) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(board_protocol::Response::Err(ApiError::invalid_request(
                format!("the request body exceeds {MAX_BODY_BYTES} bytes"),
            ))),
        )
            .into_response();
    }
    let toolsets = match toolsets(request.uri()) {
        Ok(toolsets) => toolsets,
        Err(error) => return api_error(error),
    };
    // Read the body (within the cap, also when chunked) to route a
    // cancellation to the call it names, then hand it to rmcp unchanged.
    let (parts, body) = request.into_parts();
    let client_session = crate::client_session(&parts.headers);
    // Uploads are admitted within caps, read within a deadline, and end at
    // once on a revoked token or a daemon shutdown, so a stalled upload can
    // neither exhaust the daemon nor hold its shutdown.
    let Some(upload) = limits.upload(auth.agent.id) else {
        return api_error(ApiError::rate_limited(format!(
            "at most {MAX_AGENT_UPLOADS} request bodies per agent and {MAX_DAEMON_UPLOADS} in all may upload at once"
        )));
    };
    if let Some(hold) = &hold {
        hold.at_body_read().await;
    }
    let hosted = board.hosted_read_member(&auth.actor()).is_some();
    // Hosted, only a confirmed revocation ends the body read. A pending or
    // unknown credential change does not: the reply's release decision
    // answers it.
    let refusal = async {
        let revoked = "the agent token was revoked during the request";
        if hosted {
            wait_confirmed_revocation(&auth).await;
        } else {
            wait_revoked(auth.revoked.clone()).await;
        }
        flag_refusal(&auth, revoked)
    };
    let read = tokio::select! {
        biased;
        error = refusal => {
            return refused_before_dispatch(&auth, error);
        }
        () = wait_shutdown(board.shutdown_receiver()) => {
            return api_error(ApiError::unavailable("the board daemon is shutting down", true));
        }
        () = tokio::time::sleep(limits.body_timeout) => {
            return (
                StatusCode::REQUEST_TIMEOUT,
                axum::Json(board_protocol::Response::Err(ApiError::with_details(
                    ErrorCode::Timeout,
                    format!("the request body did not arrive within {} ms", limits.body_timeout.as_millis()),
                    None,
                    true,
                ))),
            )
                .into_response();
        }
        read = axum::body::to_bytes(body, MAX_BODY_BYTES) => read,
    };
    drop(upload);
    let Ok(bytes) = read else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(board_protocol::Response::Err(ApiError::invalid_request(
                format!("the request body exceeds {MAX_BODY_BYTES} bytes or could not be read"),
            ))),
        )
            .into_response();
    };
    let mut cancel = CancellationToken::new();
    let mut _registration = None;
    // A cancellation applies only once rmcp has accepted the notification,
    // so a refused request (a bad protocol version or media type) cancels
    // nothing.
    let mut cancels = None;
    let mut events_stream = false;
    if let Ok(Value::Object(message)) = serde_json::from_slice::<Value>(&bytes) {
        let method = message.get("method").and_then(Value::as_str);
        events_stream = method == Some("events/stream");
        match method {
            // A poll is cancellable too (ADR 0002, "M2 Events").
            Some("tools/call" | "events/poll") => {
                // The typed id, as rmcp reads it (`1.0` is `1`), so the
                // registration, the duplicate check and a cancellation agree.
                if let Some(raw) = message.get("id")
                    && let Ok(id) = serde_json::from_value::<RequestId>(raw.clone())
                {
                    let Some((registration, token)) = limits.register(auth.agent.id, id) else {
                        return duplicate_id(raw);
                    };
                    cancel = token;
                    _registration = Some(registration);
                }
            }
            // Only a real notification (no `id`): a message with an id is a
            // request, which rmcp refuses (`-32601`), so it cancels nothing.
            // Only a message that parses as the typed cancel notification, as
            // stdio reads it: anything else (a wrong field type) is a custom
            // notification to rmcp, which it accepts and ignores.
            Some("notifications/cancelled") if !message.contains_key("id") => {
                if let Some(id) = message
                    .get("params")
                    .and_then(|params| {
                        serde_json::from_value::<CancelledNotificationParam>(params.clone()).ok()
                    })
                    .and_then(|params| params.request_id)
                {
                    // The credential may have been revoked while the body
                    // was read: a revoked token cancels nothing.
                    if let Some(hold) = &hold {
                        hold.at_store_check().await;
                    }
                    // A hosted cancel meets a pending change at the release
                    // decision, which waits for the change.
                    if let Err(error) = board.still_valid(&auth).await
                        && !(hosted && error == board_daemon::board::credential_change_pending())
                    {
                        return refused_before_dispatch(&auth, error);
                    }
                    cancels = Some(id);
                }
            }
            _ => {}
        }
    }
    // The reply's one unread budget, shared with the guard (R1-D01).
    let unread = parts
        .extensions
        .get::<crate::UnreadBudget>()
        .cloned()
        .unwrap_or_else(crate::UnreadBudget::new);
    let request = http::Request::from_parts(parts, Body::from(bytes));
    let agent = auth.agent.id;
    // The cancellation's credential, for its last check before its effect.
    let canceller = cancels.is_some().then(|| auth.clone());
    let hosted_stream = events_stream && hosted;
    let shutdown = events_stream.then(|| board.shutdown_receiver());
    let shared = limits.for_agent(agent);
    let stream_timing = limits.stream_timing;
    let manifest = board.manifest();
    // The egress gate of a streamed response (R2-D01, R2-D03, below). It
    // notes the redaction generation now, before rmcp starts the handler
    // and can queue frames (R3-D01).
    let gate = EgressGate::new(
        auth.revoked.clone(),
        auth.agent.expires_at,
        Arc::clone(&auth.credential),
        auth.unknowns,
        limits.credential_wait,
        Arc::clone(board.store()),
        hold.clone(),
    );
    let backend = HttpBackend {
        board,
        auth,
        manifest,
        cancel,
        credential_wait: limits.credential_wait,
        hold: hold.clone(),
        calls: Arc::clone(&calls),
        hosted,
        hosted_stream,
        unread,
        client_session,
        wake_scan: Mutex::new(None),
    };
    // Built per request: the server is bound to this request's agent.
    let backend = Mutex::new(Some(backend));
    let service = StreamableHttpService::new(
        move || {
            let backend = backend
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .ok_or_else(|| std::io::Error::other("one MCP server per /mcp request"))?;
            Ok(McpServer::with_limits(backend, toolsets, shared.clone())
                .with_stream_timing(stream_timing))
        },
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None)
            .with_max_request_body_bytes(MAX_BODY_BYTES),
    );
    let mut response = match service.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    // rmcp accepts a notification with 202; anything else is a refusal.
    if let Some(id) = cancels
        && response.status() == StatusCode::ACCEPTED
        && let Some(canceller) = &canceller
    {
        if let Some(hold) = &hold {
            hold.at_cancel().await;
        }
        // The 202 confirms acceptance of the cancellation request. Hosted,
        // the request guard runs the effect under the release decision that
        // hands off the 202.
        if hosted {
            if let Some(token) = limits.token(agent, id) {
                response.extensions_mut().insert(CancelEffect(token));
            }
        } else if let Err(error) =
            apply_cancel(canceller, hold.as_ref(), || limits.cancel(agent, id)).await
        {
            return refused(error);
        }
    }
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !hosted
        && response.status() == StatusCode::OK
        && let LocalWrite::Check(check) = calls.release().committed.clone()
    {
        response.extensions_mut().insert(check);
    } else if !hosted
        && response.status() == StatusCode::OK
        && json
        && matches!(calls.release().committed, LocalWrite::None)
    {
        let check = match calls.generation() {
            Some(before) if calls.replayed.load(Ordering::Relaxed) => LastCheck::Replay(before),
            Some(before) => LastCheck::Reply(before),
            None => LastCheck::Credential,
        };
        response.extensions_mut().insert(check);
        if calls.pending.load(Ordering::Relaxed) {
            response.extensions_mut().insert(Pending);
        }
    }
    let streamed = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if let Some(shutdown) = shutdown.filter(|_| streamed) {
        let gate = if hosted_stream {
            gate.with_calls(calls, agent)
        } else {
            gate
        };
        response.map(|body| gate.wrap(Body::new(body), shutdown))
    } else {
        response.map(Body::new)
    }
}

/// The longest time that a cancel waits for another decision of its agent (a
/// cancel or a stream frame) that holds the credential decision lock. It
/// never waits for a credential change.
const CANCEL_DECISION_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// The pause between two tries of the decision lock within
/// [`CANCEL_DECISION_RETRY`].
const CANCEL_RETRY_STEP: std::time::Duration = std::time::Duration::from_millis(5);

/// Runs `effect` (the cancel) under the agent's credential decision, after
/// the same checks as a last check, so a cancel and a credential change
/// never overlap. A pending or unknown change is the retryable
/// pending-change answer at once, and a revocation or an expiry is
/// `unauthorized`. While another decision of the agent holds the lock, the
/// cancel tries again for at most [`CANCEL_DECISION_RETRY`], then answers
/// the retryable `unavailable`. `Ok` only when `effect` ran.
async fn apply_cancel(
    canceller: &Authenticated,
    hold: Option<&crate::test_support::Hold>,
    effect: impl FnOnce(),
) -> Result<(), ApiError> {
    let mut until = None;
    loop {
        if let Some(_decision) = canceller.credential.try_decide() {
            if let Some(refusal) = credential_refusal(canceller) {
                return Err(refusal);
            }
            if let Some(hold) = hold {
                hold.at_cancel_effect().await;
            }
            effect();
            return Ok(());
        }
        // A change takes the lock and then sets its flag, before its commit:
        // the check of the next try sees that flag, so the cancel waits at
        // most one retry step for a change.
        if let Some(refusal) = credential_refusal(canceller) {
            return Err(refusal);
        }
        if until.is_none() {
            if let Some(hold) = hold {
                hold.at_cancel_retry().await;
            }
            until = Some(tokio::time::Instant::now() + CANCEL_DECISION_RETRY);
        }
        if until.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return Err(ApiError::unavailable(
                "another request of this agent holds the cancellation; send it again",
                true,
            ));
        }
        tokio::time::sleep(CANCEL_RETRY_STEP).await;
    }
}

/// Whether a credential that expires at `expires_at` has expired now (the
/// test of the daemon's `credential_active`: active while
/// `expires_at > now`).
pub(crate) fn expired(expires_at: Option<board_core::Timestamp>) -> bool {
    expires_at.is_some_and(|at| at.millis() <= board_core::Timestamp::now().millis())
}

fn refused_before_dispatch(auth: &Authenticated, error: ApiError) -> Response {
    refused(if expired(auth.agent.expires_at) {
        ApiError::unauthorized("the agent credential expired")
    } else {
        error
    })
}

/// The credential checks of the last check, with no await.
pub(crate) fn credential_refusal(auth: &Authenticated) -> Option<ApiError> {
    let (refused, pending) = credential_answers(auth);
    refused.or(pending)
}

/// The credential answers of a check, from one read of the revocation flag
/// (`Authenticated::refusal`).
pub(crate) fn credential_answers(auth: &Authenticated) -> (Option<ApiError>, Option<ApiError>) {
    let (revoked, pending) = match auth.refusal() {
        Some(refusal) if refusal.code == ErrorCode::Unauthorized => (Some(refusal), None),
        other => (None, other),
    };
    let refused = revoked.or_else(|| {
        expired(auth.agent.expires_at)
            .then(|| ApiError::unauthorized("the agent credential expired"))
    });
    let pending = if auth.credential.unknowns() == auth.unknowns {
        pending
    } else {
        Some(board_daemon::board::credential_change_pending())
    };
    (refused, pending)
}

#[derive(Clone)]
pub(super) struct Pending;

/// The cancel of a hosted `notifications/cancelled`: the request guard ends
/// the call when its release decision allows the 202.
#[derive(Clone)]
pub(super) struct CancelEffect(CancellationToken);

impl CancelEffect {
    pub(super) fn run(&self) {
        self.0.cancel();
    }
}

/// Ends when a credential that expires at `expires_at` has expired (never
/// without an expiry).
pub(crate) async fn wait_expiry(expires_at: Option<board_core::Timestamp>) {
    let Some(at) = expires_at else {
        return std::future::pending().await;
    };
    while !expired(Some(at)) {
        let left = at
            .millis()
            .saturating_sub(board_core::Timestamp::now().millis());
        let left = u64::try_from(left).unwrap_or(0).max(1);
        tokio::time::sleep(std::time::Duration::from_millis(left)).await;
    }
}

/// A store error of a stream's wake read, as the client sees it. The client
/// never gets the store's own text: a SQLite message is a diagnostic.
/// `Unavailable` keeps a fixed text and stays retryable, and its class is
/// logged on the server; the other errors map as every store read does
/// (#174 review run 3, R3-D06; #174 gate, item 4).
pub(crate) fn wake_error(error: board_store::StoreError) -> ApiError {
    match error {
        board_store::StoreError::Unavailable(_) => {
            tracing::warn!(error_class = "unavailable", "mcp.events.wake_unavailable");
            ApiError::unavailable("the board store is unavailable; retry the stream", true)
        }
        other => board_daemon::map_store_error(other),
    }
}

/// Whether a committed event is in a stream's subscription: its item, and
/// one of its boards (all boards when the list is empty). The same test as
/// the hub's filter.
fn wakes(filter: &EventFilter, event: &board_core::Event) -> bool {
    filter.item.is_none_or(|item| event.item == Some(item))
        && (filter.boards.is_empty()
            || event
                .board
                .is_some_and(|board| filter.boards.contains(&board)))
}

/// Frames that the gate dropped after a revocation (tests read it; built
/// only with `test-support`).
#[cfg(feature = "test-support")]
pub(crate) static DROPPED_AFTER_REVOCATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Streamed responses that the gate ended after a redaction (tests read it;
/// built only with `test-support`).
#[cfg(feature = "test-support")]
pub(crate) static ENDED_BY_REDACTION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The bound on a wait for the outcome of a pending credential change: the
/// longest a frame waits for the credential lock, and the longest an open
/// `/mcp` wait or `events/stream` waits for the outcome ([`wait_refusal`]).
/// After it, the response ends retryable and the client reconnects.
///
/// A change holds the lock from before its store commit until its signal.
/// The store sets no deadline on that commit: its one bounded wait is the
/// SQLite busy timeout of the writer connection, 5 s
/// (`crates/board-store-sqlite/src/lib.rs`, `SqliteStore::open`). The bound
/// is that 5 s plus the same again as a margin for the writer queue and the
/// post-commit revocation read. A commit that takes longer only ends the
/// wait retryable: the client keeps its token and sends again.
const CHANGE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The last check on a streamed `/mcp` response (#174 review runs 2 and 3,
/// and the #174 gate, Table E). It decides each frame while it holds the
/// agent's credential lock ([`board_daemon::CredentialLock`]) alone, and
/// drops it before the frame goes on: it never holds the lock across an
/// await on the client, so a slow client never delays a credential change.
/// A change holds the lock (shared with other changes) from before its
/// commit until its signal, so a frame decision never falls between the
/// two.
/// - The credential state became unknown after the response started (a
///   change failed after its commit, or panicked): the response ends, and
///   the client reconnects.
/// - A delete or purge since the request began: the frame continues only
///   after a confirmed rollback within its budget (ARCHITECTURE "Buffered
///   copies"). Otherwise the client resumes from its last cursor.
/// - The token is revoked, or the credential has expired by time (checked
///   against the clock at each frame, without waiting for the sweeper):
///   only the end of the stream leaves (`notifications/events/terminated`
///   and the final JSON-RPC result); queued events and heartbeats are
///   dropped (R2-D03).
/// - The lock is not free within the wait cap ([`CHANGE_WAIT`] by
///   default): the response ends.
pub(crate) struct EgressGate {
    revoked: tokio::sync::watch::Receiver<bool>,
    /// When the stream's credential expires by time, if it does.
    expires_at: Option<board_core::Timestamp>,
    /// The agent's credential lock, and its unknown count when the request
    /// was authenticated (before the upload, #174 re-check item 2).
    credential: Arc<board_daemon::CredentialLock>,
    unknowns: u64,
    /// The longest a frame waits for the lock.
    wait: std::time::Duration,
    /// The redaction generation's `finished` count before the handler ran.
    noted: u64,
    calls: Option<(Arc<Calls>, AgentId)>,
    store: Arc<dyn board_store::Store>,
    /// A test's hold on the frames before the checks below; `None` in
    /// production.
    hold: Option<crate::test_support::Hold>,
}

impl EgressGate {
    /// A gate for one response; it notes the redaction generation now,
    /// before the handler runs. `unknowns` is the credential's unknown count
    /// at authentication ([`board_daemon::Authenticated::unknowns`]), so a
    /// change that became unknown during the upload also closes the gate.
    pub(crate) fn new(
        revoked: tokio::sync::watch::Receiver<bool>,
        expires_at: Option<board_core::Timestamp>,
        credential: Arc<board_daemon::CredentialLock>,
        unknowns: u64,
        wait: std::time::Duration,
        store: Arc<dyn board_store::Store>,
        hold: Option<crate::test_support::Hold>,
    ) -> Self {
        Self {
            revoked,
            expires_at,
            unknowns,
            credential,
            wait,
            noted: store.redaction_generation().finished,
            calls: None,
            store,
            hold,
        }
    }

    fn with_calls(mut self, calls: Arc<Calls>, agent: AgentId) -> Self {
        self.calls = Some((calls, agent));
        self
    }

    pub(crate) fn wrap(self, body: Body, shutdown: tokio::sync::watch::Receiver<bool>) -> Body {
        let Self {
            revoked,
            expires_at,
            credential,
            unknowns,
            wait,
            noted,
            calls,
            store,
            hold,
        } = self;
        // A test's pause at the credential decision (#174 gate, E1).
        let checkpoint = hold.clone();
        let frames = match hold {
            None => body.into_data_stream().boxed(),
            #[cfg(feature = "test-support")]
            Some(hold) => held(body, hold),
            #[cfg(not(feature = "test-support"))]
            Some(hold) => match hold {},
        };
        // Each frame starts at the last generation the gate confirmed.
        let state = (frames, noted, shutdown);
        let checked_frames = futures::stream::unfold(
            state,
            move |(mut frames, mut checked, shutdown)| {
                let credential = Arc::clone(&credential);
                let checkpoint = checkpoint.clone();
                let revoked = revoked.clone();
                let store = Arc::clone(&store);
                let calls = calls.clone();
                async move {
                    let frame = frames.next().await?;
                    // One decision while this frame holds the lock alone; the
                    // guard drops at the end of this block, before the frame
                    // goes on, so it never waits for the client.
                    if let Some(hold) = &checkpoint {
                        hold.waits_at_lock(matches!(&frame, Ok(bytes) if ends_the_stream(bytes)));
                    }
                    // Grant checks, credential decisions and pending deletes
                    // share one deadline, also when the frame needs a new decision.
                    let mut bounded = calls.is_some();
                    let deadline = tokio::time::Instant::now() + wait;
                    let membership = if let Some((calls, agent)) = &calls
                        && let Some(selected) = calls.event_boards.get()
                    {
                        let check = recheck_event_frame(
                            store.as_ref(),
                            *agent,
                            selected,
                            frame.as_deref().unwrap_or_default(),
                        );
                        let watch = tokio::time::timeout_at(deadline, check).await.ok()??;
                        Some(watch)
                    } else {
                        None
                    };
                    let stream_watch = calls
                        .as_ref()
                        .and_then(|(calls, _)| calls.stream_watch.get())
                        .and_then(Option::as_ref);
                    let _decision = loop {
                        let left = if bounded {
                            let left =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if left.is_zero() {
                                return None;
                            }
                            left
                        } else {
                            wait
                        };
                        let decision = credential.decide(left).await?;
                        if let Some(hold) = &checkpoint {
                            hold.at_decision().await;
                        }
                        if bounded && tokio::time::Instant::now() >= deadline {
                            return None;
                        }
                        if credential.unknowns() != unknowns {
                            return None;
                        }
                        // The redaction boundary (ARCHITECTURE "Buffered
                        // copies"): no await from here (the redaction and the
                        // credential checks) to the hand-off to hyper, so the
                        // frame leaves in the poll that checked it.
                        if store.redaction_generation().started != checked {
                            drop(decision);
                            let after = tokio::select! {
                                biased;
                                () = wait_shutdown(shutdown.clone()) => return None,
                                after = crate::unredacted_since(store.as_ref(), checked, deadline, false) => after,
                            };
                            let Some(after) = after else {
                                #[cfg(feature = "test-support")]
                                ENDED_BY_REDACTION
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                return None;
                            };
                            checked = after;
                            bounded = true;
                            continue;
                        }
                        let Some(watch) = [membership.as_ref(), stream_watch]
                            .into_iter()
                            .flatten()
                            .find(|watch| !watch.is_open())
                        else {
                            break decision;
                        };
                        // A pending grant end: wait for its outcome without
                        // the decision, within the frame's budget, then
                        // decide and check again. A committed end or the end
                        // of the budget ends the stream; a rollback lets the
                        // frame go on to a new decision.
                        drop(decision);
                        if let Some(hold) = &checkpoint {
                            hold.waits_at_pending_end();
                        }
                        let settled = tokio::time::timeout_at(deadline, watch.revoked()).await;
                        if !matches!(settled, Ok(false)) {
                            return None;
                        }
                    };
                    let keep = match &frame {
                        Ok(bytes) => {
                            (!*revoked.borrow() && !expired(expires_at)) || ends_the_stream(bytes)
                        }
                        Err(_) => true,
                    };
                    #[cfg(feature = "test-support")]
                    if !keep {
                        DROPPED_AFTER_REVOCATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some((keep.then_some(frame), (frames, checked, shutdown)))
                }
            },
        );
        Body::from_stream(checked_frames.filter_map(std::future::ready))
    }
}

async fn recheck_event_frame(
    store: &dyn board_store::Store,
    agent: AgentId,
    selected: &[BoardId],
    frame: &[u8],
) -> Option<Arc<board_store::ReadWatch>> {
    let mut boards = selected.to_vec();
    for line in std::str::from_utf8(frame).ok()?.lines() {
        let Some(data) = line
            .strip_prefix("data:")
            .map(str::trim_start)
            .filter(|data| !data.is_empty())
        else {
            continue;
        };
        let message: Value = serde_json::from_str(data).ok()?;
        if message.get("method").and_then(Value::as_str) == Some("notifications/events/event") {
            let envelope: EventEnvelope =
                serde_json::from_value(message.get("params")?.get("data")?.clone()).ok()?;
            let scope = envelope.body().ok()??.board_scope(envelope.board);
            if scope.is_empty() {
                return None;
            }
            boards.extend(scope);
        }
    }
    boards.sort_unstable();
    boards.dedup();
    let watch = store
        .watch_visibility(VisibilityScope::grants(agent, &boards))
        .await
        .ok()?;
    if boards.is_empty()
        || store.board_memberships(agent, &boards).await.ok()?.len() == boards.len()
    {
        Some(watch)
    } else {
        None
    }
}

/// A test's hold on a streamed response: each frame is read at once and
/// reported to the test, and the frames go on to the gate's checks only
/// when the hold opens. Built only with `test-support`.
#[cfg(feature = "test-support")]
fn held(
    body: Body,
    hold: crate::test_support::Hold,
) -> futures::stream::BoxStream<'static, Result<axum::body::Bytes, axum::Error>> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut frames = body.into_data_stream();
    let reporter = Arc::clone(&hold);
    tokio::spawn(async move {
        while let Some(frame) = frames.next().await {
            if let Ok(bytes) = &frame {
                reporter.queued(bytes.clone());
            }
            if sender.send(frame).is_err() {
                break;
            }
        }
    });
    futures::stream::once(async move { hold.wait_open().await })
        .filter_map(|()| std::future::ready(None))
        .chain(tokio_stream::wrappers::UnboundedReceiverStream::new(
            receiver,
        ))
        .boxed()
}

/// Whether an SSE frame ends the stream: `notifications/events/terminated`
/// or a JSON-RPC response (an `id` with no `method`).
fn ends_the_stream(frame: &[u8]) -> bool {
    let text = String::from_utf8_lossy(frame);
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim_start()).ok())
        .any(|message| {
            message.get("method").and_then(Value::as_str) == Some("notifications/events/terminated")
                || (message.get("id").is_some() && message.get("method").is_none())
        })
}

/// The response to a refused credential: the challenge goes only with a
/// 401 (a confirmed revocation). A pending credential change or a retryable
/// check error keeps its retryable status, so the client keeps its token.
pub(crate) fn refused(error: ApiError) -> Response {
    let challenge = error.code == ErrorCode::Unauthorized;
    let mut response = api_error(error);
    if challenge {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            http::HeaderValue::from_static(CHALLENGE),
        );
    }
    response
}

/// The refusal of `auth` once its revocation flag rose: `unauthorized`
/// with `revoked` only for a confirmed revocation, else the retryable
/// pending-change answer ([`Authenticated::refusal`]). A flag that cleared
/// again (a refused change) is also pending: the request is not answered.
fn flag_refusal(auth: &Authenticated, revoked: &'static str) -> ApiError {
    match auth.refusal() {
        Some(error) if error.code == ErrorCode::Unauthorized => ApiError::unauthorized(revoked),
        Some(error) => error,
        None => board_daemon::board::credential_change_pending(),
    }
}

/// Waits for a confirmed revocation of `auth`, and never ends for a pending
/// change, an unknown outcome or a closed signal.
async fn wait_confirmed_revocation(auth: &Authenticated) {
    let confirmed = || {
        auth.refusal()
            .is_some_and(|error| error.code == ErrorCode::Unauthorized)
    };
    let mut flag = auth.revoked.clone();
    loop {
        if *flag.borrow_and_update() && confirmed() {
            return;
        }
        if flag.changed().await.is_err() {
            if confirmed() {
                return;
            }
            std::future::pending::<()>().await;
        }
    }
}

/// Waits until a wait or a stream of `auth` must end, and returns why: a
/// confirmed revocation (`unauthorized`), or the retryable pending-change
/// answer when the outcome is unknown or a change stays pending past
/// `bound` ([`CHANGE_WAIT`]). A change in flight is not an end by itself: its
/// frames wait at the credential lock, and a change that the store refuses
/// clears the flag, so the wait or the stream goes on.
async fn wait_refusal(
    auth: &Authenticated,
    revoked: &'static str,
    bound: std::time::Duration,
) -> ApiError {
    let mut flag = auth.revoked.clone();
    loop {
        let raised = *flag.borrow_and_update();
        if raised
            && auth
                .refusal()
                .is_some_and(|error| error.code == ErrorCode::Unauthorized)
        {
            return ApiError::unauthorized(revoked);
        }
        // A raised flag that is not a revocation: a change is pending.
        let changed = if raised {
            match tokio::time::timeout(bound, flag.changed()).await {
                Ok(changed) => changed,
                Err(_) => return board_daemon::board::credential_change_pending(),
            }
        } else {
            flag.changed().await
        };
        if changed.is_err() {
            return flag_refusal(auth, revoked);
        }
    }
}

/// The JSON-RPC error for a second call in progress with the same id.
fn duplicate_id(id: &Value) -> Response {
    // `redact_response` redacts the id, as in every other response.
    axum::Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32600,
            "message": "a call with this request id is already in progress for this agent; use another id",
        },
    }))
    .into_response()
}

/// Redacts agent tokens in every `/mcp` response (ADR 0002, "Errors"): the
/// whole text of an error (one that rmcp made itself, a refused header or a
/// protocol error, or an early refusal), and the JSON-RPC `id` of any other
/// reply, a tool error included. Other success content passes unchanged:
/// board-mcp already redacted the daemon's errors in it.
async fn redact_response(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let json = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if parts.status.is_success() && !json {
        return Response::from_parts(parts, body);
    }
    // These bodies are already in memory (rmcp's, or a small refusal).
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    if !text.contains("bat_") {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let message = serde_json::from_slice::<Value>(&bytes).ok();
    let is_error = !parts.status.is_success()
        || message
            .as_ref()
            .is_some_and(|message| message.get("error").is_some());
    let redacted = if is_error {
        board_mcp::redact_text(&text)
    } else {
        let Some(mut message) = message else {
            return Response::from_parts(parts, Body::from(bytes));
        };
        let Some(Value::String(id)) = message.get_mut("id") else {
            return Response::from_parts(parts, Body::from(bytes));
        };
        let clean = board_mcp::redact_text(id);
        if clean == *id {
            return Response::from_parts(parts, Body::from(bytes));
        }
        *id = clean;
        message.to_string()
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(redacted))
}

/// `?toolsets=core,items,…` (ADR 0002, "Toolsets"); `core` without it.
fn toolsets(uri: &http::Uri) -> Result<Toolsets, ApiError> {
    let Some(query) = uri.query() else {
        return Ok(Toolsets::default());
    };
    let mut found = None;
    let mut repeated = false;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_utf8(key).ok_or_else(|| ApiError::malformed_request(None))?;
        if key == "toolsets" {
            repeated |= found.replace(value).is_some();
        }
    }
    if repeated {
        return Err(ApiError::malformed_request(Some("toolsets")));
    }
    match found {
        None => Ok(Toolsets::default()),
        // The error never repeats the value: a query can carry anything.
        Some(list) => list
            .replace("%2C", ",")
            .replace("%2c", ",")
            .parse::<Toolsets>()
            .map_err(|_| ApiError::malformed_request(Some("toolsets"))),
    }
}

/// The daemon as one authenticated agent sees it, for one `/mcp` request.
struct HttpBackend {
    board: Arc<Board>,
    auth: Authenticated,
    manifest: Manifest,
    /// Cancelled by the agent's `notifications/cancelled` for this call.
    cancel: CancellationToken,
    /// The bound on a wait for a pending credential change ([`CHANGE_WAIT`]).
    credential_wait: std::time::Duration,
    /// A test's hold on a wait's result before its credential check; `None`
    /// in production.
    hold: Option<crate::test_support::Hold>,
    /// What this request's calls did, for its reply's last check.
    calls: Arc<Calls>,
    hosted: bool,
    hosted_stream: bool,
    /// The reply's unread budget, shared with the guard (R1-D01).
    unread: crate::UnreadBudget,
    /// Caller session reported through `Board-Session` on this `/mcp` request.
    client_session: Option<String>,
    /// The last private position of this stream's wake scan, with the watch,
    /// the grant snapshot and the grant watch it scans for.
    wake_scan: Mutex<Option<WakeScan>>,
}

/// One read of a wake scan, as a test hears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeRead {
    /// The log watch's own position.
    pub after: board_core::Cursor,
    /// The position that the read starts after.
    pub from: board_core::Cursor,
    /// What the read found.
    pub outcome: WakeOutcome,
}

/// What one read of a wake scan found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeOutcome {
    /// No row for the caller before the read's deadline: the read gives a
    /// private position.
    Stopped,
    /// A row for the caller.
    Found,
    /// No row for the caller up to the end of the log.
    End,
    /// An error.
    Failed,
}

impl WakeOutcome {
    fn of(read: &Result<board_store::EventScan, board_store::StoreError>) -> Self {
        match read {
            Ok(page) if !page.events.is_empty() => Self::Found,
            Ok(page) if page.continuation.is_some() => Self::Stopped,
            Ok(_) => Self::End,
            Err(_) => Self::Failed,
        }
    }
}

/// A saved wake scan position.
struct WakeScan {
    /// The log watch of the scan.
    watch: LogWatch,
    /// The caller's grant snapshot at the start of the scan.
    grants: Option<HashSet<BoardId>>,
    /// Registered before that snapshot: an end of any grant of the caller
    /// that commits after it marks it pending before that commit.
    revoked: Option<Arc<board_store::ReadWatch>>,
    /// The private position of a scan stopped at its deadline, or the head
    /// read before a scan that reached the end of the log.
    position: board_core::Cursor,
}

impl WakeScan {
    /// The saved position, for a scan of `watch` with `grants` and no grant
    /// of the caller ended since the saved scan started.
    fn resume(
        &self,
        watch: &LogWatch,
        grants: Option<&HashSet<BoardId>>,
    ) -> Option<board_core::Cursor> {
        let ended = self
            .revoked
            .as_ref()
            .is_some_and(|revoked| !revoked.is_open());
        (self.watch == *watch && self.grants.as_ref() == grants && !ended).then_some(self.position)
    }
}

#[derive(Debug, Default, Clone)]
enum LocalWrite {
    #[default]
    None,
    Unchecked,
    Check(LastCheck),
}

#[derive(Debug, Default)]
struct Release {
    kind: Option<ReplyKind>,
    /// Whether every checked call of the request watches item deletes.
    item_deletes_watched: Option<bool>,
    deadline: Option<tokio::time::Instant>,
    visibility: Vec<Arc<board_store::ReadWatch>>,
    own: Option<board_core::Seq>,
    committed: LocalWrite,
}

impl Release {
    /// Drops the watches and the item-delete flag of the reads so far.
    fn forget_reads(&mut self) {
        self.visibility.clear();
        self.item_deletes_watched = None;
    }

    /// Keeps the watches of a matched inbox message. The reads before the
    /// match end with it when none of them ended before the watch of the
    /// matched item registered.
    fn hand_off(
        &mut self,
        watch: Arc<board_store::ReadWatch>,
        item_watch: Option<Arc<board_store::ReadWatch>>,
    ) {
        if item_watch.is_none() || self.visibility.iter().all(|read| read.is_open()) {
            self.forget_reads();
        }
        self.visibility.push(watch);
        self.visibility.extend(item_watch);
    }
}

#[derive(Debug)]
pub(crate) struct Calls {
    replayed: std::sync::atomic::AtomicBool,
    /// `u64::MAX` until a read of the reply's data notes its generation.
    floor: AtomicU64,
    release: Mutex<Release>,
    event_boards: OnceLock<Vec<BoardId>>,
    /// The caller's grants and item moves, watched for the whole of a hosted
    /// stream that reads the inbox. Set before the stream's first scoping
    /// read.
    stream_watch: tokio::sync::OnceCell<Option<Arc<board_store::ReadWatch>>>,
    /// A credential check of this request answered the retryable
    /// pending-change error: the reply's last check answers the same, also
    /// when the change has ended since.
    pending: std::sync::atomic::AtomicBool,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            replayed: std::sync::atomic::AtomicBool::default(),
            floor: AtomicU64::new(u64::MAX),
            release: Mutex::default(),
            event_boards: OnceLock::new(),
            stream_watch: tokio::sync::OnceCell::new(),
            pending: std::sync::atomic::AtomicBool::default(),
        }
    }
}

impl Calls {
    fn release(&self) -> std::sync::MutexGuard<'_, Release> {
        self.release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn deadline(&self) -> tokio::time::Instant {
        *self.release().deadline.get_or_insert_with(release_deadline)
    }

    fn include(&self, check: LastCheck) {
        if let LastCheck::Hosted {
            kind,
            deadline,
            noted,
            visibility,
            own,
            item_deletes_watched,
        } = check
        {
            let mut release = self.release();
            release.item_deletes_watched =
                Some(release.item_deletes_watched.unwrap_or(true) && item_deletes_watched);
            if let Some(before) = noted {
                self.note(before);
            }
            if kind != ReplyKind::Global {
                release.kind = Some(kind);
            }
            release.deadline = release.deadline.or(deadline);
            release.visibility.extend(visibility);
            release.own = own;
        }
    }

    /// Notes a pending-change refusal of one of this request's checks.
    fn note_refusal(&self, error: &ApiError) {
        if *error == board_daemon::board::credential_change_pending() {
            self.pending.store(true, Ordering::Relaxed);
        }
    }

    /// A read of the reply's data starts after `finished`.
    fn note(&self, finished: u64) {
        self.floor.fetch_min(finished, Ordering::Relaxed);
    }

    /// The reads from here on hold the reply's data: a wait's earlier
    /// reads are not in its result, so a delete during a long wait does
    /// not refuse a result that it read after that delete, and their
    /// watches end no reply.
    fn restart(&self) {
        self.floor.store(u64::MAX, Ordering::Relaxed);
        let mut release = self.release();
        release.deadline = None;
        release.forget_reads();
    }

    /// The generation that the reply's last check compares; `None` for a
    /// reply that holds no stored data (no read of its data noted one: a
    /// wait's timeout result, `tools/list`, a tool error before any read).
    fn generation(&self) -> Option<u64> {
        match self.floor.load(Ordering::Relaxed) {
            u64::MAX => None,
            noted => Some(noted),
        }
    }
}

/// Whether a restart clears the item-delete flag that an earlier check set.
#[cfg(feature = "test-support")]
pub(crate) fn restart_clears_item_deletes() -> bool {
    let calls = Calls::default();
    calls.release().item_deletes_watched = Some(true);
    calls.restart();
    calls.release().item_deletes_watched.is_none()
}

/// Whether the hand-off of a matched inbox message clears the item-delete
/// flag that the reads before it set.
#[cfg(feature = "test-support")]
pub(crate) fn hand_off_clears_item_deletes() -> bool {
    let calls = Calls::default();
    calls.release().item_deletes_watched = Some(true);
    let open = || Arc::new(board_store::ReadWatch::default());
    calls.release().visibility.push(open());
    calls.release().hand_off(open(), Some(open()));
    let release = calls.release();
    release.item_deletes_watched.is_none() && release.visibility.len() == 2
}

/// Clears the reply's data reads when a wait is dropped before it ends
/// (its tool deadline or a cancel): the reply is then a timeout or a cancel
/// answer, which holds no stored data, so a delete after those reads does
/// not refuse it.
struct ReadsUnlessEnded<'a>(Option<&'a Calls>);

impl ReadsUnlessEnded<'_> {
    fn ended(mut self) {
        self.0 = None;
    }
}

impl Drop for ReadsUnlessEnded<'_> {
    fn drop(&mut self) {
        if let Some(calls) = self.0 {
            calls.restart();
        }
    }
}

/// Runs `read` within `by`: `unavailable`, retryable, when it ends later.
/// A timeout polls its future first: a result that came past `by` is no
/// result.
async fn within<T>(
    by: tokio::time::Instant,
    read: impl Future<Output = Result<T, ApiError>>,
) -> Result<T, ApiError> {
    match tokio::time::timeout_at(by, read).await {
        Ok(read) if tokio::time::Instant::now() < by => read,
        _ => Err(ApiError::unavailable("the read ran out of time", true)),
    }
}

impl HttpBackend {
    /// The saved position of this stream's wake scan.
    fn wake_scan(&self) -> std::sync::MutexGuard<'_, Option<WakeScan>> {
        self.wake_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A hosted watch for `scope`, within the reply's deadline.
    async fn hosted_watch(
        &self,
        scope: &VisibilityScope,
    ) -> Result<Option<Arc<board_store::ReadWatch>>, ApiError> {
        self.hosted_watch_by(scope, self.calls.deadline()).await
    }

    /// A hosted watch for `scope`, within `by`.
    async fn hosted_watch_by(
        &self,
        scope: &VisibilityScope,
        by: tokio::time::Instant,
    ) -> Result<Option<Arc<board_store::ReadWatch>>, ApiError> {
        let actor = self.auth.actor();
        within(
            by,
            super::watch_hosted(&self.board, &actor, false, Some(scope)),
        )
        .await
    }

    /// A typed read through [`Backend::call`].
    async fn read<M: Method>(&self, params: M::Params) -> Result<M::Result, ApiError> {
        let body = serde_json::from_value(json!({ "method": M::NAME, "params": params }))
            .map_err(|error| ApiError::internal(format!("encode {}: {error}", M::NAME)))?;
        let value = self.call(body, None).await?;
        serde_json::from_value(value)
            .map_err(|error| ApiError::internal(format!("decode {}: {error}", M::NAME)))
    }

    /// Runs a wait until it ends, the credential is revoked or the daemon
    /// shuts down (ADR 0002, guard change 7).
    async fn while_valid<T>(
        &self,
        wait: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let reads = ReadsUnlessEnded(Some(&self.calls));
        let result = tokio::select! {
            // Revocation first: a match and a revocation ready together end
            // the wait as revoked.
            biased;
            error = wait_refusal(
                &self.auth,
                "the agent token was revoked during the wait",
                self.credential_wait,
            ) => {
                self.calls.restart();
                Err(error)
            }
            () = wait_shutdown(self.board.shutdown_receiver()) => {
                self.calls.restart();
                Err(ApiError::unavailable("the board daemon is shutting down", true))
            }
            // A cancel, a shutdown or a revocation ends the wait with an
            // answer that holds no stored data: its earlier reads do not
            // count.
            () = self.cancel.cancelled() => {
                self.calls.restart();
                Err(ApiError::unavailable("the client cancelled the wait", true))
            }
            result = wait => result,
        };
        if self.hosted {
            self.calls.deadline();
        }
        if result.is_ok()
            && let Some(hold) = &self.hold
        {
            hold.at_wait_check().await;
        }
        if self.hosted {
            reads.ended();
            return result;
        }
        let result = recheck(&self.board, &self.auth, result).await;
        if let Err(error) = &result {
            self.calls.note_refusal(error);
        }
        reads.ended();
        result
    }

    async fn inbox_match(&self, filter: InboxWaitFilter) -> Result<InboxWaitMatch, ApiError> {
        let filters = self.resolve(&filter).await?;
        let mut cursor = match filter.after {
            Some(after) => after,
            None => match self.scan_unread(&filters).await? {
                (Some(message), cursor) => return Ok(InboxWaitMatch { message, cursor }),
                (None, cursor) => cursor,
            },
        };
        let store_id = self.board.store().store_id();
        let mut moves = None;
        // The cursor of the last event that the wait read.
        let mut resume = cursor;
        'streams: loop {
            // A watch on item moves covers the hand-off of a message, up to
            // the registration of its item watch. It opens before the
            // stream does. A committed end of it, while no message matched,
            // opens a new watch and a new stream from `resume`. A failed
            // registration does not leave the old watch in the reply's reads.
            self.calls.restart();
            moves = self.watch_item_moves(moves).await?;
            let stream = self
                .board
                .inbox_stream_tagged(self.auth.agent.id, Some(resume));
            futures::pin_mut!(stream);
            let reset = loop {
                // A wait point: the reads before it hold none of the reply's
                // data (a timeout result holds none).
                self.calls.restart();
                // A watch that ended does not cover the events that the
                // stream holds: the wait opens a new watch and a new stream.
                if let Some(watch) = &moves {
                    if !watch.is_open() {
                        continue 'streams;
                    }
                    self.calls.release().visibility.push(Arc::clone(watch));
                }
                if self.hosted
                    && let Some(hold) = &self.hold
                {
                    hold.at_stream_read().await;
                }
                let next = match moves.clone() {
                    None => stream.next().await,
                    Some(watch) => {
                        tokio::select! {
                            biased;
                            () = watch.ended() => continue 'streams,
                            next = stream.next() => next,
                        }
                    }
                };
                match next {
                    Some((generation, InboxHubItem::Event(event))) => {
                        // A move may have ended the watch while the event was
                        // read: drop it and read it again on a new stream.
                        if moves.as_ref().is_some_and(|watch| !watch.is_open()) {
                            continue 'streams;
                        }
                        let envelope = InboxEventEnvelope::from_event(store_id, &event);
                        resume = envelope.cursor;
                        if let Ok(Some(InboxEventBody::MessageReceived { message })) =
                            envelope.body()
                            && filters.matches(&message)
                        {
                            // The message is the result's data: the hub read
                            // it after `generation` and checked it at its
                            // hand-off, so a delete during the wait does not
                            // refuse it.
                            self.calls.note(generation);
                            return Ok(InboxWaitMatch {
                                message,
                                cursor: envelope.cursor,
                            });
                        }
                    }
                    Some((_, InboxHubItem::Reset(_))) => break true,
                    None => break false,
                }
            };
            // The answers below hold no stored data: the stream's watch
            // ends no reply.
            self.calls.restart();
            if !reset {
                return Err(ApiError::unavailable(
                    "the inbox stream ended before a message arrived",
                    true,
                ));
            }
            if filter.after.is_some() {
                return Err(ApiError::snapshot_required(format!(
                    "inbox cursor {cursor} is no longer available; list the inbox for a new cursor"
                )));
            }
            // Without `after`, re-scan with the same filters, then follow on.
            match self.scan_unread(&filters).await? {
                (Some(message), at) => {
                    return Ok(InboxWaitMatch {
                        message,
                        cursor: at,
                    });
                }
                (None, at) => {
                    cursor = at;
                    resume = at;
                }
            }
        }
    }

    /// Adds an open item move watch to the reply's reads: `held` when it is
    /// open, else a new one. `None` when the request is not hosted.
    async fn watch_item_moves(
        &self,
        held: Option<Arc<board_store::ReadWatch>>,
    ) -> Result<Option<Arc<board_store::ReadWatch>>, ApiError> {
        if !self.hosted {
            return Ok(None);
        }
        let watch = if let Some(watch) = held.filter(|watch| watch.is_open()) {
            Some(watch)
        } else {
            let items = board_store::ItemVisibility::AllItemMoves;
            let scope = VisibilityScope::hosted(self.auth.agent.id, vec![], items);
            // Its own bound: the reply deadline starts at the match.
            self.hosted_watch_by(&scope, release_deadline()).await?
        };
        self.calls.release().visibility.extend(watch.clone());
        Ok(watch)
    }

    /// Resolves the filters to ids once, so a later rename cannot change what
    /// matches (as `board inbox wait` does).
    async fn resolve(&self, filter: &InboxWaitFilter) -> Result<InboxFilters, ApiError> {
        let board = match &filter.board {
            Some(board) => Some(
                self.read::<GetBoardMethod>(GetBoardParams {
                    board: board.clone(),
                })
                .await?
                .board
                .id,
            ),
            None => None,
        };
        let sender = match &filter.from {
            Some(agent) => Some(
                self.read::<GetAgentMethod>(GetAgentParams {
                    agent: agent.clone(),
                })
                .await?
                .agent
                .id,
            ),
            None => None,
        };
        let about = match &filter.about {
            Some(item) => Some(
                self.read::<GetItemMethod>(GetItemParams { item: item.clone() })
                    .await?
                    .item
                    .card
                    .id,
            ),
            None => None,
        };
        Ok(InboxFilters {
            topic: filter.topic,
            board,
            sender,
            about,
        })
    }

    /// The first unread message that matches, over every page, and the inbox
    /// cursor of the first page.
    async fn scan_unread(
        &self,
        filters: &InboxFilters,
    ) -> Result<(Option<MessageSummary>, Cursor), ApiError> {
        self.calls.floor.store(u64::MAX, Ordering::Relaxed);
        // The filters match the stored messages: the caller scopes the one
        // that it returns.
        let mut page = self
            .stored_inbox(self.read::<ListInboxMethod>(filters.params(None)))
            .await?;
        let cursor = page.cursor;
        loop {
            if let Some(message) = page
                .items
                .into_iter()
                .find(|message| filters.matches(message))
            {
                return Ok((Some(message), cursor));
            }
            let Some(next) = page.next else {
                return Ok((None, cursor));
            };
            page = self
                .stored_inbox(self.read::<ListInboxMethod>(filters.params(Some(next))))
                .await?;
        }
    }

    async fn task_match(
        &self,
        target: TaskWaitTarget,
        missed: MissedFlag,
    ) -> Result<TaskWaitEnd, ApiError> {
        // Follow the task by its stable id: a reference such as `web#3` stops
        // naming it once it moves to another board.
        let card = self
            .read::<GetItemMethod>(GetItemParams { item: target.item })
            .await?
            .item
            .card;
        if card.kind != ItemKind::Task {
            return Err(ApiError::invalid_request(
                "board_task_wait waits on tasks; this item is a project",
            ));
        }
        let id = card.id;
        let Some((mut observed, mut cursor)) = self.snapshot(id).await? else {
            return Ok(TaskWaitEnd::Deleted);
        };
        if let TaskCondition::Status(wanted) = &target.condition
            && !observed
                .statuses
                .iter()
                .any(|status| status.board == observed.board && name_matches(&status.name, wanted))
        {
            return Err(ApiError::invalid_request(
                "unknown task status on this board",
            ));
        }
        loop {
            if observed.meets(&target.condition) {
                return self.matched(id).await;
            }
            // A wait point: the reads before it (the snapshot, a status or
            // card read of an earlier page) hold none of the reply's data, so
            // a timeout result holds none.
            self.calls.restart();
            // From the snapshot on, the wait reads the log in budgeted pages
            // (every event, filtered here: the task's own events on any
            // board, as it may move, and the statuses of the board it is on).
            // A store feed, subscribed before each read, wakes it after an
            // empty page. A feed event right after the cursor is applied from
            // memory; it uses only ids, the board, the kind and status names,
            // never message text. Catch-up (the first read, a gap, a lag, a
            // snapshot) reads budgeted pages. It holds no hub subscription,
            // so no catch-up read leaves the query budget (as the stream wake
            // of #174).
            let mut feed = self.board.store().feed();
            let page = match self
                .board
                .store()
                .events_after_budgeted(&cursor, &EventFilter::default(), TASK_WAIT_PAGE)
                .await
            {
                Ok(page) => page,
                // The cursor left the retained range: a new snapshot. The
                // events in between are skipped, so a timeout says the task
                // may have passed the status (#217 review run 2, R2-D01).
                Err(board_store::StoreError::SnapshotRequired) => {
                    missed.set();
                    match self.snapshot(id).await? {
                        None => return Ok(TaskWaitEnd::Deleted),
                        Some((now, at)) => {
                            observed = now;
                            cursor = at;
                        }
                    }
                    continue;
                }
                // The read met its budget: log the shape (never the store's
                // text) and read again after a short backoff. The wait's own
                // deadline bounds the retries.
                Err(
                    error @ (board_store::StoreError::QueryBudget(_)
                    | board_store::StoreError::QueryBusy(_)),
                ) => {
                    tracing::info!(
                        operation = "task_wait",
                        outcome = if matches!(error, board_store::StoreError::QueryBusy(_)) {
                            "query_busy"
                        } else {
                            "query_budget"
                        },
                        "budgeted read stopped"
                    );
                    // The whole backoff: an event does not end it (the
                    // feed keeps it, and the next read catches up). It is
                    // cut to the time left, so a short wait still reads
                    // again before its deadline.
                    tokio::time::sleep(task_wait_backoff(target.deadline)).await;
                    continue;
                }
                // Any other store error ends the wait as the hub path did:
                // unavailable and retryable. Neither the reply nor the log
                // carries the store's own text; the log names a fixed class
                // only.
                Err(error) => {
                    tracing::warn!(
                        operation = "task_wait",
                        error_class = board_daemon::store_error_class(&error),
                        "budgeted page read failed"
                    );
                    return Err(ApiError::unavailable(
                        "the event stream ended during the wait",
                        true,
                    ));
                }
            };
            if page.is_empty() {
                // Nothing after the cursor: wait for an event that can change
                // the task (its own events on any board, the statuses and
                // the deletion of its board), or a lagged feed, and read
                // again. Other events do not cost a read (#207 review run 1,
                // R1-D01). When such an event comes right after the cursor
                // (the feed has no gap), the cursor moves over it, so no
                // later page reads it again (#207 review run 2, R2-D01).
                // A relevant event right after the cursor is applied from the
                // feed event in memory, so the waits on one task do not each
                // read a page for it (#207 review run 3, R3-D01). Any doubt (a
                // gap, a lag, a status list or a deletion to read) falls back
                // to a budgeted page read from the cursor.
                loop {
                    match feed.recv().await {
                        Ok(event) => {
                            // A copy of an event that a page read already
                            // applied: the feed is subscribed before each
                            // read (#207 review run 4, R4-D01).
                            if event.seq <= cursor.seq {
                                continue;
                            }
                            // A gap before this event: the missing event can
                            // be the match or a move, whatever this one is,
                            // so read a page from the cursor. Continuity
                            // comes before relevance.
                            if cursor.seq.0.checked_add(1) != Some(event.seq.0) {
                                break;
                            }
                            if !observed.may_change(id, event.board, &event.body) {
                                cursor = Cursor {
                                    store_id: cursor.store_id,
                                    seq: event.seq,
                                    tag: event.tag,
                                };
                                continue;
                            }
                            let mut after = observed.clone();
                            match after.apply(id, event.board, &event.body) {
                                Step::Ignore | Step::Check => {
                                    observed = after;
                                    cursor = Cursor {
                                        store_id: cursor.store_id,
                                        seq: event.seq,
                                        tag: event.tag,
                                    };
                                    if observed.meets(&target.condition) {
                                        return self.matched(id).await;
                                    }
                                }
                                Step::Refresh { .. } | Step::Confirm => break,
                            }
                        }
                        Err(board_store::FeedError::Lagged(_)) => break,
                        Err(board_store::FeedError::Closed) => {
                            return Err(ApiError::unavailable(
                                "the event stream ended during the wait",
                                true,
                            ));
                        }
                    }
                }
                continue;
            }
            for event in page {
                cursor = Cursor {
                    store_id: cursor.store_id,
                    seq: event.seq,
                    tag: event.tag,
                };
                match observed.apply(id, event.board, &event.body) {
                    Step::Ignore => continue,
                    Step::Check => {}
                    Step::Refresh { board, kind } => match self.statuses(board, kind).await? {
                        Some(statuses) => observed.merge(board, statuses),
                        // The board is gone: so is the task, or it moved on,
                        // and its next event says where.
                        None => {
                            if self.card(id).await?.is_none() {
                                return Ok(TaskWaitEnd::Deleted);
                            }
                        }
                    },
                    // A deletion is confirmed by a read of the task by id; a
                    // task that still exists (it moved before its old board
                    // was deleted) is followed on.
                    Step::Confirm => {
                        if self.card(id).await?.is_none() {
                            return Ok(TaskWaitEnd::Deleted);
                        }
                        continue;
                    }
                }
                if observed.meets(&target.condition) {
                    return self.matched(id).await;
                }
            }
        }
    }

    /// The task and its board's statuses at one position, with the cursor to
    /// follow from, or `None` when the task is gone. The statuses are read
    /// between two reads of the task: when its version did not change, its
    /// status held for the whole interval and pairs with the statuses at
    /// their own cursor (as the stdio wait reads).
    async fn snapshot(&self, id: ItemId) -> Result<Option<(Observed, Cursor)>, ApiError> {
        let Some(mut before) = self.card(id).await? else {
            return Ok(None);
        };
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let list = self
                .read::<ListStatusesMethod>(ListStatusesParams {
                    board: BoardRef::Id(before.board_id),
                    kind: before.kind,
                })
                .await;
            let after = self.card(id).await?;
            match snapshot_step(&before, list, after)? {
                SnapshotStep::Done(observed, cursor) => return Ok(Some((observed, cursor))),
                SnapshotStep::Gone => return Ok(None),
                SnapshotStep::Retry(after) => before = *after,
            }
        }
        Err(ApiError::unavailable(
            "the task kept changing while the wait read it; call again",
            true,
        ))
    }

    /// A board's statuses of one kind, or `None` when the board is gone.
    async fn statuses(
        &self,
        board: BoardId,
        kind: ItemKind,
    ) -> Result<Option<Vec<ObservedStatus>>, ApiError> {
        match self
            .read::<ListStatusesMethod>(ListStatusesParams {
                board: BoardRef::Id(board),
                kind,
            })
            .await
        {
            Ok(list) => Ok(Some(
                list.statuses
                    .iter()
                    .map(ObservedStatus::from_status)
                    .collect(),
            )),
            Err(gone) if gone.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The task's card by its stable id, or `None` when it is gone.
    async fn card(&self, id: ItemId) -> Result<Option<board_core::ItemCard>, ApiError> {
        // A task that is gone ends the wait with this read only.
        self.calls.restart();
        match self
            .read::<GetItemMethod>(GetItemParams {
                item: ItemRef::Id(id),
            })
            .await
        {
            Ok(read) => Ok(Some(read.item.card)),
            Err(gone) if gone.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The task as `get_item` returns it after the match, or `item_deleted`
    /// when it was deleted after the matching event.
    async fn matched(&self, id: ItemId) -> Result<TaskWaitEnd, ApiError> {
        self.calls.restart();
        let read = match self
            .read::<GetItemMethod>(GetItemParams {
                item: ItemRef::Id(id),
            })
            .await
        {
            Ok(read) => read,
            Err(gone) if gone.code == ErrorCode::NotFound => return Ok(TaskWaitEnd::Deleted),
            Err(error) => return Err(error),
        };
        Ok(TaskWaitEnd::Matched {
            cursor: read.cursor,
            item: serde_json::to_value(&read)
                .map_err(|error| ApiError::internal(format!("encode get_item: {error}")))?,
        })
    }
}

/// What one snapshot attempt found.
#[derive(Debug)]
pub enum SnapshotStep {
    /// The task did not change between its two reads: its status pairs with
    /// the statuses at their own cursor.
    Done(Observed, Cursor),
    /// The task changed, or its board was deleted after it moved on: read
    /// again from this card, on its current board.
    Retry(Box<board_core::ItemCard>),
    /// The task is gone.
    Gone,
}

/// Decides one snapshot attempt from the task read before the statuses, the
/// status read, and the task read after it.
pub fn snapshot_step(
    before: &board_core::ItemCard,
    list: Result<board_protocol::rpc::StatusList, ApiError>,
    after: Option<board_core::ItemCard>,
) -> Result<SnapshotStep, ApiError> {
    let Some(after) = after else {
        return Ok(SnapshotStep::Gone);
    };
    match list {
        Ok(list) if after.version == before.version && after.board_id == before.board_id => {
            let statuses = list
                .statuses
                .iter()
                .map(ObservedStatus::from_status)
                .collect();
            Ok(SnapshotStep::Done(
                Observed {
                    board: after.board_id,
                    kind: after.kind,
                    status: after.status_id,
                    statuses,
                },
                list.cursor,
            ))
        }
        Ok(_) => Ok(SnapshotStep::Retry(Box::new(after))),
        Err(gone) if gone.code == ErrorCode::NotFound => Ok(SnapshotStep::Retry(Box::new(after))),
        Err(error) => Err(error),
    }
}

/// Attempts at a consistent task-and-statuses snapshot (as the stdio wait).
const SNAPSHOT_ATTEMPTS: usize = 8;

/// The most events one budgeted page of a task wait reads.
const TASK_WAIT_PAGE: u32 = 128;

/// How long a task wait waits before it reads again after its budgeted read
/// stopped. An event does not end the wait early.
pub(crate) const TASK_WAIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);

/// The shortest backoff after a stopped read while there is time for it,
/// so that the reads near a deadline do not come back to back.
const TASK_WAIT_MIN_BACKOFF: std::time::Duration = std::time::Duration::from_millis(50);

/// The backoff after a stopped read: [`TASK_WAIT_BACKOFF`], but at most half
/// of the time left before `deadline`, so that one more read starts before
/// the wait times out. [`TASK_WAIT_MIN_BACKOFF`] applies only while half of
/// the time left is at least that long: the backoff never reaches the
/// deadline.
pub(crate) fn task_wait_backoff(deadline: tokio::time::Instant) -> std::time::Duration {
    let half_left = deadline.saturating_duration_since(tokio::time::Instant::now()) / 2;
    TASK_WAIT_BACKOFF
        .min(half_left)
        .max(TASK_WAIT_MIN_BACKOFF.min(half_left))
}

/// What a task wait knows: the task's board, kind and status, and the
/// statuses it has seen, from the snapshot and from recorded changes.
#[derive(Debug, Clone)]
pub struct Observed {
    board: BoardId,
    kind: ItemKind,
    status: StatusId,
    statuses: Vec<ObservedStatus>,
}

/// The part of a status a wait condition needs, with its board.
#[derive(Debug, Clone)]
pub struct ObservedStatus {
    id: StatusId,
    board: BoardId,
    name: StatusName,
    category: StatusCategory,
}

impl ObservedStatus {
    pub fn from_status(status: &Status) -> Self {
        Self {
            id: status.id,
            board: status.board_id,
            name: status.name.clone(),
            category: status.category,
        }
    }

    fn from_snapshot(status: &StatusSnapshot, board: BoardId) -> Self {
        Self {
            id: status.id,
            board,
            name: status.name.clone(),
            category: status.category,
        }
    }
}

/// What a task wait does after one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Not about the task or its board's statuses.
    Ignore,
    /// Applied: check the condition.
    Check,
    /// Applied, but the task's status is not known: read this board's
    /// statuses, then check.
    Refresh { board: BoardId, kind: ItemKind },
    /// The task or its board was deleted: confirm with a read by id.
    Confirm,
}

impl Observed {
    /// A wait's state from a snapshot (the task's board, kind and status, and
    /// that board's statuses). Tests only.
    #[cfg(feature = "test-support")]
    pub fn new(
        board: BoardId,
        kind: ItemKind,
        status: StatusId,
        statuses: Vec<ObservedStatus>,
    ) -> Self {
        Self {
            board,
            kind,
            status,
            statuses,
        }
    }

    /// Whether `apply` would use this event (not [`Step::Ignore`]), without
    /// a change: the task wait wakes only for such an event.
    pub fn may_change(&self, id: ItemId, board: Option<BoardId>, body: &EventBody) -> bool {
        match body {
            EventBody::ItemDeleted { item_id, .. } => *item_id == id,
            EventBody::BoardDeleted { .. } => board == Some(self.board),
            EventBody::ItemUpdated { item: card, .. }
            | EventBody::ItemMoved { item: card, .. }
            | EventBody::ItemClaimed { item: card, .. }
            | EventBody::ItemReleased { item: card, .. }
            | EventBody::ItemBoardChanged { item: card, .. } => card.id == id,
            EventBody::StatusCreated { status } | EventBody::StatusUpdated { status } => {
                status.board_id == self.board && status.kind == self.kind
            }
            EventBody::StatusesReordered { kind, .. } | EventBody::StatusDeleted { kind, .. } => {
                board == Some(self.board) && *kind == self.kind
            }
            _ => false,
        }
    }

    /// Applies one event in log order. Each task event carries the status it
    /// recorded (`ItemChange::Status`), also across boards, so a status the
    /// task enters and leaves again is still seen, as in the stdio wait.
    pub fn apply(&mut self, id: ItemId, board: Option<BoardId>, body: &EventBody) -> Step {
        match body {
            EventBody::ItemDeleted { item_id, .. } if *item_id == id => Step::Confirm,
            EventBody::BoardDeleted { .. } if board == Some(self.board) => Step::Confirm,
            EventBody::ItemUpdated {
                item: card,
                changes,
                ..
            }
            | EventBody::ItemMoved {
                item: card,
                changes,
                ..
            }
            | EventBody::ItemClaimed {
                item: card,
                changes,
                ..
            }
            | EventBody::ItemReleased {
                item: card,
                changes,
                ..
            } if card.id == id => self.task(card, changes.as_deref().unwrap_or_default()),
            EventBody::ItemBoardChanged {
                item: card,
                changes,
                ..
            } if card.id == id => self.task(card, changes),
            EventBody::StatusCreated { status } | EventBody::StatusUpdated { status }
                if status.board_id == self.board && status.kind == self.kind =>
            {
                self.set_status(ObservedStatus::from_status(status));
                Step::Check
            }
            EventBody::StatusesReordered { kind, statuses }
                if board == Some(self.board) && *kind == self.kind =>
            {
                let current = self.board;
                self.merge(
                    current,
                    statuses.iter().map(ObservedStatus::from_status).collect(),
                );
                Step::Check
            }
            EventBody::StatusDeleted {
                status_id,
                kind,
                moved_to,
                ..
            } if board == Some(self.board) && *kind == self.kind => {
                self.statuses.retain(|status| status.id != *status_id);
                if self.status == *status_id
                    && let Some(moved_to) = moved_to
                {
                    self.status = *moved_to;
                }
                Step::Check
            }
            _ => Step::Ignore,
        }
    }

    /// A task event: its board and status, and the status it recorded.
    fn task(&mut self, card: &board_core::ItemCard, changes: &[ItemChange]) -> Step {
        self.board = card.board_id;
        self.kind = card.kind;
        self.status = card.status_id;
        if let Some(status) = changes.iter().find_map(|change| match change {
            ItemChange::Status { to, .. } => Some(to),
            _ => None,
        }) {
            self.set_status(ObservedStatus::from_snapshot(status, card.board_id));
        }
        if self.statuses.iter().any(|known| known.id == self.status) {
            Step::Check
        } else {
            Step::Refresh {
                board: card.board_id,
                kind: card.kind,
            }
        }
    }

    pub fn meets(&self, condition: &TaskCondition) -> bool {
        let Some(status) = self.statuses.iter().find(|known| known.id == self.status) else {
            return false;
        };
        match condition {
            TaskCondition::Status(wanted) => name_matches(&status.name, wanted),
            TaskCondition::Category(wanted) => status.category == *wanted,
        }
    }

    fn set_status(&mut self, status: ObservedStatus) {
        match self.statuses.iter_mut().find(|known| known.id == status.id) {
            Some(known) => *known = status,
            None => self.statuses.push(status),
        }
    }

    /// Replaces what is known of `board`'s statuses.
    fn merge(&mut self, board: BoardId, statuses: Vec<ObservedStatus>) {
        self.statuses.retain(|status| status.board != board);
        self.statuses.extend(statuses);
    }
}

fn name_matches(name: &StatusName, wanted: &StatusName) -> bool {
    name.as_str().eq_ignore_ascii_case(wanted.as_str())
}

/// Checks the credential again before a wait's result is returned: a wait
/// that ended as its token was revoked must not answer under it, and a
/// pending or unknown change is the retryable pending-change answer at
/// once (no wait).
pub async fn recheck<T>(
    board: &Board,
    auth: &Authenticated,
    result: Result<T, ApiError>,
) -> Result<T, ApiError> {
    if result.is_ok() {
        board.still_valid(auth).await?;
    }
    result
}

impl HttpBackend {
    /// Registers the watch of a hosted stream that reads the inbox.
    /// The registration comes before the first inbox read of the
    /// stream. One call fills the cell. A call that fails leaves the
    /// cell empty. The next call registers again.
    async fn ensure_stream_watch(&self) -> Result<(), ApiError> {
        let actor = self.auth.actor();
        let by = release_deadline();
        let (board, actor, hold) = (&self.board, &actor, self.hold.as_ref());
        let watch = self.calls.stream_watch.get_or_try_init(|| async move {
            if let Some(hold) = hold {
                hold.at_stream_watch().await;
            }
            super::watch_hosted(board, actor, false, None).await
        });
        match tokio::time::timeout_at(by, watch).await {
            Ok(Ok(_)) if tokio::time::Instant::now() < by => Ok(()),
            Ok(Err(error)) => Err(super::stream_start_error(error)),
            _ => Err(ApiError::unavailable("the read ran out of time", true)),
        }
    }
}

impl Backend for HttpBackend {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    async fn note_board_subscription(&self, boards: &[BoardId]) -> Result<(), ApiError> {
        if self.hosted_stream {
            let filter = self
                .board
                .event_filter(boards.to_vec(), &self.auth.actor())
                .await?;
            let _ = self.calls.event_boards.set(filter.boards);
        }
        Ok(())
    }

    fn stored_inbox<T: Send>(
        &self,
        read: impl Future<Output = T> + Send,
    ) -> impl Future<Output = T> + Send {
        Board::with_stored_inbox(read)
    }

    async fn scope_inbox_messages(
        &self,
        messages: Vec<MessageSummary>,
    ) -> Result<Vec<MessageSummary>, ApiError> {
        let actor = self.auth.actor();
        if self.hosted_stream {
            self.ensure_stream_watch().await?;
            if let Some(hold) = &self.hold {
                hold.at_stream_scope().await;
            }
        }
        let scope = self.board.scope_inbox_summaries(&actor, messages);
        // A poll's reads end at the reply's deadline, as in `call`.
        if self.hosted && !self.hosted_stream {
            return tokio::time::timeout_at(self.calls.deadline(), scope)
                .await
                .map_err(|_| ApiError::unavailable("the read ran out of time", true))?;
        }
        scope.await
    }

    async fn call(
        &self,
        body: RequestBody,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<Value, ApiError> {
        // Defense in depth: the registry lists no tool for these.
        if board_mcp::NEVER_EXPOSED.contains(&body.name())
            || board_mcp::NOT_YET_EXPOSED.contains(&body.name())
        {
            return Err(ApiError::forbidden(format!(
                "{} is not available through MCP",
                body.name()
            )));
        }
        // Presence is response-only: an agent ref echoed from a read must
        // not change the request's fingerprint, as on `/api/v1/rpc`.
        let mut value = serde_json::to_value(&body)
            .map_err(|error| ApiError::internal(format!("encode request: {error}")))?;
        board_core::strip_agent_presence(&mut value);
        let body: RequestBody =
            serde_json::from_value(value).map_err(|_| ApiError::malformed_request(None))?;
        let mutates = body.mutates();
        let request = Request {
            body,
            meta: RequestMeta {
                idempotency_key,
                on_behalf_of: None,
            },
        };
        if self.hosted_stream && matches!(request.body, RequestBody::ListInbox(_)) {
            // The head read of a live inbox stream scopes its result: the
            // stream's watch comes first.
            Box::pin(self.ensure_stream_watch()).await?;
            if let Some(hold) = &self.hold {
                hold.at_inbox_head_read().await;
            }
        }
        if self.hosted && !self.hosted_stream {
            let identity = super::Identity(Some(self.auth.clone()));
            let dispatch = Box::pin(super::dispatch_checked(
                &self.board,
                &identity,
                self.hold.as_ref(),
                board_core::Surface::Mcp,
                self.client_session.as_deref(),
                request,
            ));
            let (result, check) = if mutates {
                dispatch.await
            } else {
                tokio::time::timeout_at(self.calls.deadline(), dispatch)
                    .await
                    .map_err(|_| ApiError::unavailable("the read ran out of time", true))?
            };
            if let Some(check) = check {
                self.calls.include(check);
            }
            return result;
        }
        let before = self.board.store().redaction_generation().finished;
        self.calls.note(before);
        let method = request.body.name();
        let unchecked = first_run_unchecked(&request.body);
        let favorite = matches!(
            request.body,
            RequestBody::Favorite(_) | RequestBody::Unfavorite(_)
        );
        let delete_attachment = matches!(request.body, RequestBody::DeleteAttachment(_));
        // `dispatch` is a large future: box it once here, not in every caller.
        // Every write records the client surface it came through
        // (ARCHITECTURE §5 "Client surface"): here, `mcp`.
        let (result, note) = Box::pin(board_store::commit_note::scope(
            self.board.dispatch_from_session(
                request,
                &self.auth.actor(),
                Some(board_core::Surface::Mcp),
                self.client_session.clone(),
            ),
        ))
        .await;
        let reread = needs_credential_recheck(mutates, &result);
        if mutates && reread {
            self.calls.replayed.store(true, Ordering::Relaxed);
        } else if mutates {
            self.calls.release().committed = match &result {
                Ok(r) if favorite || (delete_attachment && is_placeholder_attachment_delete(r)) => {
                    LocalWrite::Check(LastCheck::Credential)
                }
                Ok(_) if !unchecked => LocalWrite::Check(LastCheck::Committed {
                    expected: note.expected().unwrap_or(before),
                    method,
                }),
                _ => LocalWrite::Unchecked,
            };
        }
        if reread {
            // A pending or unknown change is the retryable pending-change
            // answer at once: `/mcp` never waits for one.
            if let Some(hold) = &self.hold {
                hold.at_store_check().await;
            }
            if let Err(error) = self.board.still_valid(&self.auth).await {
                self.calls.note_refusal(&error);
                return Err(error);
            }
        }
        result
    }

    async fn unread_count(&self) -> Option<u64> {
        let read = self.unread.read(&self.board, self.auth.agent.id);
        if !self.hosted {
            return read.await;
        }
        let by = self.calls.deadline();
        if tokio::time::Instant::now() >= by {
            return None;
        }
        tokio::time::timeout_at(by, read).await.ok().flatten()
    }

    async fn inbox_wait(&self, filter: InboxWaitFilter) -> Result<InboxWaitMatch, ApiError> {
        // The registrations are part of the wait, so a deadline or a cancel
        // before they end drops the reads of the wait.
        let matching = async {
            let mut visibility = None;
            if self.hosted {
                if let Some(hold) = &self.hold {
                    hold.at_wait_watch().await;
                }
                // The agent and its grants for the wait's lifetime: a delete
                // or a move of an unrelated item does not end the wait.
                let scope = VisibilityScope::grants(self.auth.agent.id, &[]);
                visibility = self.hosted_watch(&scope).await?;
            }
            let mut matched = self.inbox_match(filter).await?;
            // The release decision watches the matched message's item.
            let item = matched.message.reference.as_ref().and_then(|r| r.item);
            let mut item_watch = None;
            if let Some(item) = item.filter(|_| visibility.is_some()) {
                if let Some(hold) = &self.hold {
                    hold.at_item_watch().await;
                }
                // A duplicate or move notice is scoped with its other tasks
                // too, so a move of any task ends the watch.
                let items = match matched.message.topic {
                    Some(Topic::Duplicate | Topic::Board) => {
                        board_store::ItemVisibility::AllItemMoves
                    }
                    _ => board_store::ItemVisibility::Items(vec![item]),
                };
                let scope = VisibilityScope::hosted(self.auth.agent.id, vec![], items);
                item_watch = self.hosted_watch(&scope).await?;
            }
            // The message gives its item names for the caller's current
            // grants, read after the item watch registered.
            if self.hosted {
                let actor = self.auth.actor();
                let message = matched.message;
                let scoping = async {
                    if let Some(hold) = &self.hold {
                        hold.at_scope_read().await;
                    }
                    self.board.scope_inbox_summary(&actor, message).await
                };
                matched.message = within(self.calls.deadline(), scoping).await?;
            }
            Ok((visibility, matched, item_watch))
        };
        // The watch from before the wait opened guards a matched message. A
        // timeout, a cancel or an error holds no board data: the wait drops
        // the watches of its reads and keeps no watch.
        let (visibility, matched, item_watch) = Box::pin(self.while_valid(matching)).await?;
        let Some(watch) = visibility else {
            return Ok(matched);
        };
        let mut release = self.calls.release();
        release.kind = Some(ReplyKind::Read);
        release.hand_off(watch, item_watch);
        Ok(matched)
    }

    async fn task_wait(
        &self,
        target: TaskWaitTarget,
        missed: MissedFlag,
    ) -> Result<TaskWaitEnd, ApiError> {
        self.board.require_unscoped_read(&self.auth.actor())?;
        self.while_valid(self.task_match(target, missed)).await
    }

    async fn log_moved(&self, watch: LogWatch) -> Result<(), ApiError> {
        // The hub is pull-based: a stream that waits here, or that stops
        // reading, never holds up a writer or another subscriber.
        let key = watch.clone();
        let moved = match watch {
            LogWatch::Board {
                after,
                boards,
                item,
            } => {
                // A signal only: the wake never reads event payloads outside
                // the query budget (R2-D02, R3-D04). The store feed is
                // subscribed at once, before the budgeted read, so an event
                // that commits after that read is in the feed (R3-D03). A
                // lagged feed wakes the stream, and its budgeted page read
                // catches up.
                let mut filter = self.board.event_filter(boards, &self.auth.actor()).await?;
                filter.item = item;
                let mut feed = self.board.store().feed();
                if let Some(hold) = &self.hold {
                    hold.at_wake_grants().await;
                }
                // Registered before the grant snapshot, so a later end of a
                // grant sets it before the end commits.
                let revoked = if let Some(member) = filter.member {
                    Some(
                        self.board
                            .store()
                            .watch_visibility(VisibilityScope::grants(member, &[]))
                            .await
                            .map_err(wake_error)?,
                    )
                } else {
                    None
                };
                let mut grants = if let Some(member) = filter.member {
                    Some(
                        self.board
                            .store()
                            .board_memberships(member, &[])
                            .await
                            .map_err(wake_error)?,
                    )
                } else {
                    None
                };
                // A scan that stops at its deadline inside withheld rows goes
                // on from its private position: the stream wakes only for a
                // row that it can read. The stream keeps the position, and
                // the wake after a heartbeat resumes the scan there while the
                // grant snapshot is the same and no grant of the caller ended.
                // Any other wake starts the scan again at the watch's own
                // position.
                let saved = self
                    .wake_scan()
                    .as_ref()
                    .and_then(|scan| scan.resume(&key, grants.as_ref()));
                if let Some(hold) = &self.hold {
                    hold.at_wake_scan().await;
                }
                // A hosted scan reads the head before its first read. Every
                // event that commits after this head read is after the head,
                // so a later scan that starts at the head reads it. A failed
                // head read gives no head.
                let head = if filter.member.is_some() {
                    self.board.store().head().await.ok()
                } else {
                    None
                };
                if let Some(hold) = &self.hold {
                    hold.at_wake_after_head().await;
                }
                let mut position = saved.unwrap_or(after);
                let read = loop {
                    let read = self
                        .board
                        .store()
                        .events_after_page(&position, &filter, 1)
                        .await;
                    if let Some(hold) = &self.hold {
                        hold.wake_read(WakeRead {
                            after,
                            from: position,
                            outcome: WakeOutcome::of(&read),
                        });
                    }
                    match &read {
                        Ok(board_store::EventScan {
                            events,
                            continuation: Some(next),
                            ..
                        }) if events.is_empty() => {
                            position = *next;
                            *self.wake_scan() = Some(WakeScan {
                                watch: key.clone(),
                                grants: grants.clone(),
                                revoked: revoked.clone(),
                                position,
                            });
                        }
                        // The cache does not hold the saved position: the
                        // scan starts again at the watch's own position.
                        Err(board_store::StoreError::SnapshotRequired) if position != after => {
                            position = after;
                            *self.wake_scan() = None;
                        }
                        _ => break read,
                    }
                };
                // A scan that reads every row up to the end of the log keeps
                // the head as its position, when the head is not before the
                // durable position that the scan resumed after. That
                // position is never before the watch's own.
                if let Ok(page) = &read
                    && page.events.is_empty()
                    && page.continuation.is_none()
                    && let Some(head) = head
                    && head.store_id == page.durable_after.store_id
                    && head.seq >= page.durable_after.seq
                {
                    *self.wake_scan() = Some(WakeScan {
                        watch: key.clone(),
                        grants: grants.clone(),
                        revoked: revoked.clone(),
                        position: head,
                    });
                }
                match read {
                    Ok(page) if page.events.is_empty() && page.continuation.is_none() => loop {
                        match feed.recv().await {
                            Ok(event) if filter.matches_access_loss(&event) => break true,
                            Ok(event) => {
                                if let Some(grants) = &mut grants {
                                    let before = grants.len();
                                    filter.update_grants(grants, &event);
                                    // A new grant can make withheld events readable.
                                    if grants.len() > before {
                                        break true;
                                    }
                                    if event.board.is_none_or(|board| !grants.contains(&board)) {
                                        continue;
                                    }
                                    if event.body.is_dependency_recount() {
                                        let scope = event.board_scope();
                                        if scope.is_empty()
                                            || !scope.iter().all(|board| grants.contains(board))
                                        {
                                            continue;
                                        }
                                    }
                                }
                                if wakes(&filter, &event) {
                                    break true;
                                }
                            }
                            Err(board_store::FeedError::Lagged(_)) => break true,
                            Err(board_store::FeedError::Closed) => break false,
                        }
                    },
                    // An entry waits, or the next page read reports the gap.
                    Ok(_) | Err(board_store::StoreError::SnapshotRequired) => true,
                    // The page read meets the same budget and reports it.
                    Err(
                        error @ (board_store::StoreError::QueryBudget(_)
                        | board_store::StoreError::QueryBusy(_)),
                    ) => {
                        tracing::info!(
                            operation = "events_stream_wake",
                            boards = filter.boards.len(),
                            item = filter.item.is_some(),
                            outcome = if matches!(error, board_store::StoreError::QueryBusy(_)) {
                                "query_busy"
                            } else {
                                "query_budget"
                            },
                            "budgeted read stopped"
                        );
                        true
                    }
                    // Never the store's own text (R3-D06, #174 gate item 4).
                    Err(error) => return Err(wake_error(error)),
                }
            }
            LogWatch::Inbox { after } => {
                let stream = self.board.inbox_stream(self.auth.agent.id, Some(after));
                futures::pin_mut!(stream);
                stream.next().await.is_some()
            }
        };
        if moved {
            Ok(())
        } else {
            Err(ApiError::unavailable("the event stream ended", true))
        }
    }

    fn redaction_generation(&self) -> Option<(u64, u64)> {
        let generation = self.board.store().redaction_generation();
        Some((generation.started, generation.finished))
    }

    async fn ended(&self) -> ApiError {
        tokio::select! {
            // Revocation first, as in a wait.
            biased;
            error = wait_refusal(
                &self.auth,
                "the agent token was revoked during the request or stream",
                self.credential_wait,
            ) => error,
            // An expiry by time, without waiting for the sweeper (E4).
            () = wait_expiry(self.auth.agent.expires_at) => {
                ApiError::unauthorized("the agent credential expired during the request or stream")
            }
            () = wait_shutdown(self.board.shutdown_receiver()) => {
                ApiError::unavailable("the board daemon is shutting down", true)
            }
            // The agent's `notifications/cancelled` for this request.
            () = self.cancel.cancelled() => {
                ApiError::unavailable("the client cancelled the request", true)
            }
        }
    }
}

/// The inbox wait filters, resolved to ids.
struct InboxFilters {
    topic: Option<Topic>,
    board: Option<BoardId>,
    sender: Option<AgentId>,
    about: Option<ItemId>,
}

impl InboxFilters {
    fn params(&self, after: Option<board_core::PageToken>) -> ListInboxParams {
        ListInboxParams {
            unread_only: true,
            topic: self.topic,
            board: self.board.map(BoardRef::Id),
            sender: self.sender.map(AgentLookup::Id),
            limit: None,
            after,
        }
    }

    fn matches(&self, message: &MessageSummary) -> bool {
        let reference = message.reference.as_ref();
        self.topic.is_none_or(|topic| message.topic == Some(topic))
            && self
                .board
                .is_none_or(|board| reference.and_then(|r| r.board) == Some(board))
            && self
                .sender
                .is_none_or(|sender| message.sender == Some(sender))
            && self
                .about
                .is_none_or(|item| reference.and_then(|r| r.item) == Some(item))
    }
}
