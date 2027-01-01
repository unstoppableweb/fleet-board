//! Shared HTTP/JSON and SSE transport for Unix sockets and loopback TCP.

// The test hooks can hold credential checks and cancel effects: a build
// without debug assertions (a release build) refuses them, also when a
// feature list enables them by mistake.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "board-http's `test-support` feature is for tests only: it needs debug assertions, not a release build"
);

mod assets;
mod deadline;
#[cfg_attr(
    not(feature = "test-support"),
    expect(unreachable_pub, reason = "pub for test_support's re-exports")
)]
mod rate_limit;
mod wiki;
// Some `mcp` items are `pub` only so `test_support` can re-export them; a
// build without `test-support` does not reach them.
#[cfg_attr(
    not(feature = "test-support"),
    expect(unreachable_pub, reason = "pub for test_support's re-exports")
)]
mod mcp;

use std::{
    convert::Infallible,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{
        Path as AxumPath, Query, State,
        rejection::{BytesRejection, PathRejection},
    },
    http::{self, HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
};
use board_core::{
    ActorRef, AgentId, AgentLookup, AttachmentId, BoardId, BoardRef, CommentId, Cursor,
    IdempotencyKey, ItemRef, limits::MAX_UNIFIED_BOARDS,
};
use board_daemon::{
    Authenticated, Board, HubItem, delivery_probe_outcome_unknown, map_store_error,
};
use board_protocol::{
    ApiError, EventEnvelope, HEADER_X_BOARD_ATTACHMENT_NAME, HEADER_X_BOARD_COMMENT,
    HEADER_X_BOARD_IDEMPOTENCY_KEY, HEADER_X_BOARD_IF_BOARD, HEADER_X_BOARD_IF_OWNER,
    HEADER_X_BOARD_ITEM, PATH_ATTACHMENT_CONTENT, PATH_ATTACHMENTS, PATH_EVENTS, PATH_HELLO,
    PATH_INBOX_EVENTS, PATH_MCP, PATH_RPC, PROTOCOL_MAX, PROTOCOL_MIN, PROTOCOL_VERSION, Request,
    RequestBody, Response as RpcResponse, Welcome, sse,
};
use board_store::{ItemVisibility, VisibilityScope, WriteDependency};
use futures::{FutureExt, StreamExt, TryStreamExt, stream};
use tokio::{
    net::{TcpListener, UnixListener},
    sync::watch,
};
use tokio_util::io::{ReaderStream, StreamReader};

/// Bound listeners, ready for discovery publication before serving.
#[derive(Debug)]
pub struct Listeners {
    unix: UnixListener,
    tcp: TcpListener,
    address: SocketAddr,
}

impl Listeners {
    /// Binds a private Unix socket and a loopback-only TCP listener.
    pub async fn bind(socket: &Path, address: SocketAddr) -> std::io::Result<Self> {
        if ![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]
        .contains(&address.ip())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "--http-addr must use loopback address 127.0.0.1 or ::1",
            ));
        }
        match tokio::fs::remove_file(socket).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let unix = UnixListener::bind(socket)?;
        tokio::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).await?;
        let tcp = TcpListener::bind(address).await?;
        let address = tcp.local_addr()?;
        Ok(Self { unix, tcp, address })
    }

    /// Actual TCP address (including the assigned port when binding port zero).
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The listener's canonical URL (`http://127.0.0.1:4740`, or
    /// `http://[::1]:P` for an IPv6 listener): what discovery publishes, what
    /// `board web` prints, and the origin every alias redirect points at.
    pub fn http_url(&self) -> String {
        http_url(self.address)
    }
}

/// The one place a listener's address becomes its URL, so discovery and the
/// alias redirect can never disagree.
fn http_url(address: SocketAddr) -> String {
    format!("http://{address}")
}

/// Per-listener security policy.
#[derive(Debug, Clone, Copy)]
pub enum Transport {
    /// Local file permissions authenticate the caller.
    Unix,
    /// Validate browser origins and authenticate API requests as agents.
    Tcp {
        /// The bound listener's address. Its `host:port` (`127.0.0.1:4740`) is
        /// the only host the web UI is served on (ARCHITECTURE §9); the API
        /// also accepts the loopback aliases on its port (`localhost`,
        /// `[::1]`, `127.0.0.1`) for the CLI.
        address: SocketAddr,
    },
}

/// A listener's policy with the strings it compares against derived once from
/// its address, so a request allocates none of them.
#[derive(Debug)]
enum Policy {
    Unix,
    Tcp(TcpHosts),
}

/// The loopback hosts a TCP listener answers to, all derived from its address.
#[derive(Debug)]
struct TcpHosts {
    /// The listener's own `host:port`, where the web UI is served.
    canonical: String,
    /// `http://` plus `canonical`: the alias redirects' origin.
    url: String,
    /// Every accepted `Host` value with the `Origin` that must match it.
    allowed: [(String, String); 3],
}

impl TcpHosts {
    fn new(address: SocketAddr) -> Self {
        let port = address.port();
        let allowed = [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ]
        .map(|host| {
            let origin = format!("http://{host}");
            (host, origin)
        });
        Self {
            canonical: address.to_string(),
            url: http_url(address),
            allowed,
        }
    }
}

impl From<Transport> for Policy {
    fn from(transport: Transport) -> Self {
        match transport {
            Transport::Unix => Self::Unix,
            Transport::Tcp { address } => Self::Tcp(TcpHosts::new(address)),
        }
    }
}

#[derive(Debug)]
struct HttpState {
    board: Arc<Board>,
    policy: Policy,
    /// Present when `/mcp` is served (`boardd --mcp-http`): one set of
    /// per-agent caps shared by both listeners.
    mcp: Option<Arc<mcp::McpLimits>>,
    hosted_streams: HostedStreams,
    /// The TCP RPC rate limit and the shared download limits.
    rpc_limits: Arc<rate_limit::RpcLimits>,
    /// A test's hold on the SSE egress queues (`test_support::EgressGate`);
    /// `None` in production.
    egress: Option<test_support::Hold>,
}

/// Whether the daemon's log may record an event or span: from rmcp, only
/// `error`. rmcp logs whole MCP requests and results at `debug` (tool
/// arguments, message and comment text), a handler's whole error at `warn`
/// (it can repeat what the client sent) and the client's own description at
/// `info`; its `error` events carry transport errors only. Message text and
/// tokens are never logged (AGENTS.md; ADR 0002). boardd adds this to its
/// subscriber next to the `--log` filter, so no `--log` directive can turn
/// those events on.
///
/// The PostgreSQL driver and TLS targets (`tokio_postgres`, `postgres`,
/// `postgres_protocol`, `rustls`, `tokio_rustls`) pass only at `error`, and
/// the target `rustls_platform_verifier` never passes, at any `--log`.
pub fn log_allowed(metadata: &tracing::Metadata<'_>) -> bool {
    let target = metadata.target();
    let under = |name: &str| {
        target == name
            || target
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with("::"))
    };
    if under("rustls_platform_verifier") {
        return false;
    }
    let error_only = [
        "rmcp",
        "tokio_postgres",
        "postgres",
        "postgres_protocol",
        "rustls",
        "tokio_rustls",
    ]
    .into_iter()
    .any(under);
    !error_only || *metadata.level() <= tracing::Level::ERROR
}

/// How long one reply waits, in all, for the agent's unread count. The
/// count is advisory: a reply never waits longer for it.
const UNREAD_COUNT_DEADLINE: Duration = Duration::from_millis(250);

/// The time one request may still wait for the agent's unread count. Every
/// read of the request (an MCP tool result, then `X-Board-Unread`) takes its
/// time from this one budget, so a reply never waits twice (#221 review run
/// 1, R1-D01). The guard puts it in the request extensions.
#[derive(Clone)]
pub(crate) struct UnreadBudget(Arc<std::sync::Mutex<Duration>>);

impl UnreadBudget {
    /// A full budget ([`UNREAD_COUNT_DEADLINE`]).
    pub(crate) fn new() -> Self {
        Self(Arc::new(std::sync::Mutex::new(UNREAD_COUNT_DEADLINE)))
    }

    /// The agent's unread count, or `None` when the read fails or does not
    /// end within the time left. Then the reply goes out without the count,
    /// and a later reply carries it.
    pub(crate) async fn read(&self, board: &Board, agent: board_core::AgentId) -> Option<u64> {
        // On a cache hit, skip the store read entirely.
        if let Some(count) = board.unread_cache_get(agent) {
            return Some(count);
        }
        // Read the generation BEFORE the store call. If a write clears the
        // cache while we read, set_if_gen will discard the stale value.
        let cache_gen = board.unread_cache_generation();
        let left = *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if left.is_zero() {
            note_unread_miss(UnreadMiss::Timeout);
            return None;
        }
        let start = tokio::time::Instant::now();
        let read = tokio::time::timeout(left, board.store().unread_count(agent)).await;
        let elapsed = start.elapsed();
        {
            let mut budget = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *budget = budget.saturating_sub(elapsed);
        }
        match unread_outcome(&read, elapsed, left) {
            Ok(count) => {
                board.unread_cache_set_if_gen(agent, count, cache_gen);
                Some(count)
            }
            Err(miss) => {
                note_unread_miss(miss);
                None
            }
        }
    }
}

/// The outcome of one unread-count read. A count that came after the time
/// left takes the timeout path, as a read that the timer cut: the timer can
/// let a read that ends late through when both are ready together.
fn unread_outcome(
    read: &Result<Result<u64, board_store::StoreError>, tokio::time::error::Elapsed>,
    elapsed: Duration,
    left: Duration,
) -> Result<u64, UnreadMiss> {
    match read {
        Ok(Ok(_)) | Err(_) if elapsed > left => Err(UnreadMiss::Timeout),
        Ok(Ok(count)) => Ok(*count),
        Ok(Err(_)) => Err(UnreadMiss::StoreError),
        Err(_) => Err(UnreadMiss::Timeout),
    }
}

/// Why a reply went out without its unread count.
#[derive(Clone, Copy)]
enum UnreadMiss {
    Timeout,
    StoreError,
}

/// Unread-count misses since the last summary line.
static UNREAD_TIMEOUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNREAD_STORE_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// When the last summary line went out (nanoseconds since
/// [`UNREAD_LOG_EPOCH`], full precision); `u64::MAX` before the first one.
static UNREAD_LAST_LOG_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
static UNREAD_LOG_EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// Whether a summary line is being written now. At most one write is in
/// flight; misses meanwhile only add to the counters (#221 review run 2,
/// R2-D01).
static UNREAD_LOG_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Clears [`UNREAD_LOG_IN_FLIGHT`] when the write ends, or when its job is
/// dropped without running.
struct UnreadLogInFlight;

impl Drop for UnreadLogInFlight {
    fn drop(&mut self) {
        UNREAD_LOG_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Nanoseconds since the first unread summary check ([`UNREAD_LOG_EPOCH`]),
/// at full precision (u64 nanoseconds last for centuries).
fn unread_log_now_ns() -> u64 {
    u64::try_from(
        UNREAD_LOG_EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_nanos(),
    )
    .unwrap_or(u64::MAX - 1)
}

/// Whether a summary line may go out at `now`: the first one, or a full
/// second after the last one, compared at full precision.
fn unread_log_due(last_ns: u64, now_ns: u64) -> bool {
    last_ns == u64::MAX || now_ns.saturating_sub(last_ns) >= 1_000_000_000
}

/// Counts a miss and, at most once a second, hands one summary line to the
/// blocking pool. The reply path never writes the log itself, so a blocked
/// log writer cannot hold a reply (#221 review run 1, R1-D02). At most one
/// write is in flight, so a stalled log holds at most one thread of the
/// blocking pool (#221 review run 2, R2-D01). That one write can still hold
/// boardd's exit when stderr stops draining, as every other log line of
/// boardd can: a known limit until boardd has a non-blocking log writer
/// (#221 review run 3, R3-D01). The line names the outcome counts only,
/// never the store's text.
fn note_unread_miss(miss: UnreadMiss) {
    use std::sync::atomic::Ordering::Relaxed;
    match miss {
        UnreadMiss::Timeout => UNREAD_TIMEOUTS.fetch_add(1, Relaxed),
        UnreadMiss::StoreError => UNREAD_STORE_ERRORS.fetch_add(1, Relaxed),
    };
    // One admission step: claim the write first, then check and record the
    // time under the claim. Only the holder of the claim reads or writes
    // the time, so two lines are always at least a second apart (#221
    // review run 3, R3-D03).
    if UNREAD_LOG_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let in_flight = UnreadLogInFlight;
    if !unread_log_due(UNREAD_LAST_LOG_NS.load(Relaxed), unread_log_now_ns()) {
        // Dropping the claim releases it.
        return;
    }
    let timeouts = UNREAD_TIMEOUTS.swap(0, Relaxed);
    let store_errors = UNREAD_STORE_ERRORS.swap(0, Relaxed);
    drop(tokio::task::spawn_blocking(move || {
        let _in_flight = in_flight;
        tracing::warn!(
            operation = "unread_count",
            timeouts,
            store_errors,
            "unread counts omitted"
        );
        // The time of the line is when its write ends, recorded before the
        // claim is released, so a late write cannot let the next line out
        // less than a second after it (#221 review run 4, R4-D02).
        UNREAD_LAST_LOG_NS.store(unread_log_now_ns(), Relaxed);
    }));
}

/// Constructs the same routes for either listener with a listener-specific policy.
pub fn router(board: Arc<Board>, transport: Transport) -> Router {
    let mcp = board.mcp_http().then(|| Arc::new(mcp::McpLimits::new()));
    #[cfg(feature = "test-support")]
    if let Some(limits) = &mcp {
        test_support::note_mcp_limits(limits);
    }
    let rpc_limits = Arc::new(rate_limit::RpcLimits::new(
        rate_limit::RpcLimitsConfig::default(),
    ));
    router_with(
        board,
        transport,
        mcp,
        HostedStreams::default(),
        rpc_limits,
        None,
    )
}

/// [`router`] with the `/mcp` caps given, so both listeners share them.
fn router_with(
    board: Arc<Board>,
    transport: Transport,
    mcp: Option<Arc<mcp::McpLimits>>,
    hosted_streams: HostedStreams,
    rpc_limits: Arc<rate_limit::RpcLimits>,
    egress: Option<test_support::Hold>,
) -> Router {
    let serve_mcp = mcp.is_some();
    let state = Arc::new(HttpState {
        board,
        policy: transport.into(),
        mcp,
        hosted_streams,
        rpc_limits,
        egress,
    });
    routes()
        .into_iter()
        .filter(|(path, _)| serve_mcp || *path != PATH_MCP)
        .fold(Router::new(), |router, (path, route)| {
            router.route(path, route)
        })
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(Arc::clone(&state), guard))
        .with_state(state)
}

/// Every route. The request guard holds each hosted reply of a non-SSE
/// route to its release check; an SSE stream checks each of its events.
fn routes() -> [(&'static str, axum::routing::MethodRouter<Arc<HttpState>>); 10] {
    [
        (PATH_MCP, any(mcp_route)),
        (PATH_HELLO, get(hello)),
        (PATH_RPC, post(rpc)),
        (board_protocol::wiki::PATH_WIKI_WRITE, post(wiki::write)),
        (board_protocol::wiki::PATH_WIKI_READ, post(wiki::read)),
        (board_protocol::wiki::PATH_WIKI_PAGES, get(wiki::list)),
        (PATH_ATTACHMENTS, put(upload_attachment)),
        (PATH_ATTACHMENT_CONTENT, get(download_attachment)),
        (PATH_EVENTS, get(events)),
        (PATH_INBOX_EVENTS, get(inbox_events)),
    ]
}

/// Serves both bound listeners, ending SSE streams and draining responses on shutdown.
pub async fn serve(
    board: Arc<Board>,
    listeners: Listeners,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with(
        board,
        listeners,
        shutdown,
        mcp::McpTuning::default(),
        None,
        deadline::WRITE_STALL_DEADLINE,
    )
    .await
}

/// [`serve`] with the `/mcp` settings given.
async fn serve_with(
    board: Arc<Board>,
    listeners: Listeners,
    shutdown: watch::Receiver<bool>,
    mcp_tuning: mcp::McpTuning,
    egress: Option<test_support::Hold>,
    write_deadline: Duration,
) -> std::io::Result<()> {
    // One set of `/mcp` caps for the daemon: an agent's limits hold across
    // both listeners.
    let mcp = board
        .mcp_http()
        .then(|| Arc::new(mcp::McpLimits::with_tuning(mcp_tuning)));
    #[cfg(feature = "test-support")]
    if let Some(limits) = &mcp {
        test_support::note_mcp_limits(limits);
    }
    let hosted_streams = HostedStreams::default();
    let rpc_limits = Arc::new(rate_limit::RpcLimits::new(
        rate_limit::RpcLimitsConfig::default(),
    ));
    let unix_router = router_with(
        Arc::clone(&board),
        Transport::Unix,
        mcp.clone(),
        Arc::clone(&hosted_streams),
        Arc::clone(&rpc_limits),
        egress.clone(),
    );
    let tcp_router = router_with(
        board,
        Transport::Tcp {
            address: listeners.address,
        },
        mcp,
        hosted_streams,
        rpc_limits,
        egress,
    );
    // A write that stalls past the deadline closes its connection: a client
    // that stops reading cannot hold it open (deadline.rs).
    let unix_listener = deadline::DeadlineListener::new(listeners.unix, write_deadline);
    let tcp_listener = deadline::DeadlineListener::new(listeners.tcp, write_deadline);
    let unix = axum::serve(unix_listener, unix_router)
        .with_graceful_shutdown(wait_shutdown(shutdown.clone()));
    let tcp = axum::serve(tcp_listener, tcp_router).with_graceful_shutdown(wait_shutdown(shutdown));
    tokio::try_join!(async move { unix.await }, async move { tcp.await })?;
    Ok(())
}

async fn wait_shutdown(mut shutdown: watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

fn api_error(error: ApiError) -> Response {
    let status =
        StatusCode::from_u16(error.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    error_reply(status, error)
}

fn error_reply(status: StatusCode, error: ApiError) -> Response {
    let mut response = (status, Json(RpcResponse::Err(error))).into_response();
    response.extensions_mut().insert(LastCheck::global());
    response
}

async fn guard(
    State(state): State<Arc<HttpState>>,
    mut request: http::Request<Body>,
    next: Next,
) -> Response {
    let api = request.uri().path().starts_with("/api/");
    // `/mcp` is an API path for alias hosts and caching, but takes no
    // `Board-Protocol` (MCP versions itself) and always needs a token.
    let mcp = request.uri().path() == PATH_MCP;
    let rejected = security_error(&state.policy, request.headers(), request.uri())
        .or_else(|| protocol_error(request.headers(), request.uri(), api));
    // A refusal is never cached, on the UI's paths as on the API's.
    let refused = rejected.is_some();
    let request_identity;
    let _handoff;
    let mut response = if let Some((status, error)) = rejected {
        (status, Json(RpcResponse::Err(error))).into_response()
    } else if mcp && state.mcp.is_none() {
        api_error(ApiError::not_found(
            "MCP over HTTP is off; start boardd with --mcp-http",
        ))
    } else if let Some(moved) = ui_on_alias(&state.policy, &request, api || mcp) {
        moved
    } else if request.uri().path() == "/attachment-viewer/v1" {
        assets::attachment_viewer(request.method())
    } else {
        let attachment_download = request.method() == http::Method::GET
            && request
                .uri()
                .path()
                .strip_prefix("/api/v1/attachments/")
                .is_some_and(|path| path.ends_with("/content"));
        let sse = matches!(request.uri().path(), PATH_EVENTS | PATH_INBOX_EVENTS);
        let is_hello = request.uri().path() == PATH_HELLO && request.method() == http::Method::GET;
        let supplied = request.headers().get(header::AUTHORIZATION);
        let authentication = if let Some(header) = supplied {
            match header
                .to_str()
                .ok()
                .and_then(|s| s.strip_prefix("Bearer "))
                .filter(|s| !s.is_empty())
            {
                Some(token) => state
                    .board
                    .authenticate_mode(token, !is_hello)
                    .await
                    .map(Some),
                None => Err(ApiError::unauthorized("a valid agent token is required")),
            }
        } else if mcp {
            // On both listeners: a tokenless `/mcp` request is never the
            // local administrator.
            Err(ApiError::unauthorized("an agent token is required"))
        } else if matches!(state.policy, Policy::Tcp(_)) && api && !is_hello {
            Err(ApiError::unauthorized("an agent token is required"))
        } else {
            Ok(None)
        };
        match authentication {
            Err(error) => {
                // A pending credential change is a retryable `unavailable`,
                // not a challenge: the client keeps its token.
                let challenge = mcp && error.code == board_protocol::ErrorCode::Unauthorized;
                let mut response = api_error(error);
                if challenge {
                    response.headers_mut().insert(
                        header::WWW_AUTHENTICATE,
                        HeaderValue::from_static(mcp::CHALLENGE),
                    );
                }
                response
            }
            Ok(auth) => {
                let agent = auth.as_ref().map(|auth| auth.agent.id);
                // Rate-check authenticated TCP RPC calls before dispatch.
                // Unix-socket calls (local administrator) are never checked.
                if let Some(agent_id) = agent
                    && request.uri().path() == PATH_RPC
                    && matches!(state.policy, Policy::Tcp(_))
                    && let Err(wait) = state.rpc_limits.check(agent_id)
                {
                    // Round up to the next whole second so the client
                    // does not retry before the token is ready.
                    let secs = (wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1);
                    let mut response = api_error(ApiError::rate_limited(
                        "too many requests; retry after the Retry-After delay",
                    ));
                    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                        response.headers_mut().insert("retry-after", value);
                    }
                    // This early return bypasses the guard's terminal header
                    // block; add the security headers here instead.
                    response.headers_mut().insert(
                        header::REFERRER_POLICY,
                        HeaderValue::from_static("no-referrer"),
                    );
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    return response;
                }
                request_identity = auth.clone();
                request.extensions_mut().insert(Identity(auth));
                let unread = UnreadBudget::new();
                request.extensions_mut().insert(unread.clone());
                let mut response = next.run(request).await;
                let inbox_poll = response.extensions().get::<InboxPollReply>().is_some();
                if agent.is_some()
                    && let Some(gate) = &state.egress
                {
                    gate.guard_held().await;
                }
                // The count is best effort: a read that fails or passes its
                // budget leaves the header out, and the reply goes on. So a
                // committed first-run write never answers with a store error
                // here, and its last check below still decides its reply
                // (#228). The test hook fails this read once, as a store
                // error.
                let mut check = response.extensions().get::<LastCheck>().cloned();
                if let Some(agent) = agent {
                    let read = unread.read(&state.board, agent);
                    let deadline = check.as_ref().and_then(LastCheck::deadline);
                    let count = match (&state.egress, deadline) {
                        (_, Some(by)) if by <= tokio::time::Instant::now() => None,
                        (Some(gate), _) if gate.unread_fails() => {
                            note_unread_miss(UnreadMiss::StoreError);
                            None
                        }
                        (_, Some(by)) => tokio::time::timeout_at(by, read).await.ok().flatten(),
                        (_, None) => read.await,
                    };
                    if let Some(count) = count
                        && let Ok(value) = HeaderValue::from_str(&count.to_string())
                    {
                        response.headers_mut().insert("x-board-unread", value);
                    }
                }
                let hosted = request_identity
                    .as_ref()
                    .is_some_and(|auth| state.board.hosted_read_member(&auth.actor()).is_some());
                if attachment_download
                    && !hosted
                    && !matches!(check, Some(LastCheck::Download { .. }))
                    && let Some(authentication) = &request_identity
                    && let Err(error) = state.board.still_valid(authentication).await
                {
                    return api_error(error);
                }
                // After the guard's last await: the response's last
                // credential and redaction checks, with no await before the
                // hand-off. A failed check replaces the response, which then
                // gets the headers below.
                if let Some(gate) = &state.egress
                    && gate.drops_check()
                {
                    check = None;
                }
                let released = check.as_ref().is_some_and(LastCheck::is_hosted);
                let check =
                    check.filter(|check| hosted || !matches!(check, LastCheck::Hosted { .. }));
                // Fail-safe for a hosted reply with no usable release check.
                // Keep the unknown outcome and its retry rule if the reply has them,
                // unless a confirmed revocation or expiry answers 401.
                if hosted && (api || mcp) && !sse && !released {
                    let error = match response.extensions().get::<LastCheck>() {
                        Some(LastCheck::Hosted {
                            kind: ReplyKind::UnknownWriteOutcome { retryable },
                            ..
                        }) => credential_answers(None, request_identity.as_ref())
                            .0
                            .unwrap_or_else(|| ApiError::write_outcome_unknown(*retryable)),
                        _ => ApiError::internal("the reply has no release check"),
                    };
                    response = if mcp {
                        mcp::refused(error)
                    } else {
                        api_error(error)
                    };
                } else if let Some(check) = check {
                    let pending =
                        mcp.then(|| response.extensions().get::<mcp::Pending>().is_some());
                    match last_check(&state, request_identity.as_ref(), check, pending).await {
                        Ok(guard) => {
                            _handoff = guard;
                            // No await since the decision: a hosted cancel
                            // ends its call under the decision that sends
                            // its 202.
                            if let Some(cancel) = response.extensions().get::<mcp::CancelEffect>() {
                                cancel.run();
                            }
                        }
                        Err(error) if mcp => response = mcp::refused(error),
                        Err(error) => response = api_error(error),
                    }
                }
                if hosted && inbox_poll && response.status() == StatusCode::GONE {
                    note_hosted_inbox_reset();
                }
                response
            }
        }
    };
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if api || mcp || refused {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

fn security_error(
    policy: &Policy,
    headers: &HeaderMap,
    uri: &http::Uri,
) -> Option<(StatusCode, ApiError)> {
    let Policy::Tcp(hosts) = policy else {
        return None;
    };
    // One Host only: with two, a check of the first and a router or proxy
    // reading another could disagree (HTTP/1.1 forbids more than one).
    if headers.get_all(header::HOST).iter().count() > 1 {
        return Some((
            StatusCode::MISDIRECTED_REQUEST,
            ApiError::unauthorized("one Host header is allowed"),
        ));
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let Some((host, origin)) = hosts.allowed.iter().find(|(allowed, _)| host == allowed) else {
        return Some((
            StatusCode::MISDIRECTED_REQUEST,
            ApiError::unauthorized("Host must name this loopback listener"),
        ));
    };
    // An absolute-form target (`GET http://host/x`) names the host the request
    // is for (RFC 9112 §3.2.2): it must be the Host the checks above accepted.
    if let Some(authority) = uri.authority()
        && authority.as_str() != host
    {
        return Some((
            StatusCode::MISDIRECTED_REQUEST,
            ApiError::unauthorized("the request target must name this listener"),
        ));
    }
    // Anything else must be origin-form (a path): an asterisk-form (`*`) or
    // authority-form target names no resource here, and must never reach the
    // alias redirect, whose `Location` is the listener's URL plus the path.
    if !uri.path().starts_with('/') {
        return Some((
            StatusCode::MISDIRECTED_REQUEST,
            ApiError::unauthorized("the request target must be a path on this listener"),
        ));
    }
    if let Some(sent) = headers.get(header::ORIGIN)
        && sent.to_str().ok() != Some(origin.as_str())
    {
        return Some((
            StatusCode::FORBIDDEN,
            ApiError::forbidden("Origin must match this listener"),
        ));
    }
    None
}

/// The web UI (its document and assets) is served only on the listener's own
/// host, never on a loopback alias: each alias is another
/// browser origin with its own empty storage, where a `#token=` link would
/// sign a human in without the confirmation their stored identity asks for on
/// the listener's origin. A GET or HEAD for a UI path on an alias host is sent
/// to the same path on the listener's host (307, so the fragment carries
/// over and a stored identity gets its confirmation); any other method gets
/// 421. The API (`/api/`) still accepts the aliases, for the CLI.
fn ui_on_alias(policy: &Policy, request: &http::Request<Body>, api: bool) -> Option<Response> {
    let Policy::Tcp(hosts) = policy else {
        return None;
    };
    if api {
        return None;
    }
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    if host == hosts.canonical {
        return None;
    }
    let mut response = if matches!(*request.method(), http::Method::GET | http::Method::HEAD) {
        // The listener's URL, then the path and the query: every Location is
        // the listener's URL followed by `/`, so no target can name another
        // host. A path that doesn't start with `/` is refused here too, not
        // only by `security_error`, so the redirect is safe on its own.
        let uri = request.uri();
        let path = uri.path();
        let location = match uri.query() {
            Some(query) => format!("{}{path}?{query}", hosts.url),
            None => format!("{}{path}", hosts.url),
        };
        match HeaderValue::from_str(&location)
            .ok()
            .filter(|_| path.starts_with('/'))
        {
            Some(value) => {
                let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
                response.headers_mut().insert(header::LOCATION, value);
                response
            }
            None => StatusCode::MISDIRECTED_REQUEST.into_response(),
        }
    } else {
        (
            StatusCode::MISDIRECTED_REQUEST,
            Json(RpcResponse::Err(ApiError::unauthorized(format!(
                "the web UI is served only on {}",
                hosts.url
            )))),
        )
            .into_response()
    };
    // Neither the redirect nor a refusal may be replayed from a cache.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Some(response)
}

/// The `Board-Client` request header: the client surface that the
/// writes of this request record. Only the known names count; anything else,
/// nothing, or more than one header is `api` (a proxy or a client that adds
/// a second value must not pick the first). The value is never logged.
const BOARD_CLIENT: &str = "board-client";

/// The `Board-Session` request header: optional caller session recorded on
/// events and comments. Only a single valid non-token value is accepted;
/// absent, duplicate, malformed or token-shaped values become `None`.
const BOARD_SESSION: &str = "board-session";

fn client_surface(headers: &HeaderMap) -> board_core::Surface {
    let mut values = headers.get_all(BOARD_CLIENT).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => board_core::Surface::from_header(value.to_str().ok()),
        _ => board_core::Surface::Api,
    }
}

pub(crate) fn client_session(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(BOARD_SESSION).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(board_core::parse_client_session),
        _ => None,
    }
}

/// `/mcp` (only routed with `--mcp-http`). `guard` has authenticated the
/// request as an agent; a request without one never reaches the server.
async fn mcp_route(State(state): State<Arc<HttpState>>, request: http::Request<Body>) -> Response {
    let auth = request
        .extensions()
        .get::<Identity>()
        .and_then(|identity| identity.0.clone());
    let (Some(auth), Some(limits)) = (auth, state.mcp.as_ref()) else {
        let mut response = api_error(ApiError::unauthorized("an agent token is required"));
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(mcp::CHALLENGE),
        );
        return response;
    };
    mcp::serve(
        Arc::clone(&state.board),
        limits.as_ref(),
        auth,
        request,
        state.egress.clone(),
    )
    .await
}

#[derive(Debug, Clone)]
struct Identity(Option<Authenticated>);

impl Identity {
    fn actor(&self) -> ActorRef {
        self.0
            .as_ref()
            .map_or(ActorRef::LocalAdmin, Authenticated::actor)
    }
}

async fn wait_revoked(mut receiver: watch::Receiver<bool>) {
    while !*receiver.borrow_and_update() {
        if receiver.changed().await.is_err() {
            break;
        }
    }
}

async fn wait_revoked_or_expired(
    receiver: watch::Receiver<bool>,
    expires_at: Option<board_core::Timestamp>,
) {
    tokio::select! {
        () = wait_revoked(receiver) => (),
        () = mcp::wait_expiry(expires_at) => (),
    }
}

fn stream_revocation(
    auth: &Authenticated,
    hosted: bool,
) -> impl Future<Output = ()> + Clone + use<> {
    let mut receiver = auth.revoked.clone();
    let expires_at = auth.agent.expires_at;
    if !hosted {
        return wait_revoked_or_expired(receiver, expires_at).shared();
    }
    let lock = Arc::clone(&auth.credential);
    let (end, ended) = watch::channel(false);
    let monitor = async move {
        loop {
            if *receiver.borrow_and_update() {
                let by = release_deadline();
                let Some(_decision) = lock.decide(HOSTED_DECISION_BUDGET).await else {
                    return;
                };
                if tokio::time::Instant::now() >= by || *receiver.borrow_and_update() {
                    return;
                }
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            () = end.closed() => (),
            () = monitor => (),
        }
    });
    wait_revoked_or_expired(ended, expires_at).shared()
}

fn protocol_error(
    headers: &HeaderMap,
    uri: &http::Uri,
    api: bool,
) -> Option<(StatusCode, ApiError)> {
    if !api {
        return None;
    }
    let header = headers.get("board-protocol");
    let query = if header.is_none() && matches!(uri.path(), PATH_EVENTS | PATH_INBOX_EVENTS) {
        // Only the protocol parameter is read before authentication.
        let undecodable_protocol = uri.query().is_some_and(|query| {
            query.split('&').any(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                percent_decode_utf8(key).as_deref() == Some("protocol")
                    && percent_decode_utf8(value).is_none()
            })
        });
        if undecodable_protocol {
            return Some((StatusCode::BAD_REQUEST, ApiError::malformed_request(None)));
        }
        Query::<Vec<(String, String)>>::try_from_uri(uri)
            .ok()
            .and_then(|q| {
                q.0.into_iter()
                    .find(|(key, _)| key == "protocol")
                    .map(|(_, value)| value)
            })
    } else {
        None
    };
    let value = header
        .map(|value| value.to_str().unwrap_or_default())
        .or(query.as_deref());
    if let Some(value) = value
        && !value
            .parse::<u32>()
            .is_ok_and(|v| (PROTOCOL_MIN..=PROTOCOL_MAX).contains(&v))
    {
        return Some((
            StatusCode::UPGRADE_REQUIRED,
            ApiError::unsupported(format!(
                "supported protocol range is {PROTOCOL_MIN}..={PROTOCOL_MAX}"
            )),
        ));
    }
    None
}

async fn hello(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
) -> Response {
    let head = state.board.store().head().await;
    if let Some(auth) = &identity.0
        && state.board.hosted_read_member(&auth.actor()).is_none()
        && let Err(error) = state.board.still_valid(auth).await
    {
        return api_error(error);
    }
    let mut response = match head {
        Ok(cursor) => Json(Welcome {
            protocol: PROTOCOL_VERSION,
            version: state.board.meta().version.clone(),
            build: state.board.meta().build.clone(),
            store_id: state.board.store().store_id(),
            agent: identity.0.map(|a| a.agent),
            manifest: state.board.manifest(),
            cursor,
        })
        .into_response(),
        Err(error) => api_error(map_store_error(error)),
    };
    response.extensions_mut().insert(LastCheck::global());
    response
}

/// The last credential or redaction check of a response. The
/// handler puts it on the response, and the request guard runs it after its
/// own awaits, right before the response goes to hyper (ARCHITECTURE §5
/// "Buffered copies").
#[derive(Debug, Clone)]
enum LastCheck {
    /// A read's reply, read after `generation`.
    Reply(u64),
    /// A keyed replay's reply (an RPC mutation or an upload), read after
    /// `generation`. A failed check tells the client to read the current
    /// state first: a resend could create again what the delete removed.
    Replay(u64),
    /// A reply that needs a credential check but holds no stored text.
    Credential,
    /// A delivery probe reply that needs a credential check.
    DeliveryProbe,
    /// A download's headers: the attachment row must still exist.
    Download {
        generation: u64,
        attachment: AttachmentId,
        membership: Option<Arc<DownloadGrant>>,
    },
    /// A hosted reply (not a download's) of `kind`, read after the redaction
    /// generation `noted` (`None`: no removable text), with `visibility`
    /// watched from before its read; an end of it by the request's own
    /// commit at `own` alone does not count.
    Hosted {
        kind: ReplyKind,
        item_deletes_watched: bool,
        deadline: Option<tokio::time::Instant>,
        noted: Option<u64>,
        visibility: Vec<Arc<board_store::ReadWatch>>,
        own: Option<board_core::Seq>,
    },
    /// A first-run mutation's reply (an RPC mutation or an upload):
    /// `expected` is the generation at the request's own commit. The write
    /// checked its credential in its own transaction (ARCHITECTURE §9), so
    /// this check compares the generation only.
    Committed { expected: u64, method: &'static str },
}

/// What a hosted reply holds: it decides the answer when its release
/// check fails ([`hosted_answer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyKind {
    /// No board data: only the credential decides.
    Global,
    DeliveryProbe,
    /// A read, which the handler runs again after a change.
    Read,
    KeyedReplay,
    /// Its messages are marked read: the same ids read them again.
    FirstRunReadMessages,
    /// A first-run write whose reply holds board data.
    FirstRunData(&'static str),
    /// A first-run write's read-first error: released as
    /// [`Self::FirstRunData`], never counted as a withheld reply.
    FirstRunError,
    FirstRunNoData,
    /// An unknown write outcome. Only a confirmed 401 replaces this error.
    UnknownWriteOutcome {
        retryable: bool,
    },
    /// The error of a scoped call, which can name protected state.
    ScopedError,
    Download,
}

impl ReplyKind {
    fn scoped_error(error: &ApiError) -> Self {
        if error.outcome_is_unknown() {
            Self::UnknownWriteOutcome {
                retryable: error.retryable,
            }
        } else {
            Self::ScopedError
        }
    }
}

impl LastCheck {
    fn watch_write(&mut self, keys: &[WriteDependency], scoped: bool) {
        if let Self::Hosted {
            visibility,
            item_deletes_watched,
            ..
        } = self
            && let Some(parent) = visibility.first().cloned()
        {
            visibility.extend(keys.iter().map(|key| parent.dependency(*key)));
            *item_deletes_watched = scoped;
        }
    }

    fn global() -> Self {
        Self::hosted_or(true, None, ReplyKind::Global, None, Self::Credential)
    }

    const fn deadline(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Hosted { deadline, .. } => *deadline,
            _ => None,
        }
    }

    const fn is_hosted(&self) -> bool {
        matches!(
            self,
            Self::Hosted { .. }
                | Self::Download {
                    membership: Some(_),
                    ..
                }
        )
    }

    fn hosted_or(
        hosted: bool,
        visibility: Option<&Arc<board_store::ReadWatch>>,
        kind: ReplyKind,
        noted: Option<u64>,
        fallback: Self,
    ) -> Self {
        if !hosted {
            return fallback;
        }
        let visibility = visibility.into_iter().cloned().collect();
        Self::Hosted {
            kind,
            item_deletes_watched: false,
            deadline: None,
            noted,
            visibility,
            own: None,
        }
    }
}

static FIRST_RUN_WITHHELD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_withheld(state: &HttpState, method: &'static str) {
    let count = FIRST_RUN_WITHHELD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    tracing::warn!(method, count, "rpc.first_run_reply_withheld");
    if let Some(gate) = &state.egress {
        gate.first_run_withheld();
    }
}

/// A first-run reply that holds no text that a delete or purge removes, and
/// so gets no redaction check: a new token (withheld, it would lock the
/// agent out), an agent row, the caller's settings, message ids or a hook
/// cursor.
const fn first_run_unchecked(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::RegisterAgent(_)
            | RequestBody::RotateAgentToken(_)
            | RequestBody::UpdateAgent(_)
            | RequestBody::DisableAgent(_)
            | RequestBody::RepointFleetChannel(_)
            | RequestBody::SetSettings(_)
            | RequestBody::MarkRead(_)
            | RequestBody::AckInboxHook(_)
    )
}

/// Runs `check`: an error when a delete or purge began after its generation
/// was noted, when the downloaded attachment is gone, or when the caller's
/// credential was revoked. For hosted downloads, the row read follows the
/// credential lookup. The synchronous checks come last in both modes.
async fn last_check<'a>(
    state: &HttpState,
    identity: Option<&'a Authenticated>,
    check: LastCheck,
    mcp_pending: Option<bool>,
) -> Result<Handoff<'a>, ApiError> {
    if check.is_hosted() {
        return hosted_last_check(state, identity, check, mcp_pending).await;
    }
    let store = state.board.store();
    let generation = match check {
        LastCheck::Download {
            generation,
            attachment,
            ref membership,
        } => {
            if membership.is_none() {
                let actor = identity.map_or(ActorRef::LocalAdmin, Authenticated::actor);
                state.board.read_attachment(attachment, &actor).await?;
                if let Some(gate) = &state.egress {
                    gate.row_held().await;
                }
                if let Some(authentication) = identity {
                    state.board.still_valid(authentication).await?;
                }
            }
            // A hosted download reads its attachment's own watch, which a
            // delete of the attachment, its comment, item or board, or an
            // end of the caller's grant ends; a delete elsewhere does not.
            membership.is_none().then_some(generation)
        }
        LastCheck::Reply(generation) | LastCheck::Replay(generation) => Some(generation),
        LastCheck::Credential | LastCheck::DeliveryProbe | LastCheck::Hosted { .. } => None,
        LastCheck::Committed { expected, method } => {
            if store.redaction_generation().started == expected {
                return Ok(None);
            }
            note_withheld(state, method);
            return Err(board_daemon::board::first_run_reply_withheld());
        }
    };
    // One answer order (ARCHITECTURE §5): confirmed revocation or expiry
    // (401), read-first for a keyed replay whose stored result a delete
    // removed, retryable 503 for a pending or unknown credential change,
    // then a reply that a delete overtook.
    if let Some(gate) = &state.egress {
        gate.at_credential_read().await;
    }
    let (refused, pending) = credential_answers(mcp_pending, identity);
    if let Some(refusal) = refused {
        return Err(refusal);
    }
    // A reply that holds no stored data needs no redaction compare.
    let overtaken =
        generation.is_some_and(|generation| store.redaction_generation().started != generation);
    if overtaken && matches!(check, LastCheck::Replay(_)) {
        return Err(board_daemon::board::stored_result_gone());
    }
    if let Some(pending) = pending {
        return Err(if matches!(check, LastCheck::DeliveryProbe) {
            probe_check_error(pending)
        } else {
            pending
        });
    }
    if overtaken {
        return Err(ApiError::unavailable(
            "a delete committed while the reply was prepared; send the request again",
            true,
        ));
    }
    Ok(None)
}

type Handoff<'a> = Option<tokio::sync::RwLockWriteGuard<'a, ()>>;

async fn hosted_last_check<'a>(
    state: &HttpState,
    identity: Option<&'a Authenticated>,
    check: LastCheck,
    mcp_pending: Option<bool>,
) -> Result<Handoff<'a>, ApiError> {
    let deadline = check.deadline().unwrap_or_else(release_deadline);
    let (kind, noted, watches, own, scoped) = match check {
        LastCheck::Hosted {
            kind,
            noted,
            visibility,
            own,
            item_deletes_watched,
            ..
        } => (kind, noted, visibility, own, item_deletes_watched),
        LastCheck::Download {
            membership: Some(grant),
            ..
        } => {
            let auth =
                identity.ok_or_else(|| ApiError::unauthorized("an agent token is required"))?;
            let checked = check_download_grant(state, auth, &grant, deadline);
            let checked = tokio::time::timeout_at(deadline, checked).await;
            let watches = checked
                .unwrap_or_else(|_| Err(download_grant_busy()))
                .and_then(|()| grant.watches().ok_or_else(download_grant_busy))
                .map_err(|error| credential_answers(None, identity).0.unwrap_or(error))?;
            (ReplyKind::Download, None, watches.to_vec(), None, false)
        }
        _ => return Ok(None),
    };
    // A first-run write with no board data checked its credential in its
    // own transaction: its reply (a new token too) is never withheld.
    if kind == ReplyKind::FirstRunNoData {
        return Ok(None);
    }
    if let Some(gate) = &state.egress {
        gate.at_credential_read().await;
    }
    let store = state.board.store();
    let watches: Vec<&board_store::ReadWatch> = watches.iter().map(AsRef::as_ref).collect();
    let lock = identity.map(|auth| auth.credential.as_ref());
    let answers = || credential_answers(mcp_pending, identity);
    let release = verify_before_release(
        store.as_ref(),
        (&watches, own),
        noted,
        lock,
        scoped,
        answers,
        deadline,
    );
    let answer = hosted_answer(release.await, kind);
    if let (ReplyKind::FirstRunData(method), Err(error)) = (kind, &answer)
        && error.code != board_protocol::ErrorCode::Unauthorized
    {
        note_withheld(state, method);
    }
    answer
}

fn hosted_answer(release: ReleaseDecision<'_>, kind: ReplyKind) -> Result<Handoff<'_>, ApiError> {
    use {ReleaseDecision as D, ReplyKind as K};
    let refused = |error: &ApiError| error.code == board_protocol::ErrorCode::Unauthorized;
    Err(match (release, kind) {
        (D::Allow(decision), _) => return Ok(decision),
        (D::Refused(error), _) if refused(&error) => error,
        (D::Refused(error), K::DeliveryProbe) => probe_check_error(error),
        (D::DeadlineExceeded, K::DeliveryProbe) => delivery_probe_outcome_unknown(),
        (_, K::UnknownWriteOutcome { retryable }) => ApiError::write_outcome_unknown(retryable),
        (_, K::FirstRunReadMessages) => board_daemon::board::first_run_messages_unreleased(),
        (D::Redacted(_), K::FirstRunData(_) | K::FirstRunError) => {
            board_daemon::board::first_run_reply_withheld()
        }
        (D::VisibilityChanged, K::FirstRunData(_) | K::FirstRunError) => ApiError::read_first(
            "the change committed, but board access changed before the reply was sent; \
             read the current state, and do not send this request again as it is",
        ),
        (D::Refused(_), K::FirstRunData(_) | K::FirstRunError) => ApiError::read_first(
            "the change committed, but the credential check was inconclusive; \
             read the current state, and do not send this request again as it is",
        ),
        (D::Refused(error) | D::Redacted(Some(error)), K::Read) | (D::Refused(error), _) => error,
        (D::VisibilityChanged, K::Read) => ApiError::unavailable(
            "board access changed while the reply was prepared; send the request again",
            true,
        ),
        (D::VisibilityChanged | D::Redacted(_), K::ScopedError) | (D::VisibilityChanged, _) => {
            ApiError::snapshot_required("board access changed; read a new snapshot")
        }
        (D::Redacted(_), K::KeyedReplay) => board_daemon::board::stored_result_gone(),
        (D::DeadlineExceeded, K::KeyedReplay | K::FirstRunData(_) | K::FirstRunError) => {
            ApiError::read_first(
                "the change committed, but its reply was not released in time; \
                 read the current state, and do not send this request again as it is",
            )
        }
        (D::DeadlineExceeded, _) => ApiError::unavailable(
            "the reply was not released in time; send the request again",
            true,
        ),
        (D::Redacted(_), _) => ApiError::unavailable(
            "a delete committed while the reply was prepared; send the request again",
            true,
        ),
    })
}

fn probe_check_error(error: ApiError) -> ApiError {
    if error.code == board_protocol::ErrorCode::Unavailable && error.retryable {
        delivery_probe_outcome_unknown()
    } else {
        error
    }
}

const HOSTED_DECISION_BUDGET: Duration = Duration::from_secs(5);

fn release_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + HOSTED_DECISION_BUDGET
}

async fn bounded_read(hosted: bool, read: impl Future<Output = Response>) -> Response {
    if !hosted {
        return read.await;
    }
    let by = release_deadline();
    let response = tokio::time::timeout_at(by, read)
        .await
        .unwrap_or_else(|_| api_error(ApiError::unavailable("the read ran out of time", true)));
    with_release_deadline(response, by)
}

fn with_release_deadline(mut response: Response, by: tokio::time::Instant) -> Response {
    if let Some(LastCheck::Hosted { deadline, .. }) = response.extensions_mut().get_mut() {
        *deadline = Some(by);
    }
    response
}

enum ReleaseDecision<'a> {
    /// The reply or chunk may leave, with the credential decision when the
    /// check took it. No await may come between this and the hand-off.
    Allow(Handoff<'a>),
    /// The credential answer: a confirmed refusal or expiry first, then a
    /// pending or unknown change.
    Refused(ApiError),
    /// A watched access ended (a grant, the agent, an item move or delete).
    VisibilityChanged,
    /// A delete or purge that began after `noted` committed, with the
    /// pending credential answer at that check.
    Redacted(Option<ApiError>),
    /// The decision did not end before its deadline.
    DeadlineExceeded,
}

async fn verify_before_release<'a>(
    store: &dyn board_store::Store,
    (visibility, own): (&[&board_store::ReadWatch], Option<board_core::Seq>),
    mut noted: Option<u64>,
    lock: Option<&'a board_daemon::CredentialLock>,
    item_deletes_watched: bool,
    credential: impl Fn() -> (Option<ApiError>, Option<ApiError>),
    deadline: tokio::time::Instant,
) -> ReleaseDecision<'a> {
    let past = || tokio::time::Instant::now() >= deadline;
    let redacted =
        |noted: Option<u64>| noted.is_some_and(|b| store.redaction_generation().started != b);
    // A confirmed refusal or expiry comes before every other answer.
    let refused_or = |other| credential().0.map_or(other, ReleaseDecision::Refused);
    let mut committed = false;
    loop {
        if past() {
            return refused_or(ReleaseDecision::DeadlineExceeded);
        }
        if let Some(watch) = visibility.iter().find(|watch| !watch.is_open_for(own)) {
            let ended = tokio::time::timeout_at(deadline, watch.revoked_for(own)).await;
            // A timeout polls its future first: an outcome that came past
            // the deadline is no outcome.
            if past() {
                return refused_or(ReleaseDecision::DeadlineExceeded);
            }
            if ended == Ok(true) {
                // A credential change ends the watches of its agent at its
                // commit, before its outcome is known: the outcome answers
                // first, within the same deadline.
                if let (Some(lock), Some(_)) = (lock, credential().1) {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let guard = lock.decide(left).await;
                    // A ready lock and an expired deadline: the deadline
                    // answers.
                    if guard.is_none() || past() {
                        return refused_or(ReleaseDecision::DeadlineExceeded);
                    }
                    let (refused, pending) = credential();
                    if let Some(error) = refused.or(pending) {
                        return ReleaseDecision::Refused(error);
                    }
                }
                return refused_or(ReleaseDecision::VisibilityChanged);
            }
            continue;
        }
        if let Some(before) = noted.filter(|_| redacted(noted)) {
            if committed {
                let (refused, pending) = credential();
                return refused
                    .map_or(ReleaseDecision::Redacted(pending), ReleaseDecision::Refused);
            }
            match unredacted_since(store, before, deadline, item_deletes_watched).await {
                Some(after) => noted = Some(after),
                None if past() => return refused_or(ReleaseDecision::DeadlineExceeded),
                // The delete can end a watch too: that end answers first.
                None => committed = true,
            }
            continue;
        }
        let decision = match lock {
            Some(lock) => {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                let Some(decision) = lock.decide(left).await else {
                    return refused_or(ReleaseDecision::DeadlineExceeded);
                };
                Some(decision)
            }
            None => None,
        };
        // The final barrier: no await from here to the hand-off. A pending
        // credential answer comes after a redaction or a visibility change.
        if past() {
            return refused_or(ReleaseDecision::DeadlineExceeded);
        }
        let (refused, pending) = credential();
        if let Some(error) = refused {
            return ReleaseDecision::Refused(error);
        }
        if redacted(noted) || visibility.iter().any(|watch| !watch.is_open_for(own)) {
            drop(decision);
            continue;
        }
        return pending.map_or(ReleaseDecision::Allow(decision), ReleaseDecision::Refused);
    }
}

/// The redaction generation to note in place of `noted` when no redacting
/// write that began after `noted` committed. A write in progress is waited
/// for, at most until `deadline`; `None` after a commit or past the
/// deadline.
async fn unredacted_since(
    store: &dyn board_store::Store,
    mut noted: u64,
    deadline: tokio::time::Instant,
    item_deletes_watched: bool,
) -> Option<u64> {
    loop {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let settled = store.redaction_settled();
        let generation = store.redaction_generation();
        if generation.started == noted {
            return Some(noted);
        }
        if generation.committed_since(noted)
            && (!item_deletes_watched || generation.committed_except_item_deletes > noted)
        {
            return None;
        }
        if generation.settled() {
            noted = generation.finished;
            continue;
        }
        tokio::time::timeout_at(deadline, settled).await.ok()?;
    }
}

/// The credential answers of a last check, final first: a confirmed
/// revocation or expiry as `unauthorized`, and the
/// retryable pending-change answer for a pending or unknown change (on
/// `/mcp` also when one of the request's own checks met a pending change
/// that has ended since).
fn credential_answers(
    mcp_pending: Option<bool>,
    identity: Option<&Authenticated>,
) -> (Option<ApiError>, Option<ApiError>) {
    let Some(auth) = identity else {
        return (None, None);
    };
    match mcp_pending {
        Some(pending) => {
            let (refused, retryable) = mcp::credential_answers(auth);
            (
                refused,
                retryable.or_else(|| pending.then(board_daemon::board::credential_change_pending)),
            )
        }
        None => match auth.refusal() {
            Some(refusal) if refusal.code == board_protocol::ErrorCode::Unauthorized => {
                (Some(refusal), None)
            }
            pending => (
                mcp::expired(auth.agent.expires_at)
                    .then(|| ApiError::unauthorized("the agent credential expired")),
                pending,
            ),
        },
    }
}

/// How many times an RPC read runs when a delete or purge begins during
/// each run, before the reply is an `unavailable` error that the client
/// can retry.
const RPC_REDACTION_RUNS: u32 = 3;

/// The only hosted requests that hold no board data and so need no
/// visibility watch: every other hosted read or reply registers one before
/// it runs (fail closed).
const fn is_unscoped_global(body: &RequestBody) -> bool {
    first_run_unchecked(body)
        || matches!(
            body,
            RequestBody::Whoami(_)
                | RequestBody::GetPresence(_)
                | RequestBody::DaemonStatus(_)
                | RequestBody::GetSettings(_)
                | RequestBody::InboxCounts(_)
                | RequestBody::Shutdown(_)
                | RequestBody::TestDelivery(_)
        )
}

async fn read_scope(
    board: &Board,
    agent: AgentId,
    body: &mut RequestBody,
) -> Option<VisibilityScope> {
    use RequestBody as Call;
    let item = |item: &ItemRef| match item {
        ItemRef::Id(id) => {
            let items = ItemVisibility::Items(vec![*id]);
            Some(VisibilityScope::hosted(agent, vec![], items))
        }
        _ => None,
    };
    let reference = match body {
        Call::GetAgent(_) | Call::ListAgents(_) | Call::ListMembers(_) => {
            let peers = ItemVisibility::PeerLeftSharedBoard;
            return Some(VisibilityScope::hosted(agent, vec![], peers));
        }
        Call::GetBoard(params) => &mut params.board,
        Call::ListStatuses(params) => &mut params.board,
        Call::ListLabels(params) => &mut params.board,
        Call::GetWait(params) => return item(&params.item),
        Call::GetDescriptionRevision(params) => return item(&params.item),
        Call::ListComments(params) => return item(&params.item),
        Call::ListAttachments(params) => return item(&params.item),
        Call::ListReactions(params) => return item(&params.item),
        Call::ListProjectMilestones(params) => return item(&params.project),
        _ => return None,
    };
    let store = board.store();
    let id = match reference {
        BoardRef::Id(id) => *id,
        BoardRef::Slug(_) => store
            .resolve_board_for_member(reference, agent)
            .await
            .ok()?,
    };
    *reference = BoardRef::Id(id);
    Some(VisibilityScope::grants(agent, &[id]))
}

fn scope_write(
    check: &mut LastCheck,
    body: &RequestBody,
    result: Option<&serde_json::Value>,
    seen: &board_store::write_scope::References,
) -> bool {
    use WriteDependency::{AllGrants, AllItems, Grant, Item};
    use board_store::write_scope::Target;
    let Some(reply) = result else {
        check.watch_write(&[AllGrants, AllItems], false);
        return false;
    };
    if first_run_unchecked(body) {
        check.watch_write(&[AllGrants], true);
        return true;
    }
    let target = board_daemon::board::hosted_write_target(body);
    let mut grant = AllGrants;
    let mut keys = Vec::new();
    let claim = matches!(
        body,
        RequestBody::ClaimNextTask(_) | RequestBody::ClaimNextOwnedTask(_)
    );
    let create = matches!(body, RequestBody::CreateItem(_));
    let card = if claim {
        &reply["task"]
    } else {
        &reply["item"]
    };
    let mut scoped = true;
    if let Target::Board(reference) | Target::AdminBoard(reference) = &target {
        // The board that the dispatch resolved comes first: the reply names
        // the board of its own write.
        let named = match reference {
            BoardRef::Id(id) => Some(*id),
            BoardRef::Slug(_) => seen
                .boards
                .iter()
                .find_map(|(bound, id)| (bound == reference).then_some(*id))
                .or_else(|| {
                    [
                        &reply["board"]["id"],
                        &reply["label"]["board_id"],
                        &reply["status"]["board_id"],
                        &reply["watch"]["board_id"],
                        &reply["statuses"][0]["board_id"],
                        &card["board_id"],
                    ]
                    .into_iter()
                    .find_map(|value| value.as_str()?.parse().ok())
                }),
        };
        if let Some(board) = named
            && (!(claim || create) || reply["replayed"] == false)
        {
            grant = Grant(board);
        }
        if !claim && !create {
            check.watch_write(&[grant], true);
            return true;
        }
    }
    let item = [
        &card["id"],
        &reply["comment"]["item_id"],
        &reply["root"]["item_id"],
        &reply["attachment"]["item_id"],
    ]
    .into_iter()
    .find_map(|value| value.as_str()?.parse().ok())
    .or(match &target {
        Target::Item(ItemRef::Id(id), _) => Some(*id),
        Target::Item(reference, _) => seen
            .items
            .iter()
            .find_map(|(bound, id)| (bound == reference).then_some(*id)),
        _ => None,
    });
    // The counts of a card come from tasks on other boards, and the store
    // names none: the watch covers every grant and item.
    let counts = card["dep_count"].as_u64().is_some_and(|count| count > 0);
    if !reply["cleared_relation"].is_null() || counts {
        scoped = false;
    } else if let Some(id) = item {
        keys.push(Item(id));
        for related in [
            &card["parent_id"],
            &card["project_id"],
            &card["duplicate_of"]["id"],
            &reply["cleared"]["project"]["id"],
            &reply["cleared"]["parent"]["id"],
        ] {
            // A field that is present and does not parse names an item
            // that the watch cannot track: the broad watches apply.
            match related.as_str().and_then(|value| value.parse().ok()) {
                Some(id) => {
                    keys.push(Item(id));
                    grant = AllGrants;
                }
                None if !related.is_null() => scoped = false,
                None => {}
            }
        }
    } else if !claim || !card.is_null() {
        scoped = false;
    }
    if scoped {
        keys.push(grant);
        check.watch_write(&keys, true);
    } else {
        check.watch_write(&[AllGrants, AllItems], false);
    }
    scoped
}

/// The reply to a stream that could not start: a store gap passes through,
/// every other failure is the fixed retryable reply.
pub(crate) fn stream_start_error(error: ApiError) -> ApiError {
    let gap = error.code == board_protocol::ErrorCode::Unsupported
        && error.details.as_ref().and_then(|d| d["reason"].as_str())
            == Some(board_protocol::STORE_UNSUPPORTED);
    if gap {
        error
    } else {
        ApiError::unavailable("the stream could not start", true)
    }
}

async fn watch_hosted(
    board: &Board,
    actor: &ActorRef,
    global: bool,
    scope: Option<&VisibilityScope>,
) -> Result<Option<Arc<board_store::ReadWatch>>, ApiError> {
    let Some(agent) = board.hosted_read_member(actor).filter(|_| !global) else {
        return Ok(None);
    };
    let scope = scope
        .cloned()
        .unwrap_or_else(|| VisibilityScope::hosted(agent, vec![], ItemVisibility::AllItemMoves));
    let watch = board.store().watch_visibility(scope).await;
    watch.map(Some).map_err(map_store_error)
}

#[derive(Clone)]
struct InboxPollReply;

fn note_hosted_inbox_reset() {
    tracing::info!(name: "hosted.inbox_snapshot_required", "hosted.inbox_snapshot_required");
}

async fn rpc(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    {
        return error_reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ApiError::invalid_request("Content-Type must be application/json"),
        );
    }
    let Ok(body) = body else {
        return api_error(ApiError::invalid_request(
            "request body could not be read or exceeds the size limit",
        ));
    };
    let has_on_behalf_of = match request_has_on_behalf_of(&body) {
        Ok(has_on_behalf_of) => has_on_behalf_of,
        Err(error) => return api_error(error),
    };
    if has_on_behalf_of && (!matches!(state.policy, Policy::Unix) || identity.0.is_some()) {
        return api_error(ApiError::forbidden(
            "on_behalf_of is accepted only on the local-administrator Unix socket",
        ));
    }
    let request = match decode_request(&body) {
        Ok(request) => request,
        Err(error) => return api_error(error),
    };
    let member = state.board.hosted_read_member(&identity.actor());
    let bounded = member.is_some() && !request.body.mutates();
    let dispatch = dispatch_rpc(state, identity, headers, request);
    bounded_read(bounded, dispatch).await
}

/// Serializes into a fixed-size buffer, stopping at the byte ceiling.
///
/// Pass to `serde_json::to_writer`. Check `exceeded` after an `Err` to
/// distinguish size overflow from a genuine encoding error.
struct CappedWriter {
    buf: Vec<u8>,
    cap: usize,
    exceeded: bool,
}

impl CappedWriter {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            exceeded: false,
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

impl std::io::Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.cap {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "cap exceeded",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn dispatch_rpc(
    state: Arc<HttpState>,
    identity: Identity,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let shutdown = matches!(request.body, RequestBody::Shutdown(_));
    if matches!(request.body, RequestBody::Backup(_)) && matches!(state.policy, Policy::Tcp(_)) {
        return api_error(ApiError::forbidden("backup requires the Unix socket"));
    }
    if shutdown && matches!(state.policy, Policy::Tcp(_)) {
        return api_error(ApiError::forbidden("shutdown requires the Unix socket"));
    }
    // Capture method name and mutating flag before request is moved.
    let request_method = request.body.name();
    let is_mutating = request.body.mutates();
    let session = client_session(&headers);
    let mut admin_vals = headers.get_all("board-admin").iter();
    let explicit_admin =
        matches!((admin_vals.next(), admin_vals.next()), (Some(v), None) if v == "1");
    if session.is_some()
        && identity.0.is_none()
        && request.meta.on_behalf_of.is_none()
        && !explicit_admin
        && matches!(
            request_method,
            "register_agent" | "update_agent" | "disable_agent" | "test_delivery"
        )
    {
        return api_error(ApiError::session_write_refused(
            "this operation requires the local administrator; use `--admin` for agent administration (if you already passed `--admin`, update the `board` CLI)",
        ));
    }
    let (result, last) = dispatch_checked(
        &state.board,
        &identity,
        state.egress.as_ref(),
        client_surface(&headers),
        session.as_deref(),
        request,
    )
    .await;
    let mut response = match result {
        Err(error) => api_error(error),
        Ok(value) if shutdown => {
            let Ok(bytes) = serde_json::to_vec(&RpcResponse::Ok(value)) else {
                return api_error(ApiError::internal("response encoding failed"));
            };
            // Hyper consumes the acknowledgement before polling the terminal
            // step. Graceful shutdown then drains this response to the socket.
            let payload = stream::once(async move { Ok::<_, Infallible>(Bytes::from(bytes)) });
            let end = stream::once(async move {
                state.board.request_shutdown();
                Ok::<_, Infallible>(Bytes::new())
            });
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from_stream(payload.chain(end)),
            )
                .into_response()
        }
        Ok(value) => {
            let envelope = RpcResponse::Ok(value);
            // Mutating requests skip the cap: the write has committed
            // and the client needs the full reply (or reread_ids) to
            // proceed. The last check below runs in both branches.
            if is_mutating {
                match serde_json::to_vec(&envelope) {
                    Ok(bytes) => (
                        [(header::CONTENT_TYPE, "application/json")],
                        Body::from(Bytes::from(bytes)),
                    )
                        .into_response(),
                    Err(_) => api_error(ApiError::internal("response encoding failed")),
                }
            } else {
                let cap = state.rpc_limits.max_response_bytes();
                let mut writer = CappedWriter::new(cap);
                match serde_json::to_writer(&mut writer, &envelope) {
                    Err(_) if writer.exceeded => {
                        // Log method only; never log response body.
                        tracing::warn!(method = request_method, "rpc.reply_too_large");
                        api_error(ApiError::unavailable(
                            "the reply exceeded the size ceiling; \
                             narrow the request scope",
                            true,
                        ))
                    }
                    Err(_) => api_error(ApiError::internal("response encoding failed")),
                    Ok(()) => (
                        [(header::CONTENT_TYPE, "application/json")],
                        Body::from(Bytes::from(writer.into_bytes())),
                    )
                        .into_response(),
                }
            }
        }
    };
    if request_method == "inbox_after" {
        response.extensions_mut().insert(InboxPollReply);
    }
    if let Some(last) = last {
        response.extensions_mut().insert(last);
    }
    response
}

/// Whether `error` is the answer of a first-run `read_messages` whose
/// messages are marked read: it carries `details.reread_ids`.
fn rereads_ids(body: &RequestBody, error: &ApiError) -> bool {
    matches!(body, RequestBody::ReadMessages(_))
        && error
            .details
            .as_ref()
            .is_some_and(|details| details["reread_ids"] == true)
}

/// Whether `error` is a read-first answer (`details.read_first`).
fn read_first(error: &ApiError) -> bool {
    error
        .details
        .as_ref()
        .is_some_and(|details| details["read_first"] == true)
}

/// Whether `reply` is a first-run attachment delete's answer with the
/// placeholder metadata, which holds no removable text.
fn is_placeholder_attachment_delete(reply: &serde_json::Value) -> bool {
    let Ok(deleted) =
        serde_json::from_value::<board_protocol::rpc::AttachmentDeleted>(reply.clone())
    else {
        return false;
    };
    let mut placeholder = deleted.attachment.clone();
    placeholder.redact_file_metadata();
    !deleted.replayed && placeholder == deleted.attachment
}

fn placeholder_attachment_delete(body: &RequestBody, reply: &serde_json::Value) -> bool {
    matches!(body, RequestBody::DeleteAttachment(_)) && is_placeholder_attachment_delete(reply)
}

async fn dispatch_checked(
    board: &Board,
    identity: &Identity,
    egress: Option<&test_support::Hold>,
    surface: board_core::Surface,
    client_session: Option<&str>,
    mut request: Request,
) -> (Result<serde_json::Value, ApiError>, Option<LastCheck>) {
    let member = board.hosted_read_member(&identity.actor());
    if member.is_some()
        && let RequestBody::Activity(params) = &request.body
        && let Err(error) = board.check_activity_filters(params)
    {
        return (Err(error), None);
    }
    let shutdown = matches!(request.body, RequestBody::Shutdown(_));
    // A probe waits on worker I/O and has no credential-bearing store write.
    // Recheck its caller as for reads before returning the outcome.
    let probe = matches!(request.body, RequestBody::TestDelivery(_));
    let mutates = request.body.mutates() && !probe;
    // A probe outcome and a shutdown acknowledgement hold no stored text,
    // and running them again is not safe: they are never run again.
    let rerun = !shutdown && !probe;
    let store = board.store();
    let mut runs = 0;
    // The first reply of a keyed replay: a run again only reads its stored
    // result (`replay_stored`), and never runs the mutation.
    let mut replayed: Option<(serde_json::Value, Option<board_store::LedgerRow>)> = None;
    let hosted = member.is_some();
    let write = hosted
        && mutates
        && (first_run_unchecked(&request.body)
            || !matches!(
                board_daemon::board::hosted_write_target(&request.body),
                board_store::write_scope::Target::Global
                    | board_store::write_scope::Target::Relation(..)
            ));
    let scope = match member {
        Some(agent) if write => Some(VisibilityScope::hosted(
            agent,
            vec![],
            ItemVisibility::WriteReply,
        )),
        Some(_) if mutates => None,
        Some(agent) => read_scope(board, agent, &mut request.body).await,
        None => None,
    };
    // A keyed write can replay a stored result: it is watched from before
    // its ledger read, and counts as unchecked only once it ran first.
    let keyed_unchecked =
        request.meta.idempotency_key.is_some() && first_run_unchecked(&request.body);
    let global = is_unscoped_global(&request.body) && !keyed_unchecked;
    let mut membership = None;
    let mut reload = None;
    let (result, mut last) = loop {
        let generation = store.redaction_generation().finished;
        let actor = identity.actor();
        if replayed.is_none() {
            membership = match watch_hosted(board, &actor, global, scope.as_ref()).await {
                Ok(watch) => watch,
                Err(error) => return (Err(error), None),
            };
        }
        let check = |kind, noted, fallback| {
            LastCheck::hosted_or(hosted, membership.as_ref(), kind, noted, fallback)
        };
        if let Some(gate) = egress {
            gate.before_dispatch_held().await;
        }
        let surface = Some(surface);
        let session = client_session.map(str::to_owned);
        // The scope notes the generation at the request's own commits.
        let dispatch = Box::pin(board_store::write_scope::collect(
            board_store::commit_note::scope(async {
                match &replayed {
                    Some((first, row)) => {
                        board
                            .replay_stored_session(
                                request.clone(),
                                &actor,
                                surface,
                                session,
                                first,
                                *row,
                            )
                            .await
                    }
                    None => {
                        board
                            .dispatch_from_session(request.clone(), &actor, surface, session)
                            .await
                    }
                }
            }),
        ));
        let ((result, note), seen) = if let Some(by) = reload {
            let Ok(reply) = tokio::time::timeout_at(by, dispatch).await else {
                let last = check(ReplyKind::KeyedReplay, None, LastCheck::Credential);
                break (Err(board_daemon::board::stored_result_gone()), Some(last));
            };
            reply
        } else {
            dispatch.await
        };
        if let Some(gate) = egress {
            gate.dispatched_held().await;
        }
        let reread = needs_credential_recheck(mutates, &result);
        // A first-run mutation's reply is checked against the generation at
        // its own commit; with none noted, against the one noted before the
        // dispatch (fail closed). ARCHITECTURE §5 "First-run mutation replies".
        // Hosted, a reply with board data is also checked against its watch,
        // and an error of a scoped call too.
        let (expected, method) = (note.expected().unwrap_or(generation), request.body.name());
        let committed = |kind| {
            let mut last = check(
                kind,
                Some(expected),
                LastCheck::Committed { expected, method },
            );
            // The write's own commit alone does not end its watch.
            if let LastCheck::Hosted { own, .. } = &mut last {
                *own = note.seq();
            }
            last
        };
        // A first-run reply or error with no removable text: the
        // credential and a hosted watch decide, not the generation.
        let released = |kind| {
            let mut last = check(kind, None, LastCheck::Credential);
            if let LastCheck::Hosted { own, .. } = &mut last {
                *own = note.seq();
            }
            last
        };
        let mut last = match &result {
            Ok(_) if shutdown => Some(check(ReplyKind::Global, None, LastCheck::Credential)),
            Ok(_) if probe => Some(check(
                ReplyKind::DeliveryProbe,
                None,
                LastCheck::DeliveryProbe,
            )),
            Ok(_) if reread && mutates => Some(check(
                ReplyKind::KeyedReplay,
                Some(generation),
                LastCheck::Replay(generation),
            )),
            Ok(_) if reread && global => {
                Some(check(ReplyKind::Global, None, LastCheck::Reply(generation)))
            }
            Ok(_) if reread => Some(check(
                ReplyKind::Read,
                Some(generation),
                LastCheck::Reply(generation),
            )),
            Ok(reply)
                if mutates
                    && (matches!(
                        request.body,
                        RequestBody::Favorite(_) | RequestBody::Unfavorite(_)
                    ) || placeholder_attachment_delete(&request.body, reply)) =>
            {
                Some(released(ReplyKind::FirstRunData(method)))
            }
            Ok(_) if mutates && !first_run_unchecked(&request.body) => {
                let kind = if matches!(request.body, RequestBody::ReadMessages(_)) {
                    ReplyKind::FirstRunReadMessages
                } else {
                    ReplyKind::FirstRunData(method)
                };
                Some(committed(kind))
            }
            Ok(_) if mutates => {
                hosted.then(|| check(ReplyKind::FirstRunNoData, None, LastCheck::Credential))
            }
            // A committed write whose answer it cannot establish answers
            // `read_first`, with no data. Hosted, the release keeps that
            // answer; in the default mode the error has no last check.
            Err(error) if mutates && read_first(error) => {
                hosted.then(|| released(ReplyKind::FirstRunError))
            }
            // A first-run `read_messages` marked its messages read before its
            // scoping read failed: the reply keeps `reread_ids`.
            Err(error) if hosted && rereads_ids(&request.body, error) => {
                Some(committed(ReplyKind::FirstRunReadMessages))
            }
            Err(error) if hosted && (membership.is_some() || error.outcome_is_unknown()) => {
                // The fixed board error has no stored text. Its watches remain active.
                let board_not_found = error.code == board_protocol::ErrorCode::NotFound
                    && error.message == "board not found"
                    && error.details.is_none()
                    && !error.retryable;
                Some(check(
                    ReplyKind::scoped_error(error),
                    (!board_not_found).then_some(generation),
                    LastCheck::Credential,
                ))
            }
            _ => None,
        };
        // A reply with no removable text (a placeholder answer or a
        // read-first error) watches the grants only, never items: a delete
        // of its item is what made it.
        let data_free = match &result {
            Ok(reply) => mutates && placeholder_attachment_delete(&request.body, reply),
            Err(error) => mutates && read_first(error),
        };
        let scoped = write
            && last.as_mut().is_some_and(|check| {
                if data_free {
                    check.watch_write(&[WriteDependency::AllGrants], false);
                    return false;
                }
                scope_write(check, &request.body, result.as_ref().ok(), &seen)
            });
        if reread && let Some(auth) = &identity.0 {
            if let Some(gate) = egress {
                gate.reply_held().await;
            }
            if !hosted && let Err(error) = board.still_valid(auth).await {
                return (
                    Err(if probe {
                        probe_check_error(error)
                    } else {
                        error
                    }),
                    None,
                );
            }
        }
        // A read that a delete or purge followed runs again, and a hosted
        // read whose watch ended too, with a new watch; a keyed replay reads
        // its stored result again, which the delete rewrote, and the
        // mutation never runs again. The guard runs the last check after its
        // own awaits. ARCHITECTURE §5 "Buffered copies".
        let watch_ended = !mutates && membership.as_ref().is_some_and(|watch| !watch.is_open());
        if !reread || !rerun || (store.redaction_generation().started == generation && !watch_ended)
        {
            break (result, last);
        }
        if hosted && mutates {
            let by = *reload.get_or_insert_with(release_deadline);
            if unredacted_since(store.as_ref(), generation, by, scoped)
                .await
                .is_some()
                || tokio::time::Instant::now() >= by
            {
                break (result, last);
            }
        }
        if mutates
            && replayed.is_none()
            && let Ok(first) = result
        {
            replayed = Some((first, note.row()));
        }
        runs += 1;
        if runs == RPC_REDACTION_RUNS {
            let error = if mutates {
                board_daemon::board::stored_result_gone()
            } else {
                ApiError::unavailable(
                    "a delete committed while the reply was prepared; send the request again",
                    true,
                )
            };
            break (Err(error), reload.and(last));
        }
        let settled = board_daemon::hub::settled_generation(store.as_ref());
        if let Some(by) = reload {
            if tokio::time::timeout_at(by, settled).await.is_err() {
                break (Err(board_daemon::board::stored_result_gone()), last);
            }
        } else {
            settled.await;
        }
    };
    if let Some(LastCheck::Hosted { deadline, .. }) = &mut last {
        *deadline = reload;
    }
    (result, last)
}

/// Attachment uploads return HTTP 200 with the standard RPC result envelope.
async fn upload_attachment(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(authentication) = identity.0 else {
        return api_error(ApiError::unauthorized(
            "an agent token is required to upload attachments",
        ));
    };
    let session = client_session(&headers);
    if let Err(error) =
        board_daemon::board::reject_human_session(authentication.agent.kind, session.as_deref())
    {
        return api_error(error);
    }
    let Some(attachments) = state.board.attachments() else {
        return api_error(ApiError::unsupported(
            "attachment storage is not configured",
        ));
    };
    let request = match upload_request(&headers) {
        Ok(request) => request,
        Err(error) => return api_error(error),
    };
    if let Err(error) = request.validate_name() {
        return attachment_upload_error(error);
    }
    let actor = authentication.actor();
    let stream = body.into_data_stream().map_err(io::Error::other);
    let mut reader = StreamReader::new(stream);
    let store = state.board.store();
    let generation = store.redaction_generation().finished;
    let scope = state
        .board
        .hosted_read_member(&actor)
        .map(|agent| VisibilityScope::hosted(agent, vec![], ItemVisibility::WriteReply));
    let membership = match watch_hosted(&state.board, &actor, false, scope.as_ref()).await {
        Ok(membership) => membership,
        Err(error) => return api_error(error),
    };
    let hosted = membership.is_some();
    let check = |kind, noted, fallback| {
        LastCheck::hosted_or(hosted, membership.as_ref(), kind, noted, fallback)
    };
    if let Some(gate) = &state.egress {
        gate.before_dispatch_held().await;
    }
    // The watch reserves the item that the upload's own resolution names,
    // before the body transfer.
    let reserve = |id| {
        if let Some(parent) = &membership {
            parent.dependency(WriteDependency::Item(id));
        }
    };
    let (uploaded, note) = Box::pin(board_store::commit_note::scope(
        attachments.upload_with_session(
            request,
            &actor,
            Some(client_surface(&headers)),
            session.clone(),
            &mut reader,
            reserve,
        ),
    ))
    .await;
    if let Some(gate) = &state.egress {
        gate.dispatched_held().await;
    }
    match uploaded {
        Ok(uploaded) => {
            let mut last = if uploaded.replayed {
                if let Some(gate) = &state.egress {
                    gate.reply_held().await;
                }
                if !hosted && let Err(error) = state.board.still_valid(&authentication).await {
                    return api_error(error);
                }
                let replay = LastCheck::Replay(generation);
                check(ReplyKind::KeyedReplay, Some(generation), replay)
            } else {
                // A first-run upload is a first-run mutation.
                authentication.check_session_mismatch("attachment.add", session.as_deref());
                let expected = note.expected().unwrap_or(generation);
                let method = "upload_attachment";
                let committed = LastCheck::Committed { expected, method };
                check(ReplyKind::FirstRunData(method), Some(expected), committed)
            };
            last.watch_write(
                &[
                    WriteDependency::AllGrants,
                    WriteDependency::Item(uploaded.attachment.item_id),
                ],
                true,
            );
            let mut response = match serde_json::to_value(uploaded) {
                Ok(value) => (StatusCode::OK, Json(RpcResponse::Ok(value))).into_response(),
                Err(_) => return api_error(ApiError::internal("response encoding failed")),
            };
            response.extensions_mut().insert(last);
            response
        }
        Err(error) => {
            let error = state.board.membership_error(&actor, error);
            let scoped = error.details.is_some();
            let kind = ReplyKind::scoped_error(&error);
            let mismatch = error.details.as_ref().and_then(|d| {
                (d["reason"] == "board_mismatch").then(|| d["board"].as_str()?.parse().ok())?
            });
            let mut response = attachment_upload_error(error);
            if scoped {
                let mut last = check(kind, Some(generation), LastCheck::global());
                let deps = mismatch.map_or_else(
                    || vec![WriteDependency::AllGrants, WriteDependency::AllItems],
                    |b| vec![WriteDependency::Grant(b)],
                );
                last.watch_write(&deps, false);
                response.extensions_mut().insert(last);
            }
            response
        }
    }
}

async fn download_attachment(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
    id: Result<AxumPath<String>, PathRejection>,
) -> Response {
    let id = id
        .ok()
        .and_then(|AxumPath(id)| id.parse::<AttachmentId>().ok());
    let Some(id) = id else {
        return api_error(ApiError::malformed_request(Some("id")));
    };
    let agent = identity.0.as_ref().map(|auth| auth.agent.id);
    let Some(permit) = state
        .rpc_limits
        .download_permit(agent, state.board.shutdown_receiver())
        .await
    else {
        let error = ApiError::unavailable("attachment download capacity is unavailable", true);
        return api_error(error);
    };
    let actor = identity.actor();
    let store = state.board.store();
    let opening = match state.board.hosted_read_member(&actor) {
        Some(agent) => {
            let by = release_deadline();
            let opening = async {
                let grants = VisibilityScope::grants(agent, &[]);
                let all = store
                    .watch_visibility(grants)
                    .await
                    .map_err(map_store_error)?;
                let attachment = state.board.read_attachment(id, &actor).await?.value;
                let scope = VisibilityScope::attachment(agent, &attachment);
                if let Some(gate) = &state.egress {
                    gate.before_dispatch_held().await;
                }
                let grant = store
                    .watch_visibility(scope)
                    .await
                    .map_err(map_store_error)?;
                if all.revoked().await {
                    return Err(download_grant_busy());
                }
                Ok((attachment.board_id, grant))
            };
            match tokio::time::timeout_at(by, opening).await {
                Ok(Ok(grant)) if tokio::time::Instant::now() < by => Some(grant),
                Ok(Err(error)) => return with_release_deadline(api_error(error), by),
                _ => return with_release_deadline(api_error(download_grant_busy()), by),
            }
        }
        None => None,
    };
    let hosted = opening.is_some();
    let watched = opening.as_ref().map(|(board, _)| *board);
    let mut runs = 0;
    let (attachment, object, generation) = loop {
        let generation = store.redaction_generation().finished;
        let (attachment, object) = match state.board.download_attachment(id, &actor).await {
            Ok(download) => download,
            Err(error) => return api_error(error),
        };
        if let Some(gate) = &state.egress {
            gate.reply_held().await;
        }
        if !hosted
            && let Some(authentication) = &identity.0
            && let Err(error) = state.board.still_valid(authentication).await
        {
            return api_error(error);
        }
        // A hosted download whose attachment moved off the watched board
        // is asked again.
        if watched.is_some_and(|board| board != attachment.board_id) {
            return api_error(download_grant_busy());
        }
        if hosted || store.redaction_generation().started == generation {
            break (attachment, object, generation);
        }
        runs += 1;
        if runs == RPC_REDACTION_RUNS {
            return api_error(ApiError::unavailable(
                "a delete committed while the download started; request it again",
                true,
            ));
        }
        board_daemon::hub::settled_generation(store.as_ref()).await;
    };

    let disposition = format!(
        "attachment; filename*=UTF-8''{}",
        encode_rfc5987_filename(attachment.name.download_name().as_str())
    );
    let membership = opening.map(|(_, opening)| {
        Arc::new(DownloadGrant {
            initial: attachment.clone(),
            opening,
            watch: OnceLock::new(),
        })
    });
    let chunks = {
        let store = Arc::clone(store);
        let gate = state.egress.clone();
        let authentication = identity.0.filter(|_| hosted).map(Arc::new);
        let membership = membership.clone();
        ReaderStream::new(object.reader).scan(permit, move |_, chunk| {
            let store = Arc::clone(&store);
            let gate = gate.clone();
            let authentication = authentication.clone();
            let membership = membership.clone();
            async move {
                if let Some((authentication, grant)) = authentication.zip(membership) {
                    if let Some(gate) = &gate {
                        gate.at_body_read().await;
                    }
                    let watches = grant.watches()?;
                    let deadline = release_deadline();
                    let watches: Vec<_> = watches.iter().map(AsRef::as_ref).collect();
                    let release = verify_before_release(
                        store.as_ref(),
                        (&watches, None),
                        None,
                        Some(authentication.credential.as_ref()),
                        false,
                        || mcp::credential_answers(&authentication),
                        deadline,
                    );
                    let ReleaseDecision::Allow(_handoff) = release.await else {
                        return None;
                    };
                    return Some(chunk.map(hyper::body::Frame::data));
                }
                (store.redaction_generation().started == generation)
                    .then(|| chunk.map(hyper::body::Frame::data))
            }
        })
    };
    let mut response = Body::new(http_body_util::StreamBody::new(chunks)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        match HeaderValue::from_str(attachment.content_type.as_str()) {
            Ok(value) => value,
            Err(_) => return api_error(ApiError::internal("stored content type was invalid")),
        },
    );
    headers.insert(
        header::CONTENT_LENGTH,
        match HeaderValue::from_str(&attachment.size.to_string()) {
            Ok(value) => value,
            Err(_) => return api_error(ApiError::internal("stored content length was invalid")),
        },
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        match HeaderValue::from_str(&disposition) {
            Ok(value) => value,
            Err(_) => return api_error(ApiError::internal("attachment name was invalid")),
        },
    );
    response.extensions_mut().insert(LastCheck::Download {
        generation,
        attachment: id,
        membership,
    });
    response
}

#[derive(Debug)]
struct DownloadGrant {
    initial: board_core::Attachment,
    opening: Arc<board_store::ReadWatch>,
    watch: OnceLock<Arc<board_store::ReadWatch>>,
}

impl DownloadGrant {
    fn watches(&self) -> Option<[Arc<board_store::ReadWatch>; 2]> {
        let watch = self.watch.get()?;
        Some([Arc::clone(&self.opening), Arc::clone(watch)])
    }
}

/// Registers the watch of a hosted download's grant, at most
/// [`RPC_REDACTION_RUNS`] times and within `deadline`.
async fn check_download_grant(
    state: &HttpState,
    auth: &Authenticated,
    grant: &DownloadGrant,
    deadline: tokio::time::Instant,
) -> Result<(), ApiError> {
    let mut attachment = grant.initial.clone();
    let store = state.board.store();
    for _ in 0..RPC_REDACTION_RUNS {
        let flag = store
            .watch_visibility(VisibilityScope::attachment(auth.agent.id, &attachment))
            .await
            .map_err(map_store_error)?;
        let live = state
            .board
            .read_attachment(attachment.id, &auth.actor())
            .await;
        if let Some(gate) = &state.egress {
            gate.row_held().await;
        }
        let revoked = tokio::time::timeout_at(deadline, flag.revoked()).await;
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        if revoked != Ok(false) {
            continue;
        }
        let live = live?.value;
        if live.board_id == attachment.board_id {
            return grant
                .watch
                .set(flag)
                .map_err(|_| ApiError::internal("download already checked"));
        }
        attachment = live;
    }
    Err(download_grant_busy())
}

fn download_grant_busy() -> ApiError {
    ApiError::unavailable("attachment access changed; request it again", true)
}

fn upload_request(headers: &HeaderMap) -> Result<board_daemon::UploadRequest, ApiError> {
    let item = required_header(headers, HEADER_X_BOARD_ITEM)?
        .parse::<ItemRef>()
        .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_ITEM)))?;
    let comment = optional_header(headers, HEADER_X_BOARD_COMMENT)?
        .map(|value| {
            value
                .parse::<CommentId>()
                .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_COMMENT)))
        })
        .transpose()?;
    let name = percent_decode_utf8(required_header(headers, HEADER_X_BOARD_ATTACHMENT_NAME)?)
        .ok_or_else(|| ApiError::malformed_request(Some(HEADER_X_BOARD_ATTACHMENT_NAME)))?;
    let content_type = optional_header(headers, "Content-Type")?.map(str::to_owned);
    let content_length = optional_header(headers, header::CONTENT_LENGTH.as_str())?
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| ApiError::malformed_request(Some(header::CONTENT_LENGTH.as_str())))
        })
        .transpose()?;
    let idempotency_key = optional_header(headers, HEADER_X_BOARD_IDEMPOTENCY_KEY)?
        .map(|value| {
            IdempotencyKey::parse(value)
                .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_IDEMPOTENCY_KEY)))
        })
        .transpose()?;
    let if_owner = optional_header(headers, HEADER_X_BOARD_IF_OWNER)?
        .map(|value| {
            if value == "none" {
                Ok(None)
            } else {
                value
                    .parse::<AgentLookup>()
                    .map(Some)
                    .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_IF_OWNER)))
            }
        })
        .transpose()?;
    let if_board = optional_header(headers, HEADER_X_BOARD_IF_BOARD)?
        .map(|value| {
            value
                .parse::<BoardId>()
                .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_IF_BOARD)))
        })
        .transpose()?;
    Ok(board_daemon::UploadRequest {
        item,
        comment,
        name,
        content_type,
        content_length,
        idempotency_key,
        if_owner,
        if_board,
    })
}

fn required_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ApiError> {
    optional_header(headers, name)?.ok_or_else(|| ApiError::malformed_request(Some(name)))
}

fn optional_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ApiError> {
    let values = headers.get_all(name).iter().collect::<Vec<_>>();
    if values.len() > 1 {
        return Err(ApiError::malformed_request(Some(name)));
    }
    values
        .first()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| ApiError::malformed_request(Some(name)))
        })
        .transpose()
}

fn percent_decode_utf8(encoded: &str) -> Option<String> {
    let input = encoded.as_bytes();
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' {
            let high = hex_nibble(*input.get(index + 1)?)?;
            let low = hex_nibble(*input.get(index + 2)?)?;
            output.push(high << 4 | low);
            index += 3;
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_rfc5987_filename(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn attachment_upload_error(error: ApiError) -> Response {
    let too_large = error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some("too_large");
    if too_large {
        error_reply(StatusCode::PAYLOAD_TOO_LARGE, error)
    } else {
        api_error(error)
    }
}

/// Whether an authenticated call's answer must re-check its credential first.
///
/// A read or an idempotent replay that raced a rotation or a disable must not
/// answer under the revoked credential. An executed write needs no second
/// check: it verified the credential inside its own transaction, which is its
/// linearization point (and a self-rotation's answer carries the new token).
/// An error answer reveals nothing, so it needs none either.
#[doc(hidden)]
pub fn needs_credential_recheck(
    mutates: bool,
    result: &Result<serde_json::Value, ApiError>,
) -> bool {
    match result {
        Err(_) => false,
        Ok(_) if !mutates => true,
        Ok(value) => value.get("replayed") == Some(&serde_json::Value::Bool(true)),
    }
}

fn decode_request(body: &[u8]) -> Result<Request, ApiError> {
    let mut value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| ApiError::malformed_request(None))?;
    // Presence is response-only: a client echoing an agent ref must not change
    // the request's fingerprint or reach the store.
    board_core::strip_agent_presence(&mut value);
    if let Some(method) = value.get("method").and_then(serde_json::Value::as_str)
        && !board_protocol::rpc::METHOD_NAMES.contains(&method)
    {
        // The reply never repeats the method name.
        return Err(ApiError::unsupported("unsupported method"));
    }
    // Schema 2 rotates the timeline and renames its prefix. A saved cursor
    // from the reset timeline needs a fresh snapshot, even with a v2 client.
    if value.get("method").and_then(serde_json::Value::as_str) == Some("events_after")
        && value
            .pointer("/params/after")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| s.starts_with("brd_"))
    {
        return Err(ApiError::snapshot_required(
            "cursor predates the identity reset",
        ));
    }
    serde_json::from_value(value).map_err(|_| ApiError::malformed_request(None))
}

fn request_has_on_behalf_of(body: &[u8]) -> Result<bool, ApiError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| ApiError::malformed_request(None))?;
    Ok(value
        .get("meta")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|meta| meta.contains_key("on_behalf_of")))
}

/// Checks for invalid percent escapes or invalid UTF-8 in the query.
fn query_has_invalid_encoding(uri: &http::Uri) -> bool {
    uri.query()
        .is_some_and(|query| query.contains('%') && percent_decode_utf8(query).is_none())
}

fn event_query(uri: &http::Uri) -> Result<Vec<(String, String)>, ApiError> {
    if query_has_invalid_encoding(uri) {
        return Err(ApiError::malformed_request(None));
    }
    Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map(|params| params.0)
        .map_err(|_| ApiError::malformed_request(None))
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum EventSelector {
    Board(BoardRef),
    Item(ItemRef),
    Malformed(&'static str),
}

fn event_selectors(
    params: &[(String, String)],
) -> Result<(Vec<EventSelector>, Option<ItemRef>), ApiError> {
    use EventSelector::{Board, Item, Malformed};
    let mut counts = [0; 2];
    let mut seen = std::collections::HashSet::new();
    let mut selectors = Vec::new();
    let mut last_item = None;
    for (key, value) in params {
        let (index, selector) = match key.as_str() {
            "board" => (0, value.parse().map_or(Malformed("board"), Board)),
            "item" => (1, value.parse().map_or(Malformed("item"), Item)),
            _ => continue,
        };
        counts[index] += 1;
        if counts[index] > MAX_UNIFIED_BOARDS {
            return Err(ApiError::invalid_request(format!(
                "at most {MAX_UNIFIED_BOARDS} {key} selectors are allowed"
            )));
        }
        if let Item(item) = &selector {
            last_item = Some(item.clone());
        }
        if seen.insert(selector.clone()) {
            selectors.push(selector);
        }
    }
    Ok((selectors, last_item))
}

async fn events(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    uri: http::Uri,
) -> Response {
    let Some(authentication) = identity.0 else {
        return api_error(ApiError::unauthorized("an agent token is required"));
    };
    let actor = authentication.actor();
    let hosted = state.board.hosted_read_member(&actor).is_some();
    let params = match event_query(&uri) {
        Ok(params) => params,
        Err(error) => return api_error(error),
    };
    let (selectors, last_item) = match event_selectors(&params) {
        Ok(selectors) => selectors,
        Err(error) => return api_error(error),
    };
    if hosted && selectors.contains(&EventSelector::Malformed("board")) {
        return api_error(ApiError::malformed_request(Some("board")));
    }
    let hosted_slot = match state.hosted_sse(&authentication) {
        Ok(slot) => slot,
        Err(error) => return api_error(error),
    };
    let presence_opt_in = !hosted
        && params
            .iter()
            .any(|(key, value)| key == "presence" && value == "1");
    let after = headers
        .get("last-event-id")
        .map(|v| v.to_str().unwrap_or_default())
        .or_else(|| {
            params
                .iter()
                .find(|(k, _)| k == "after")
                .map(|(_, v)| v.as_str())
        });
    let resume = match after.map(str::parse::<Cursor>).transpose() {
        Ok(cursor) => cursor,
        // Syntactically invalid cursors need the same reset as stale cursors.
        Err(_) => Some(Cursor::start(board_core::StoreId::new())),
    };
    // Sample the live-only boundary before returning HTTP headers. Passing it
    // as a resume cursor lets the hub replay anything committed before its
    // feed subscription, including writes while this handler is resolving refs.
    let resume = match resume {
        Some(cursor) => Some(cursor),
        None => match state.board.store().head().await {
            Ok(cursor) => Some(cursor),
            Err(error) => return api_error(map_store_error(error)),
        },
    };
    let filter = async {
        let mut filter = if hosted {
            let refs: Vec<_> = selectors
                .iter()
                .filter_map(|selector| match selector {
                    EventSelector::Board(board) => Some(board.clone()),
                    _ => None,
                })
                .collect();
            state.board.event_filter_refs(&refs, &actor).await?
        } else {
            board_store::EventFilter::default()
        };
        let store = state.board.store();
        for selector in selectors {
            match selector {
                EventSelector::Board(BoardRef::Id(id)) if !hosted => filter.boards.push(id),
                EventSelector::Board(board) if !hosted => filter
                    .boards
                    .push(store.resolve_board(&board).await.map_err(map_store_error)?),
                EventSelector::Board(_) => {}
                EventSelector::Item(reference) => {
                    let id = match reference {
                        ItemRef::Id(id) => id,
                        _ => state.board.resolve_event_item(&reference, &actor).await?,
                    };
                    if last_item.as_ref() == Some(&reference) {
                        filter.item = Some(id);
                    }
                }
                EventSelector::Malformed(field) => {
                    return Err(ApiError::malformed_request(Some(field)));
                }
            }
        }
        if !hosted {
            filter.boards.sort_unstable();
            filter.boards.dedup();
        }
        Ok(filter)
    }
    .await;
    let filter = match filter {
        Ok(filter) => filter,
        Err(error) => return api_error(error),
    };
    let hosted_stream = hosted_slot.map(|slot| slot.for_boards(filter.boards.clone()));
    let revoked = stream_revocation(&authentication, hosted);
    let stream_revoked = revoked.clone();
    let subscription = state.board.hub().subscribe_tagged(filter, resume);
    let (presence_guard, presence_receiver) = state
        .board
        .presence_stream(&authentication.agent, board_core::Timestamp::now());
    let mut presence_receiver = presence_opt_in.then_some(presence_receiver);
    let store_id = state.board.store().store_id();
    let shutdown = state.board.shutdown_receiver();
    let (sender, receiver) = tokio::sync::mpsc::channel::<EgressChunk>(256);
    let gate = state.egress.clone();
    tokio::spawn(async move {
        let _presence_guard = presence_guard;
        tokio::pin!(subscription);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        loop {
            let (chunk, generation, access, end) = tokio::select! {
                () = revoked.clone() => break,
                () = sender.closed() => break,
                () = wait_shutdown(shutdown.clone()) => break,
                _ = heartbeat.tick() => (sse::HEARTBEAT.to_owned(), None, None, false),
                presence = async {
                    match presence_receiver.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                }, if presence_opt_in => match presence {
                    Ok(frame) => (sse::format_presence(&frame), None, None, false),
                    Err(error) => match presence_error_chunk(&error) {
                        Some(chunk) => (chunk, None, None, false),
                        None => break,
                    },
                },
                item = subscription.next() => match item {
                    Some((generation, HubItem::Event(event))) => {
                        let (envelope, access) = if hosted {
                            let boards = event.board_scope();
                            if boards.is_empty() { continue; }
                            let envelope = EventEnvelope::from_hosted_event(store_id, &event);
                            let reconcile = event.board.filter(|_| !event.body.is_dependency_recount());
                            (envelope, Some(HostedEvent { boards, reconcile }))
                        } else {
                            (EventEnvelope::from_event(store_id, &event), None)
                        };
                        (sse::format_event(&envelope), Some(generation), access, false)
                    },
                    Some((_, HubItem::Reset(cursor))) => (sse::format_reset("snapshot_required", &cursor), None, None, true),
                    None => break,
                },
            };
            let chunk = EgressChunk {
                generation,
                access,
                end,
                bytes: Bytes::from(chunk),
            };
            let queued = gate.as_ref().map(|_| chunk.bytes.clone());
            tokio::select! {
                () = revoked.clone() => break,
                result = sender.send(chunk) => if result.is_err() { break; },
                () = wait_shutdown(shutdown.clone()) => break,
            }
            if let (Some(gate), Some(bytes)) = (&gate, queued) {
                gate.queued(bytes);
            }
            if end {
                break;
            }
        }
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CONNECTION, "keep-alive"),
        ],
        Body::from_stream(
            egress(
                receiver,
                Arc::clone(state.board.store()),
                state.egress.clone(),
                hosted_stream,
                authentication.agent.expires_at,
            )
            .take_until(wait_shutdown(state.board.shutdown_receiver()))
            .take_until(stream_revoked),
        ),
    )
        .into_response()
}

async fn inbox_events(
    State(state): State<Arc<HttpState>>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    uri: http::Uri,
) -> Response {
    let Some(auth) = identity.0 else {
        return api_error(ApiError::unauthorized("an agent token is required"));
    };
    let params = match event_query(&uri) {
        Ok(params) => params,
        Err(error) => return api_error(error),
    };
    let hosted = state.board.hosted_read_member(&auth.actor()).is_some();
    let presence_opt_in = !hosted
        && params
            .iter()
            .any(|(key, value)| key == "presence" && value == "1");
    let after = headers
        .get("last-event-id")
        .map(|v| v.to_str().unwrap_or_default())
        .or_else(|| {
            params
                .iter()
                .find(|(k, _)| k == "after")
                .map(|(_, v)| v.as_str())
        });
    let resume = match after.map(str::parse::<Cursor>).transpose() {
        Ok(c) => c,
        Err(_) => Some(Cursor::start(board_core::StoreId::new())),
    };
    let resume = match resume {
        Some(cursor) => Some(cursor),
        None => match state.board.store().inbox_head(auth.agent.id).await {
            Ok(cursor) => Some(cursor),
            Err(error) => return api_error(map_store_error(error)),
        },
    };
    let hosted_slot = match state.hosted_sse(&auth) {
        Ok(slot) => slot,
        Err(error) => return api_error(error),
    };
    // The watch comes before every scoping read of the stream. A hosted
    // inbox stream without a watch does not start.
    let (hosted_stream, visibility) = match hosted_slot {
        Some(slot) => {
            let by = release_deadline();
            let actor = auth.actor();
            let watch = watch_hosted(&state.board, &actor, false, None);
            match tokio::time::timeout_at(by, watch).await {
                Ok(Ok(Some(watch))) if tokio::time::Instant::now() < by => {
                    (Some(slot.for_inbox(Arc::clone(&watch))), Some(watch))
                }
                Ok(Err(error)) => return api_error(stream_start_error(error)),
                Ok(Ok(None)) => {
                    let error = ApiError::unavailable("the stream could not start", true);
                    return api_error(error);
                }
                _ => return api_error(ApiError::unavailable("the read ran out of time", true)),
            }
        }
        None => (None, None),
    };
    let subscription = state.board.inbox_stream_tagged(auth.agent.id, resume);
    let (presence_guard, presence_receiver) = state
        .board
        .presence_stream(&auth.agent, board_core::Timestamp::now());
    let mut presence_receiver = presence_opt_in.then_some(presence_receiver);
    let store_id = state.board.store().store_id();
    // A credential change whose outcome is unknown (its post-commit read
    // failed, or it panicked before its signal) ends the stream, as a
    // revocation does: `board mcp`'s revocation watch follows it (#174 r4,
    // R4-D02).
    let credential = Arc::clone(&auth.credential);
    let unknowns = auth.unknowns;
    let revoked = stream_revocation(&auth, hosted);
    let stream_revoked = revoked.clone();
    let shutdown = state.board.shutdown_receiver();
    let (sender, receiver) = tokio::sync::mpsc::channel::<EgressChunk>(256);
    let gate = state.egress.clone();
    let board = Arc::clone(&state.board);
    let actor = auth.actor();
    // A hosted stream scopes a page of events in one read; a local stream
    // sends each event on its own.
    let page = if hosted_stream.is_some() {
        INBOX_SCOPE_PAGE
    } else {
        1
    };
    tokio::spawn(async move {
        let _presence_guard = presence_guard;
        tokio::pin!(subscription);
        // The result of a read of the subscription that no page has used.
        let mut held = None;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        'stream: loop {
            let chunks: Vec<(String, Option<u64>, bool)> = tokio::select! {
                ()=revoked.clone()=>break,
                ()=sender.closed()=>break,
                ()=wait_shutdown(shutdown.clone())=>break,
                // A hosted stream ends when its access ends.
                ()=async {
                    match &visibility {
                        Some(watch) => watch.ended().await,
                        None => std::future::pending().await,
                    }
                }=>break,
                _=heartbeat.tick()=>vec![(sse::HEARTBEAT.to_owned(),None,false)],
                presence = async {
                    match presence_receiver.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                }, if presence_opt_in => match presence {
                    Ok(frame) => vec![(sse::format_presence(&frame), None, false)],
                    Err(error) => match presence_error_chunk(&error) {
                        Some(chunk) => vec![(chunk, None, false)],
                        None => break,
                    },
                },
                item=async {
                    match held.take() {
                        Some(item) => item,
                        None => subscription.next().await,
                    }
                }=>match item {
                    Some((generation, board_daemon::InboxHubItem::Event(event)))=>{
                        let events = ready_inbox_events(&mut subscription, &mut held, page, generation, event);
                        let by = release_deadline();
                        let scoping = async {
                            if let Some(gate) = &gate {
                                gate.at_inbox_scope().await;
                            }
                            board.scope_inbox_events(&actor, events).await
                        };
                        // The scoping read ends with the stream, and with the
                        // release deadline; the client resumes from its last id.
                        let scoped = tokio::select! {
                            biased;
                            ()=revoked.clone()=>break,
                            ()=sender.closed()=>break,
                            ()=wait_shutdown(shutdown.clone())=>break,
                            ()=async {
                                match &visibility {
                                    Some(watch) => watch.ended().await,
                                    None => std::future::pending().await,
                                }
                            }=>break,
                            scoped=tokio::time::timeout_at(by,scoping)=>match scoped {
                                Ok(Ok(events)) if tokio::time::Instant::now() < by =>events,
                                _=>break,
                            },
                        };
                        scoped.iter().map(|event|{
                            let envelope=board_protocol::InboxEventEnvelope::from_event(store_id,event);
                            (sse::format_inbox_event(&envelope),Some(generation),false)
                        }).collect()
                    }
                    Some((_, board_daemon::InboxHubItem::Reset(cursor)))=>vec![(sse::format_reset("snapshot_required",&cursor),None,true)],
                    None=>break,
                }
            };
            for (chunk, generation, end) in chunks {
                let chunk = EgressChunk {
                    generation,
                    access: None,
                    end,
                    bytes: Bytes::from(chunk),
                };
                let queued = gate.as_ref().map(|_| chunk.bytes.clone());
                tokio::select! {
                    ()=revoked.clone()=>break 'stream,
                    ()=wait_shutdown(shutdown.clone())=>break 'stream,
                    result=sender.send(chunk)=>if result.is_err(){break 'stream;},
                }
                if let (Some(gate), Some(bytes)) = (&gate, queued) {
                    gate.queued(bytes);
                }
                if end {
                    break 'stream;
                }
            }
        }
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CONNECTION, "keep-alive"),
        ],
        Body::from_stream(
            egress(
                receiver,
                Arc::clone(state.board.store()),
                state.egress.clone(),
                hosted_stream,
                auth.agent.expires_at,
            )
            .take_until(wait_shutdown(state.board.shutdown_receiver()))
            .take_until(stream_revoked)
            .take_until(async move { credential.unknown_past(unknowns).await }),
        ),
    )
        .into_response()
}

/// The most inbox events that one scoping read covers.
const INBOX_SCOPE_PAGE: usize = 100;

/// One read of the inbox subscription: an item, or `None` at its end.
type InboxPolled = Option<(u64, board_daemon::InboxHubItem)>;

/// `first` and the events of its generation that the subscription has ready
/// after it, up to `page` events in all. The first item that is not such an
/// event, and the end of the subscription, is kept in `held` for the next
/// turn.
fn ready_inbox_events(
    subscription: &mut (impl futures::Stream<Item = (u64, board_daemon::InboxHubItem)> + Unpin),
    held: &mut Option<InboxPolled>,
    page: usize,
    generation: u64,
    first: Arc<board_core::InboxEvent>,
) -> Vec<Arc<board_core::InboxEvent>> {
    let mut events = vec![first];
    while events.len() < page {
        match subscription.next().now_or_never() {
            Some(Some((tag, board_daemon::InboxHubItem::Event(event)))) if tag == generation => {
                events.push(event);
            }
            Some(item) => {
                *held = Some(item);
                break;
            }
            None => break,
        }
    }
    events
}

/// One SSE chunk in a stream's egress queue. `generation` is the redaction
/// generation that the hub checked when it handed the payload off; `None`
/// marks a chunk that holds no stored text (a heartbeat, presence, a reset).
struct EgressChunk {
    generation: Option<u64>,
    access: Option<HostedEvent>,
    end: bool,
    bytes: Bytes,
}

struct HostedEvent {
    boards: Vec<BoardId>,
    /// The visible board of a partial-scope event, which resets the stream.
    reconcile: Option<BoardId>,
}

/// A hosted stream's permit, before its kind is known.
struct HostedSlot {
    auth: Authenticated,
    permit: HostedStreamPermit,
}

/// What the egress check of a hosted stream reads. Each stream kind has
/// one variant, and no variant falls back to another kind's check.
enum HostedScope {
    /// A board stream: the boards it selected, and each event's boards.
    Boards(Vec<BoardId>),
    /// An inbox stream: the agent's grants and item moves, watched for
    /// the whole stream.
    Inbox(Arc<board_store::ReadWatch>),
}

struct HostedSse {
    auth: Authenticated,
    scope: HostedScope,
    _permit: HostedStreamPermit,
}

impl HostedSlot {
    fn for_boards(self, selected: Vec<BoardId>) -> HostedSse {
        self.with_scope(HostedScope::Boards(selected))
    }

    fn for_inbox(self, watch: Arc<board_store::ReadWatch>) -> HostedSse {
        self.with_scope(HostedScope::Inbox(watch))
    }

    fn with_scope(self, scope: HostedScope) -> HostedSse {
        HostedSse {
            auth: self.auth,
            scope,
            _permit: self.permit,
        }
    }
}

const MAX_HOSTED_SSE_STREAMS_PER_AGENT: usize = 16;
type HostedStreams = Arc<std::sync::Mutex<std::collections::HashMap<AgentId, usize>>>;

struct HostedStreamPermit(HostedStreams, AgentId);

impl Drop for HostedStreamPermit {
    fn drop(&mut self) {
        let mut counts = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let std::collections::hash_map::Entry::Occupied(mut entry) = counts.entry(self.1) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

impl HttpState {
    fn hosted_sse(&self, auth: &Authenticated) -> Result<Option<HostedSlot>, ApiError> {
        let Some(agent) = self.board.hosted_read_member(&auth.actor()) else {
            return Ok(None);
        };
        let mut counts = self
            .hosted_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = counts.entry(agent).or_default();
        if *count >= MAX_HOSTED_SSE_STREAMS_PER_AGENT {
            return Err(ApiError::rate_limited("too many hosted event streams"));
        }
        *count += 1;
        Ok(Some(HostedSlot {
            auth: auth.clone(),
            permit: HostedStreamPermit(Arc::clone(&self.hosted_streams), agent),
        }))
    }
}

async fn hosted_egress(
    store: &dyn board_store::Store,
    hosted: &HostedSse,
    chunk: EgressChunk,
    gate: Option<&test_support::Hold>,
) -> Result<Option<EgressChunk>, ()> {
    let auth = &hosted.auth;
    let deadline = release_deadline();
    let (chunk, watch) = match &hosted.scope {
        HostedScope::Inbox(watch) => {
            if let Some(gate) = gate {
                gate.row_held().await;
            }
            (chunk, Some(Arc::clone(watch)))
        }
        HostedScope::Boards(selected) => {
            let read = board_chunk(store, auth, selected, chunk, gate);
            let checked = tokio::time::timeout_at(deadline, read)
                .await
                .map_err(|_| ())??;
            if tokio::time::Instant::now() >= deadline {
                return Err(());
            }
            let Some(checked) = checked else {
                return Ok(None);
            };
            checked
        }
    };
    let release = verify_before_release(
        store,
        (watch.as_deref().as_slice(), None),
        chunk.generation,
        Some(auth.credential.as_ref()),
        false,
        || mcp::credential_answers(auth),
        deadline,
    )
    .await;
    let ReleaseDecision::Allow(_handoff) = release else {
        return Err(());
    };
    if chunk.end && matches!(hosted.scope, HostedScope::Inbox(_)) {
        note_hosted_inbox_reset();
    }
    Ok(Some(chunk))
}

async fn board_chunk(
    store: &dyn board_store::Store,
    auth: &Authenticated,
    selected: &[BoardId],
    chunk: EgressChunk,
    gate: Option<&test_support::Hold>,
) -> Result<Option<(EgressChunk, Option<Arc<board_store::ReadWatch>>)>, ()> {
    let boards = chunk
        .access
        .as_ref()
        .map_or(&[][..], |event| event.boards.as_slice());
    let mut required = Vec::new();
    if !chunk.end {
        required.extend_from_slice(boards);
        required.extend_from_slice(selected);
    }
    if required.is_empty() {
        return Ok(Some((chunk, None)));
    }
    let watch = store
        .watch_visibility(VisibilityScope::grants(auth.agent.id, &required))
        .await
        .map_err(|_| ())?;
    let granted = store
        .board_memberships(auth.agent.id, &required)
        .await
        .map_err(|_| ())?;
    if let Some(gate) = gate {
        gate.row_held().await;
    }
    if selected.iter().all(|board| granted.contains(board)) {
        if boards.iter().all(|board| granted.contains(board)) {
            return Ok(Some((chunk, Some(watch))));
        }
        if !chunk
            .access
            .as_ref()
            .and_then(|event| event.reconcile)
            .is_some_and(|board| granted.contains(&board))
        {
            return Ok(None);
        }
    }
    // The reset names a head read after the grant check, never the cursor of the withheld event.
    let cursor = store.head().await.map_err(|_| ())?;
    let reset = EgressChunk {
        generation: None,
        access: None,
        end: true,
        bytes: Bytes::from(sse::format_reset("snapshot_required", &cursor)),
    };
    Ok(Some((reset, Some(watch))))
}

/// The body of an SSE response: the chunks of the egress queue, in order,
/// until a chunk's payload may be stale. A slow client lets up to
/// 256 chunks wait in the queue. The producer keeps up to 100 more: the
/// formatted chunks of one page of a hosted inbox stream (one chunk on any
/// other stream). It also keeps one hub item in the held slot, the item
/// that ended the page. All of them are in boardd's memory. When a
/// comment delete or purge began after the hub checked a queued payload,
/// the stream keeps the chunk only after a confirmed rollback within the
/// decision budget. Otherwise the stream ends and drops the queue.
/// The client resumes with `Last-Event-ID`, and the
/// hub replays the redacted payloads. Bytes already in hyper's write buffer
/// or the socket are in flight (ARCHITECTURE §5 "Buffered copies").
fn egress(
    receiver: tokio::sync::mpsc::Receiver<EgressChunk>,
    store: Arc<dyn board_store::Store>,
    gate: Option<test_support::Hold>,
    hosted: Option<HostedSse>,
    expires_at: Option<board_core::Timestamp>,
) -> impl futures::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    let hosted = hosted.map(Arc::new);
    futures::stream::unfold(Some(receiver), move |receiver| {
        let gate = gate.clone();
        let store = Arc::clone(&store);
        let hosted = hosted.clone();
        async move {
            let mut receiver = receiver?;
            while let Some(chunk) = receiver.recv().await {
                if let Some(gate) = &gate {
                    gate.wait_open().await;
                }
                let chunk = if let Some(hosted) = &hosted {
                    match hosted_egress(store.as_ref(), hosted, chunk, gate.as_ref()).await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => continue,
                        Err(()) => return None,
                    }
                } else {
                    if mcp::expired(expires_at) {
                        return None;
                    }
                    if let Some(before) = chunk.generation
                        && store.redaction_generation().started != before
                        && unredacted_since(store.as_ref(), before, release_deadline(), false)
                            .await
                            .is_none()
                    {
                        return None;
                    }
                    if mcp::expired(expires_at) {
                        return None;
                    }
                    chunk
                };
                return Some((Ok(chunk.bytes), (!chunk.end).then_some(receiver)));
            }
            None
        }
    })
}

#[doc(hidden)]
pub fn presence_error_chunk(error: &tokio::sync::broadcast::error::RecvError) -> Option<String> {
    match error {
        tokio::sync::broadcast::error::RecvError::Lagged(_) => Some(sse::format_presence_resync()),
        tokio::sync::broadcast::error::RecvError::Closed => None,
    }
}

async fn fallback(method: http::Method, uri: http::Uri, headers: HeaderMap) -> Response {
    if uri.path().starts_with("/api/") {
        api_error(ApiError::not_found("API route not found"))
    } else {
        assets::response(&method, uri.path(), &headers)
    }
}

/// Crate internals for this crate's integration tests (`tests/http.rs`
/// holds its unit tests, so the library links no test binary of its own;
/// docs/agents/rust.md "Test binaries"). Not API. Built only with the
/// `test-support` feature, which only this crate's dev-dependency enables.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    pub use super::mcp::recheck as mcp_wait_recheck;
    pub use super::mcp::{
        Observed as McpTaskWatch, ObservedStatus as McpStatus, SnapshotStep as McpSnapshotStep,
        Step as McpStep, snapshot_step as mcp_snapshot_step,
    };
    pub use super::{needs_credential_recheck, presence_error_chunk};

    pub fn stream_revocation(
        auth: &board_daemon::Authenticated,
        hosted: bool,
    ) -> impl Future<Output = ()> + Clone + use<> {
        super::stream_revocation(auth, hosted)
    }

    /// The reply to a stream that could not start ([`super::stream_start_error`]).
    #[must_use]
    pub fn stream_start_error(error: board_protocol::ApiError) -> board_protocol::ApiError {
        super::stream_start_error(error)
    }

    pub fn reply_holds_decision(lock: &board_daemon::CredentialLock) -> bool {
        let Some(guard) = lock.try_decide() else {
            return false;
        };
        let decision = super::ReleaseDecision::Allow(Some(guard));
        let answer = super::hosted_answer(decision, super::ReplyKind::Read);
        answer.is_ok() && lock.try_decide().is_none()
    }

    /// Whether the write watch of `reply`, the reply to `request`, names its
    /// own items and grants (`true`) and not every grant and item.
    #[must_use]
    pub fn write_watch_is_scoped(request: &serde_json::Value, reply: &serde_json::Value) -> bool {
        let Ok(request) = serde_json::from_value::<board_protocol::Request>(request.clone()) else {
            return false;
        };
        let seen = board_store::write_scope::References::default();
        super::scope_write(
            &mut super::LastCheck::Credential,
            &request.body,
            Some(reply),
            &seen,
        )
    }

    /// Whether a wait's restart clears the item-delete flag of the checks
    /// before it.
    #[must_use]
    pub fn mcp_restart_clears_item_deletes() -> bool {
        super::mcp::restart_clears_item_deletes()
    }

    /// Whether the hand-off of a matched inbox message clears the
    /// item-delete flag of the reads before it.
    #[must_use]
    pub fn mcp_hand_off_clears_item_deletes() -> bool {
        super::mcp::hand_off_clears_item_deletes()
    }

    pub fn route_paths() -> Vec<(&'static str, bool)> {
        let sse = [super::PATH_EVENTS, super::PATH_INBOX_EVENTS];
        let routes = super::routes().map(|(path, _)| (path, sse.contains(&path)));
        routes.to_vec()
    }

    pub async fn release_answer(
        store: &dyn board_store::Store,
        noted: u64,
        replay: bool,
        credential: impl Fn() -> (Option<super::ApiError>, Option<super::ApiError>),
    ) -> Result<(), super::ApiError> {
        let by = super::release_deadline();
        let noted = Some(noted);
        let decision =
            super::verify_before_release(store, (&[], None), noted, None, false, credential, by);
        let kind = if replay {
            super::ReplyKind::KeyedReplay
        } else {
            super::ReplyKind::Read
        };
        super::hosted_answer(decision.await, kind).map(drop)
    }

    /// The release decision of a reply that watches `watch`, which ended,
    /// with the credential lock `lock` and the deadline `within` from now.
    pub async fn release_with_lock(
        store: &dyn board_store::Store,
        watch: &board_store::ReadWatch,
        lock: &board_daemon::CredentialLock,
        within: std::time::Duration,
        replay: bool,
        credential: impl Fn() -> (Option<super::ApiError>, Option<super::ApiError>),
    ) -> Result<(), super::ApiError> {
        let by = tokio::time::Instant::now() + within;
        let watches = [watch];
        let decision = super::verify_before_release(
            store,
            (&watches, None),
            None,
            Some(lock),
            false,
            credential,
            by,
        );
        let kind = if replay {
            super::ReplyKind::KeyedReplay
        } else {
            super::ReplyKind::Read
        };
        super::hosted_answer(decision.await, kind).map(drop)
    }

    /// The task wait's backoff after a stopped read, with `deadline` as the
    /// wait's deadline.
    #[must_use]
    pub fn task_wait_backoff(deadline: tokio::time::Instant) -> std::time::Duration {
        super::mcp::task_wait_backoff(deadline)
    }

    /// The task wait's longest backoff after a stopped read.
    pub const TASK_WAIT_BACKOFF: std::time::Duration = super::mcp::TASK_WAIT_BACKOFF;

    /// The outcome of an unread-count read that returned `count` after
    /// `elapsed`, with `left` of the request's budget: the count, or `None`
    /// when it takes the timeout path.
    #[must_use]
    pub fn unread_count_in_time(
        count: u64,
        elapsed: std::time::Duration,
        left: std::time::Duration,
    ) -> Option<u64> {
        super::unread_outcome(&Ok(Ok(count)), elapsed, left).ok()
    }

    /// Whether the unread summary log may write a line at `now_ns`, the
    /// last one at `last_ns` (`u64::MAX`: none yet).
    #[must_use]
    pub fn unread_log_due(last_ns: u64, now_ns: u64) -> bool {
        super::unread_log_due(last_ns, now_ns)
    }

    /// [`crate::serve`] with its own `/mcp` body deadline, so a test checks
    /// the deadline, the caps and the shutdown without racing real time.
    pub async fn serve_with_mcp_body_timeout(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        body_timeout: std::time::Duration,
    ) -> std::io::Result<()> {
        let tuning = McpTuning {
            body_timeout,
            ..McpTuning::default()
        };
        super::serve_with(
            board,
            listeners,
            shutdown,
            tuning,
            None,
            super::deadline::WRITE_STALL_DEADLINE,
        )
        .await
    }

    pub use super::mcp::McpTuning;
    pub use super::mcp::{WakeOutcome as McpWakeOutcome, WakeRead as McpWakeRead};

    /// The `/mcp` `events/stream` egress gate, made as a request makes it
    /// (it notes the redaction generation when it is made), so a test can
    /// commit a delete between the start and the wrap (R3-D01).
    pub struct McpStreamGate(super::mcp::EgressGate);

    impl std::fmt::Debug for McpStreamGate {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("McpStreamGate").finish_non_exhaustive()
        }
    }

    impl McpStreamGate {
        /// A gate for `store`, with the revocation signal `revoked`.
        #[must_use]
        pub fn new(
            store: std::sync::Arc<dyn board_store::Store>,
            revoked: tokio::sync::watch::Receiver<bool>,
        ) -> Self {
            Self(super::mcp::EgressGate::new(
                revoked,
                None,
                std::sync::Arc::default(),
                0,
                super::mcp::McpTuning::default().credential_wait,
                store,
                None,
            ))
        }

        /// The response body as the gate lets it out.
        pub fn wrap(
            self,
            body: axum::body::Body,
            shutdown: tokio::sync::watch::Receiver<bool>,
        ) -> axum::body::Body {
            self.0.wrap(body, shutdown)
        }
    }

    /// A store error of an `/mcp` stream's wake read, as the client gets
    /// it (#174 gate, item 4).
    pub fn mcp_wake_error(error: board_store::StoreError) -> board_protocol::ApiError {
        super::mcp::wake_error(error)
    }

    /// `/mcp` stream frames dropped after a revocation, and streamed
    /// responses ended after a redaction (all servers of this process).
    pub fn mcp_egress_counts() -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            super::mcp::DROPPED_AFTER_REVOCATION.load(Ordering::Relaxed),
            super::mcp::ENDED_BY_REDACTION.load(Ordering::Relaxed),
        )
    }

    /// [`crate::serve`] with its own `/mcp` settings (deadlines and the
    /// daemon stream cap).
    pub async fn serve_with_mcp_tuning(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        tuning: McpTuning,
    ) -> std::io::Result<()> {
        super::serve_with(
            board,
            listeners,
            shutdown,
            tuning,
            None,
            super::deadline::WRITE_STALL_DEADLINE,
        )
        .await
    }

    /// [`crate::serve`] with its own `/mcp` settings and a hold on the
    /// egress queues.
    pub async fn serve_with_mcp_tuning_gated(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        tuning: McpTuning,
        gate: std::sync::Arc<EgressGate>,
    ) -> std::io::Result<()> {
        super::serve_with(
            board,
            listeners,
            shutdown,
            tuning,
            Some(gate),
            super::deadline::WRITE_STALL_DEADLINE,
        )
        .await
    }

    /// [`crate::serve`] with a hold on the SSE egress queues, so a test
    /// keeps a chunk queued across a write.
    pub async fn serve_with_egress_gate(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        gate: std::sync::Arc<EgressGate>,
    ) -> std::io::Result<()> {
        super::serve_with(
            board,
            listeners,
            shutdown,
            super::mcp::McpTuning::default(),
            Some(gate),
            super::deadline::WRITE_STALL_DEADLINE,
        )
        .await
    }

    /// [`crate::serve`] with its own connection write deadline, so a test
    /// checks a stalled reader without waiting the default 60 s.
    pub async fn serve_with_write_deadline(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        write_deadline: std::time::Duration,
    ) -> std::io::Result<()> {
        super::serve_with(
            board,
            listeners,
            shutdown,
            super::mcp::McpTuning::default(),
            None,
            write_deadline,
        )
        .await
    }

    pub use super::rate_limit::RpcLimits;

    /// A per-agent limiter with burst 2 and refill 1 per second: the
    /// third call within a second returns 429, and the third call after
    /// one second refills succeeds. Use with [`serve_with_rpc_limits`].
    pub fn tiny_rpc_limits() -> std::sync::Arc<super::rate_limit::RpcLimits> {
        std::sync::Arc::new(super::rate_limit::RpcLimits::new(
            super::rate_limit::RpcLimitsConfig {
                burst: 2,
                refill_per_sec: 1.0,
                max_agents: 100,
                max_response_bytes: board_core::limits::MAX_RPC_RESPONSE_BYTES,
            },
        ))
    }

    /// A limiter with a 1-byte reply cap and a large burst so only the
    /// size ceiling is exercised. Use with [`serve_with_rpc_limits`].
    pub fn small_reply_cap_limits() -> std::sync::Arc<super::rate_limit::RpcLimits> {
        std::sync::Arc::new(super::rate_limit::RpcLimits::new(
            super::rate_limit::RpcLimitsConfig {
                burst: 10_000,
                refill_per_sec: 10_000.0,
                max_agents: 100,
                max_response_bytes: 1,
            },
        ))
    }

    /// A limiter with `max_agents=1`, `burst=3`, and a negligible refill so
    /// only the agent-ceiling eviction policy is exercised in tests.
    /// Use with [`serve_with_rpc_limits`].
    pub fn one_agent_slot_limits() -> std::sync::Arc<super::rate_limit::RpcLimits> {
        std::sync::Arc::new(super::rate_limit::RpcLimits::new(
            super::rate_limit::RpcLimitsConfig {
                burst: 3,
                refill_per_sec: 0.001,
                max_agents: 1,
                max_response_bytes: board_core::limits::MAX_RPC_RESPONSE_BYTES,
            },
        ))
    }

    /// [`crate::serve`] with the given per-agent RPC admission limiter.
    pub async fn serve_with_rpc_limits(
        board: std::sync::Arc<board_daemon::Board>,
        listeners: crate::Listeners,
        shutdown: tokio::sync::watch::Receiver<bool>,
        rpc_limits: std::sync::Arc<super::rate_limit::RpcLimits>,
    ) -> std::io::Result<()> {
        let mcp = board.mcp_http().then(|| {
            std::sync::Arc::new(super::mcp::McpLimits::with_tuning(
                super::mcp::McpTuning::default(),
            ))
        });
        let hosted_streams = super::HostedStreams::default();
        let unix_router = super::router_with(
            std::sync::Arc::clone(&board),
            crate::Transport::Unix,
            mcp.clone(),
            std::sync::Arc::clone(&hosted_streams),
            std::sync::Arc::clone(&rpc_limits),
            None,
        );
        let tcp_router = super::router_with(
            board,
            crate::Transport::Tcp {
                address: listeners.address,
            },
            mcp,
            hosted_streams,
            rpc_limits,
            None,
        );
        let write_deadline = super::deadline::WRITE_STALL_DEADLINE;
        let unix_listener = super::deadline::DeadlineListener::new(listeners.unix, write_deadline);
        let tcp_listener = super::deadline::DeadlineListener::new(listeners.tcp, write_deadline);
        let unix = axum::serve(unix_listener, unix_router)
            .with_graceful_shutdown(super::wait_shutdown(shutdown.clone()));
        let tcp = axum::serve(tcp_listener, tcp_router)
            .with_graceful_shutdown(super::wait_shutdown(shutdown));
        tokio::try_join!(async move { unix.await }, async move { tcp.await })?;
        Ok(())
    }

    /// Connections closed so far because a write stalled past the deadline
    /// (all servers of this process).
    pub fn stalled_closes() -> u64 {
        super::deadline::STALLED_CLOSES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The `/mcp` limits of every server that this process started (weak:
    /// a finished server drops out).
    static MCP_LIMITS: std::sync::Mutex<Vec<std::sync::Weak<super::mcp::McpLimits>>> =
        std::sync::Mutex::new(Vec::new());

    /// Notes a server's `/mcp` limits for [`mcp_open_waits`].
    pub(crate) fn note_mcp_limits(limits: &std::sync::Arc<super::mcp::McpLimits>) {
        MCP_LIMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(std::sync::Arc::downgrade(limits));
    }

    /// The `/mcp` waits that `agent` has open now, over every server of this
    /// process (an agent id is unique to one test). A test waits on this
    /// state, not on a fixed number of probes.
    #[must_use]
    pub fn mcp_open_waits(agent: board_core::AgentId) -> usize {
        MCP_LIMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .map(|limits| limits.open_waits(agent))
            .sum()
    }

    /// Whether the server has a write pending now on its TCP connection to
    /// `peer` (the client's local address): the client does not read, and
    /// the socket is full (#174 re-check, item 3b).
    #[must_use]
    pub fn write_pending_to(peer: std::net::SocketAddr) -> bool {
        super::deadline::PENDING_PEERS
            .lock()
            .is_ok_and(|pending| pending.contains(&peer))
    }

    /// How the server keeps a test's hold.
    pub type Hold = std::sync::Arc<EgressGate>;

    pub fn gated_router(board: std::sync::Arc<board_daemon::Board>, gate: Hold) -> axum::Router {
        super::router_with(
            board,
            super::Transport::Unix,
            None,
            super::HostedStreams::default(),
            std::sync::Arc::new(super::rate_limit::RpcLimits::new(
                super::rate_limit::RpcLimitsConfig::default(),
            )),
            Some(gate),
        )
    }

    /// Holds every chunk of every SSE egress queue, and of every `/mcp`
    /// `events/stream` response, until [`Self::open`], and reports each
    /// chunk that the producer queued. Test only.
    /// [`Self::hold_next_reply`] also holds the next RPC reply or download
    /// at its credential check, an await after its result.
    #[derive(Debug)]
    pub struct EgressGate {
        queued: tokio::sync::mpsc::UnboundedSender<axum::body::Bytes>,
        open: tokio::sync::Semaphore,
        reply: std::sync::Mutex<Option<ReplyHold>>,
        guard: std::sync::Mutex<Option<ReplyHold>>,
        row: std::sync::Mutex<Option<ReplyHold>>,
        dispatched: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` frame at its credential decision.
        decision: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` wait result before its credential check.
        wait_check: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` cancellation before its effect.
        cancel: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` cancellation between its credential
        /// check and its effect.
        cancel_effect: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` cancellation whose first try of the
        /// decision lock found it held, before its bounded retry.
        cancel_retry: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next last check.
        credential_read: std::sync::Mutex<Option<ReplyHold>>,
        body_read: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted write before its dispatch.
        before_dispatch: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted inbox match before the watch of its
        /// message's item registers.
        item_watch: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted inbox match before the read that
        /// scopes its message.
        scope_read: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted inbox wait before its first watch
        /// registers.
        wait_watch: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted inbox wait before its stream read.
        stream_read: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted `/mcp` stream's scoping read, after its
        /// watch registration.
        stream_scope: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next registration of a hosted `/mcp` stream's
        /// watch, before the store registers it.
        stream_watch: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted inbox event stream's scoping read.
        inbox_scope: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next hosted `/mcp` stream's inbox head read, after
        /// its watch registration.
        inbox_head_read: std::sync::Mutex<Option<ReplyHold>>,
        /// When each reported chunk was queued, with the chunk.
        queued_log: std::sync::Mutex<Vec<(std::time::Instant, axum::body::Bytes)>>,
        /// A pause of the next `/mcp` credential check before its store read.
        store_check: std::sync::Mutex<Option<ReplyHold>>,
        /// Hears each `/mcp` stream frame that starts to wait at the
        /// credential lock: `true` for a frame that ends the stream.
        at_lock: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<bool>>>,
        /// Hears each `/mcp` stream frame that waits on a pending end.
        at_pending: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
        /// A pause of the next `/mcp` wake scan before its head read and its
        /// first read.
        wake_scan: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` wake scan before its grant watch and
        /// its grant snapshot.
        wake_grants: std::sync::Mutex<Option<ReplyHold>>,
        /// A pause of the next `/mcp` wake scan after its head read and
        /// before its first read.
        wake_after_head: std::sync::Mutex<Option<ReplyHold>>,
        /// Hears each read of each `/mcp` wake scan.
        wake_reads: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<McpWakeRead>>>,
        /// First-run replies that this server's request guard withheld.
        withheld: std::sync::atomic::AtomicU64,
        /// The next unread-count read in the request guard fails, once.
        unread_fault: std::sync::atomic::AtomicBool,
        check_fault: std::sync::atomic::AtomicBool,
    }

    /// Fires when a held step is reached; the step goes on when the test
    /// sends (or drops) the other end.
    type ReplyHold = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    impl EgressGate {
        /// A closed gate, and the receiver of the queued chunks.
        #[must_use]
        pub fn new() -> (
            std::sync::Arc<Self>,
            tokio::sync::mpsc::UnboundedReceiver<axum::body::Bytes>,
        ) {
            let (queued, receiver) = tokio::sync::mpsc::unbounded_channel();
            (
                std::sync::Arc::new(Self {
                    queued,
                    open: tokio::sync::Semaphore::new(0),
                    reply: std::sync::Mutex::new(None),
                    guard: std::sync::Mutex::new(None),
                    row: std::sync::Mutex::new(None),
                    dispatched: std::sync::Mutex::new(None),
                    decision: std::sync::Mutex::new(None),
                    wait_check: std::sync::Mutex::new(None),
                    cancel: std::sync::Mutex::new(None),
                    cancel_effect: std::sync::Mutex::new(None),
                    cancel_retry: std::sync::Mutex::new(None),
                    credential_read: std::sync::Mutex::new(None),
                    body_read: std::sync::Mutex::new(None),
                    before_dispatch: std::sync::Mutex::new(None),
                    item_watch: std::sync::Mutex::new(None),
                    scope_read: std::sync::Mutex::new(None),
                    wait_watch: std::sync::Mutex::new(None),
                    stream_read: std::sync::Mutex::new(None),
                    stream_scope: std::sync::Mutex::new(None),
                    stream_watch: std::sync::Mutex::new(None),
                    inbox_scope: std::sync::Mutex::new(None),
                    inbox_head_read: std::sync::Mutex::new(None),
                    queued_log: std::sync::Mutex::new(Vec::new()),
                    store_check: std::sync::Mutex::new(None),
                    at_lock: std::sync::Mutex::new(None),
                    at_pending: std::sync::Mutex::new(None),
                    wake_scan: std::sync::Mutex::new(None),
                    wake_reads: std::sync::Mutex::new(None),
                    wake_grants: std::sync::Mutex::new(None),
                    wake_after_head: std::sync::Mutex::new(None),
                    withheld: std::sync::atomic::AtomicU64::new(0),
                    unread_fault: std::sync::atomic::AtomicBool::new(false),
                    check_fault: std::sync::atomic::AtomicBool::new(false),
                }),
                receiver,
            )
        }

        /// Lets every held and later chunk leave its queue.
        pub fn open(&self) {
            self.open.close();
        }

        pub(crate) fn queued(&self, chunk: axum::body::Bytes) {
            self.queued_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((std::time::Instant::now(), chunk.clone()));
            let _ = self.queued.send(chunk);
        }

        /// When the producer queued the first reported chunk whose text
        /// holds `needle` (the instant that the producer queued it).
        #[must_use]
        pub fn queued_at(&self, needle: &str) -> Option<std::time::Instant> {
            self.queued_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|(_, chunk)| String::from_utf8_lossy(chunk).contains(needle))
                .map(|(at, _)| *at)
        }

        pub(crate) async fn wait_open(&self) {
            // The semaphore never has a permit: `acquire` ends only when
            // `open` closes it.
            let _ = self.open.acquire().await;
        }

        /// Pauses the next `/mcp` stream frame at its credential decision
        /// (#174 gate, E1). The first end fires when a frame reaches the
        /// decision; the frame goes on when the second end sends or drops.
        #[must_use]
        pub fn pause_next_decision(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.decision)
        }

        pub(crate) async fn at_decision(&self) {
            Self::held(&self.decision).await;
        }

        /// From now on, reports each `/mcp` stream frame that starts to wait
        /// at the credential lock, in order: `true` for a frame that ends
        /// the stream (`terminated` or the final JSON-RPC response).
        #[must_use]
        pub fn watch_lock(&self) -> tokio::sync::mpsc::UnboundedReceiver<bool> {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *self
                .at_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
            receiver
        }

        pub(crate) fn waits_at_lock(&self, ends: bool) {
            if let Some(sender) = self
                .at_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                let _ = sender.send(ends);
            }
        }

        /// Reports each `/mcp` stream frame that finds a pending grant
        /// end at its last check, in order. The report comes as the
        /// frame starts to wait for the outcome of that end.
        #[must_use]
        pub fn watch_pending_end(&self) -> tokio::sync::mpsc::UnboundedReceiver<()> {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *self
                .at_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
            receiver
        }

        pub(crate) fn waits_at_pending_end(&self) {
            if let Some(sender) = self
                .at_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                let _ = sender.send(());
            }
        }

        /// Pauses the next `/mcp` wake scan, once, inside the stream's log
        /// watch: after its grant snapshot and before its head read and its
        /// first read. The stream's own page reads never reach this pause.
        /// As [`Self::hold_next_reply`].
        #[must_use]
        pub fn pause_next_wake_scan(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.wake_scan)
        }

        pub(crate) async fn at_wake_scan(&self) {
            Self::held(&self.wake_scan).await;
        }

        /// Pauses the next `/mcp` wake scan, once, inside the stream's log
        /// watch: before its grant watch and its grant snapshot. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn pause_next_wake_grants(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.wake_grants)
        }

        pub(crate) async fn at_wake_grants(&self) {
            Self::held(&self.wake_grants).await;
        }

        /// Pauses the next `/mcp` wake scan, once, inside the stream's log
        /// watch: after its head read and before its first read. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn pause_next_wake_after_head(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.wake_after_head)
        }

        pub(crate) async fn at_wake_after_head(&self) {
            Self::held(&self.wake_after_head).await;
        }

        /// Reports each read of each `/mcp` wake scan after this call, in
        /// order. Only the stream's log watch reports a read: the stream's
        /// own page reads are not wake reads.
        #[must_use]
        pub fn watch_wake_reads(&self) -> tokio::sync::mpsc::UnboundedReceiver<McpWakeRead> {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *self
                .wake_reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
            receiver
        }

        pub(crate) fn wake_read(&self, read: McpWakeRead) {
            if let Some(sender) = self
                .wake_reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                let _ = sender.send(read);
            }
        }

        /// Holds the next RPC reply or download that reaches its credential
        /// check, once: the first receiver hears when one is held, and the
        /// sender lets it go.
        #[must_use]
        pub fn hold_next_reply(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.reply)
        }

        pub(crate) async fn reply_held(&self) {
            Self::held(&self.reply).await;
        }

        /// Holds the next authenticated response in the request guard,
        /// once, before the guard's own awaits (the unread count, a
        /// download's last check). As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_guard(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.guard)
        }

        pub(crate) async fn guard_held(&self) {
            Self::held(&self.guard).await;
        }

        /// Holds the next download in the request guard's last check, once,
        /// after its attachment-row read and before the response handoff.
        /// As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_row(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.row)
        }

        pub(crate) async fn row_held(&self) {
            Self::held(&self.row).await;
        }

        /// Holds the next `/mcp` wait that has its result, once, before the
        /// credential check of that result. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_wait_check(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.wait_check)
        }

        pub(crate) async fn at_wait_check(&self) {
            Self::held(&self.wait_check).await;
        }

        /// Holds the next accepted `/mcp` cancellation, once, before its
        /// last credential check and its effect. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_cancel(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.cancel)
        }

        pub(crate) async fn at_cancel(&self) {
            Self::held(&self.cancel).await;
        }

        /// Holds the next `/mcp` cancellation, once, after its credential
        /// check passed and before its effect. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_cancel_effect(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.cancel_effect)
        }

        pub(crate) async fn at_cancel_effect(&self) {
            Self::held(&self.cancel_effect).await;
        }

        /// Holds the next `/mcp` cancellation whose first try of the
        /// decision lock finds it held (by another decision of the agent),
        /// once, before its bounded retry starts. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_cancel_retry(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.cancel_retry)
        }

        pub(crate) async fn at_cancel_retry(&self) {
            Self::held(&self.cancel_retry).await;
        }

        /// Holds the next last check once, as [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_credential_read(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.credential_read)
        }

        pub(crate) async fn at_credential_read(&self) {
            Self::held(&self.credential_read).await;
        }

        /// Holds the next authenticated `/mcp` body read or hosted download chunk.
        #[must_use]
        pub fn hold_next_body_read(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.body_read)
        }

        pub(crate) async fn at_body_read(&self) {
            Self::held(&self.body_read).await;
        }

        /// Holds the next hosted write right before its dispatch, one time.
        /// As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_before_dispatch(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.before_dispatch)
        }

        pub(crate) async fn before_dispatch_held(&self) {
            Self::held(&self.before_dispatch).await;
        }

        /// Holds the next hosted `/mcp` inbox match, one time, before the watch
        /// of its message's item registers. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_item_watch(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.item_watch)
        }

        pub(crate) async fn at_item_watch(&self) {
            Self::held(&self.item_watch).await;
        }

        /// Holds the next hosted `/mcp` inbox match, one time, before the
        /// read that scopes its message. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_scope_read(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.scope_read)
        }

        pub(crate) async fn at_scope_read(&self) {
            Self::held(&self.scope_read).await;
        }

        /// Holds the next hosted `/mcp` inbox wait, one time, before its
        /// first watch registers. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_wait_watch(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.wait_watch)
        }

        pub(crate) async fn at_wait_watch(&self) {
            Self::held(&self.wait_watch).await;
        }

        /// Holds the next hosted `/mcp` inbox wait, one time, before its
        /// stream read. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_stream_read(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.stream_read)
        }

        pub(crate) async fn at_stream_read(&self) {
            Self::held(&self.stream_read).await;
        }

        /// Holds the next hosted `/mcp` stream's inbox scoping read, one
        /// time, after the stream's watch registration. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_stream_scope(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.stream_scope)
        }

        pub(crate) async fn at_stream_scope(&self) {
            Self::held(&self.stream_scope).await;
        }

        /// Pauses the next registration of a hosted `/mcp` stream's
        /// watch, one time, before the store registers it. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_stream_watch(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.stream_watch)
        }

        pub(crate) async fn at_stream_watch(&self) {
            Self::held(&self.stream_watch).await;
        }

        /// Holds the next hosted inbox event stream's scoping read, one time,
        /// inside the read that ends with the stream. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_inbox_scope(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.inbox_scope)
        }

        pub(crate) async fn at_inbox_scope(&self) {
            Self::held(&self.inbox_scope).await;
        }

        /// Holds the next hosted `/mcp` stream's inbox head read (the
        /// `list_inbox` read that starts a live stream), one time, before its
        /// dispatch and after the stream's watch registration. As
        /// [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_inbox_head_read(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.inbox_head_read)
        }

        pub(crate) async fn at_inbox_head_read(&self) {
            Self::held(&self.inbox_head_read).await;
        }

        /// Holds the next `/mcp` credential check of a read, a replay, a
        /// wait's result or a cancellation, once, before `Board::still_valid`.
        /// As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_store_check(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.store_check)
        }

        pub(crate) async fn at_store_check(&self) {
            Self::held(&self.store_check).await;
        }

        /// Holds the next RPC or upload right after its dispatch or upload
        /// returns, before its response is built, once: it stands for the
        /// daemon's awaits after a commit. As [`Self::hold_next_reply`].
        #[must_use]
        pub fn hold_next_dispatched(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            Self::arm(&self.dispatched)
        }

        pub(crate) async fn dispatched_held(&self) {
            Self::held(&self.dispatched).await;
        }

        pub(crate) fn first_run_withheld(&self) {
            self.withheld
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        /// Makes the next unread-count read in the request guard fail, once.
        pub fn fail_next_unread(&self) {
            self.unread_fault
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        pub(crate) fn unread_fails(&self) -> bool {
            self.unread_fault
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        }

        /// Takes the release check off the next reply in the request guard.
        pub fn drop_next_check(&self) {
            self.check_fault
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        pub(crate) fn drops_check(&self) -> bool {
            self.check_fault
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        }

        /// First-run replies that the request guard of this gate's server
        /// withheld (a count of this server only, not of the process).
        #[must_use]
        pub fn first_run_withheld_count(&self) -> u64 {
            self.withheld.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn arm(
            slot: &std::sync::Mutex<Option<ReplyHold>>,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (held, held_receiver) = tokio::sync::oneshot::channel();
            let (release, release_receiver) = tokio::sync::oneshot::channel();
            if let Ok(mut slot) = slot.lock() {
                *slot = Some((held, release_receiver));
            }
            (held_receiver, release)
        }

        async fn held(slot: &std::sync::Mutex<Option<ReplyHold>>) {
            let taken = slot.lock().ok().and_then(|mut slot| slot.take());
            if let Some((held, release)) = taken {
                let _ = held.send(());
                let _ = release.await;
            }
        }
    }
}

/// Without `test-support`, the egress hold has no value: no code can make
/// one, so `Option<Hold>` is always `None`, every `Some(gate)` branch is
/// dead, and a release `boardd` has no hold code (not even an `Arc` drop).
#[cfg(not(feature = "test-support"))]
mod test_support {
    pub(crate) type Hold = EgressGate;

    // `Clone`, not `Copy`: the code clones the test build's `Arc`.
    #[derive(Debug, Clone)]
    pub(crate) enum EgressGate {}

    impl EgressGate {
        pub(crate) fn queued(&self, _: axum::body::Bytes) {
            match *self {}
        }

        pub(crate) fn wait_open(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn reply_held(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn guard_held(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn row_held(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn dispatched_held(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn first_run_withheld(&self) {
            match *self {}
        }

        pub(crate) fn unread_fails(&self) -> bool {
            match *self {}
        }

        pub(crate) fn drops_check(&self) -> bool {
            match *self {}
        }

        pub(crate) fn at_decision(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_wait_check(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_cancel(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_cancel_effect(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_cancel_retry(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_credential_read(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_body_read(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_item_watch(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_wait_watch(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_scope_read(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_stream_read(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_stream_scope(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_stream_watch(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_inbox_head_read(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_inbox_scope(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn before_dispatch_held(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_store_check(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn waits_at_lock(&self, _: bool) {
            match *self {}
        }

        pub(crate) fn waits_at_pending_end(&self) {
            match *self {}
        }

        pub(crate) fn at_wake_scan(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn wake_read(&self, _: super::mcp::WakeRead) {
            match *self {}
        }

        pub(crate) fn at_wake_grants(&self) -> std::future::Ready<()> {
            match *self {}
        }

        pub(crate) fn at_wake_after_head(&self) -> std::future::Ready<()> {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CappedWriter;
    use std::io::Write as _;

    #[test]
    fn capped_writer_accepts_bytes_up_to_cap() {
        let mut w = CappedWriter::new(4);
        assert!(w.write_all(b"abcd").is_ok());
        assert_eq!(w.into_bytes(), b"abcd");
        assert!(!CappedWriter::new(4).exceeded);
    }

    #[test]
    fn capped_writer_stops_at_cap() {
        let mut w = CappedWriter::new(3);
        let result = w.write_all(b"abcd");
        assert!(result.is_err(), "write past cap must fail");
        assert!(w.exceeded, "exceeded flag must be set");
        assert!(w.buf.len() <= 3, "buffer must not exceed cap");
    }

    #[test]
    fn capped_writer_zero_cap_refuses_first_byte() {
        let mut w = CappedWriter::new(0);
        assert!(w.write(b"x").is_err());
        assert!(w.exceeded);
        assert_eq!(w.buf, b"");
    }
}
