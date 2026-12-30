//! Async Rust client for `boardd`.
//!
//! The client discovers a daemon through `$BOARD_HOME/run/daemon.json`, can
//! start one when requested, performs the protocol handshake, sends typed RPC
//! calls, and follows the resumable SSE event stream (ARCHITECTURE §4–5).

use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::task::{Context, Poll};
use std::time::Duration;

mod start;
pub use start::{check_daemon_start, prepare_daemon_start, scrubbed_env_names};

mod inbox;
pub use inbox::ClientInboxEvent;

mod wiki;
pub use wiki::WikiWriteTarget;

use board_core::{
    Attachment, AttachmentId, BoardId, BoardRef, CommentId, Cursor, EventBody, EventKind,
    IdempotencyKey, ItemId, ItemRef, limits::MAX_UNIFIED_BOARDS,
};
use board_protocol::sse::{PresenceFrame, SseMessage, SseParser};
use board_protocol::{
    ApiError, DaemonInfo, ErrorCode, Manifest, PROTOCOL_HEADER, PROTOCOL_VERSION, Response,
    Welcome,
    feature::{EVENTS_SSE, PRESENCE},
    rpc::{
        GetAttachmentMethod, GetAttachmentParams, GetBoardMethod, GetBoardParams, GetItemMethod,
        GetItemParams, Method, RequestBody, RequestMeta,
    },
};
use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt, stream};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{
    HeaderValue, Method as HttpMethod, Request as HttpRequest, Response as HttpResponse, StatusCode,
};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::io::{ReaderStream, StreamReader};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
/// An auto-started boardd that reports no new startup phase for this long
/// is stalled. A start takes about 0.1 s.
const STARTUP_STALL: Duration = Duration::from_secs(10);
/// The longest an auto-started boardd may take to become ready, while it is
/// alive and still reporting progress (or has reported none yet).
const STARTUP_LIMIT: Duration = Duration::from_secs(60);
/// The longest one readiness probe may take; a slow answer is retried.
const STARTUP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How many lines of the daemon log a failed start shows.
const STARTUP_LOG_TAIL_LINES: usize = 20;
/// How much of the end of the daemon log a failed start reads.
const STARTUP_LOG_END_BYTES: u64 = 16 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The most bytes of one reply that the client reads into memory: 128 MiB, four
/// times the largest page that the daemon's limits allow (an item-history page).
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 128 * 1024 * 1024;
/// The most bytes of a hello reply.
const MAX_HELLO_BYTES: u64 = 1024 * 1024;
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PID_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const EVENTS_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(50);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// Options used to connect to or start the per-home daemon.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Board data root containing the daemon's run directory.
    pub home: PathBuf,
    /// Start `boardd` when no ready daemon is found, unless a launchd marker blocks start.
    pub autostart: bool,
    /// Optional explicit path to the `boardd` executable.
    pub boardd_bin: Option<PathBuf>,
    /// Credential used to authenticate requests to the daemon.
    pub credential: Credential,
    /// Default idempotency key sent with mutating RPC calls.
    pub idempotency_key: Option<IdempotencyKey>,
    /// Event actor for local-administrator requests, when selected by the CLI.
    pub on_behalf_of: Option<board_core::AgentId>,
    /// Deadline covering connection, sending, and the full hello/RPC body.
    pub request_timeout: Duration,
    /// The most bytes of one reply that the client reads; a longer reply is a
    /// [`ClientError::Protocol`] error.
    pub max_response_bytes: u64,
    /// Shared observer of the latest authenticated response unread header.
    pub unread: UnreadCount,
    /// The client surface sent as `Board-Client`: the daemon records
    /// it on the events and comments this client writes. `None` sends nothing
    /// (the daemon reads that as `api`).
    pub surface: Option<board_core::Surface>,
    /// Optional caller session sent as `Board-Session`: the daemon records
    /// a valid non-token value on events and comments.
    pub client_session: Option<String>,
    /// True when the caller runs inside a fleet agent session (`FLEET_SESSION_ID`).
    pub in_session: bool,
    /// True when the caller selected an identity explicitly (`--as`, `BOARD_AGENT`, `BOARD_AGENT_TOKEN`).
    pub identity_selected: bool,
    /// Explicit `--admin` opt-in sent as `Board-Admin: 1`.
    pub explicit_admin: bool,
}

impl ConnectOptions {
    /// Selects a home with autostart enabled and a thirty-second request timeout.
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            autostart: true,
            boardd_bin: None,
            credential: Credential::LocalAdmin,
            idempotency_key: None,
            on_behalf_of: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            unread: UnreadCount::default(),
            surface: None,
            client_session: None,
            in_session: false,
            identity_selected: false,
            explicit_admin: false,
        }
    }
}

/// Tracks the latest `X-Board-Unread` header across client clones and requests.
///
/// The relaxed atomic publishes only an independent count, never other state.
#[derive(Debug, Clone)]
pub struct UnreadCount(Arc<AtomicU64>);

impl Default for UnreadCount {
    fn default() -> Self {
        Self(Arc::new(AtomicU64::new(u64::MAX)))
    }
}

impl UnreadCount {
    /// Returns the latest observed count, or `None` before a header is received.
    pub fn latest(&self) -> Option<u64> {
        let count = self.0.load(Ordering::Relaxed);
        (count != u64::MAX).then_some(count)
    }

    /// Keeps the count of a reply. A reply without a count (the daemon
    /// could not read it in time) makes the count unknown, so the client
    /// never names an old count (#221 review run 2, R2-D02). The count also
    /// goes to the [`with_reply_unread`] scope of the call that got the
    /// reply, if there is one.
    fn capture(&self, headers: &http::HeaderMap) {
        let count = headers
            .get("x-board-unread")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        self.0.store(count.unwrap_or(u64::MAX), Ordering::Relaxed);
        let _ = REPLY_UNREAD.try_with(|reply| {
            reply.set(match count {
                Some(count) => ReplyUnread::Count(count),
                None => ReplyUnread::Unknown,
            });
        });
    }
}

tokio::task_local! {
    /// The unread count of the latest reply inside one
    /// [`with_reply_unread`] scope.
    static REPLY_UNREAD: std::cell::Cell<ReplyUnread>;
}

/// The unread count of the replies one call got, from [`with_reply_unread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyUnread {
    /// The call got no reply.
    NoReply,
    /// The call's latest reply had no count (the daemon could not read it
    /// in time).
    Unknown,
    /// The count of the call's latest reply.
    Count(u64),
}

/// Runs `call` and returns its output with the unread count of the latest
/// reply that `call` got itself.
///
/// The [`UnreadCount`] of a connection is shared: a reply to a concurrent
/// call can change it between a reply and its read. This count comes only
/// from the replies of `call`, on its own task (#221 review run 3, R3-D02).
/// A reply to a task that `call` spawns is not counted.
pub async fn with_reply_unread<F: Future>(call: F) -> (F::Output, ReplyUnread) {
    REPLY_UNREAD
        .scope(std::cell::Cell::new(ReplyUnread::NoReply), async move {
            let output = call.await;
            (output, REPLY_UNREAD.with(std::cell::Cell::get))
        })
        .await
}

/// Credential used to access the local daemon.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// A registered agent's bearer token.
    Agent(String),
    /// Local administrator access through the Unix socket.
    LocalAdmin,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(_) => f.debug_tuple("Agent").field(&"<redacted>").finish(),
            Self::LocalAdmin => f.write_str("LocalAdmin"),
        }
    }
}

/// Failure returned by daemon discovery, transport, or protocol operations.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// A structured API error, including a local start refusal.
    #[error(transparent)]
    Api(ApiError),
    /// The supplied credential is missing, invalid, rotated, or disabled.
    #[error("unauthorized: a valid registered agent token is required")]
    Unauthorized,
    /// The credential is valid but cannot perform the requested operation.
    #[error(
        "forbidden: this operation requires local administrator access or an agent permission you do not have"
    )]
    Forbidden,
    /// No ready daemon was found and automatic start was disabled.
    #[error("boardd is not running")]
    NotRunning,
    /// Daemon executable resolution or startup failed.
    #[error("{0}")]
    Spawn(String),
    /// An operating-system I/O operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The connection failed before the request went out (a checked call's
    /// welcome did not arrive): the daemon did not get it, so a retry is safe.
    #[error("the request was not sent: {0}")]
    NotSent(io::Error),
    /// The connection failed after a checked call's request went out: the
    /// daemon may have applied it, so the outcome is unknown.
    #[error("{method}: the connection was lost after the request was sent: {source}")]
    ResponseLost {
        /// RPC method whose response did not arrive.
        method: &'static str,
        /// Whether the request is a read or has an idempotency key.
        retryable: bool,
        /// The transport failure.
        source: io::Error,
    },
    /// A daemon reply violated the wire protocol.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The connected daemon does not advertise the requested capability.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A request exceeded its configured deadline; a mutation may have an unknown outcome.
    #[error("{method} timed out after {timeout:?}; see {path}", path = .log.display())]
    Timeout {
        /// Hello or RPC method whose request did not finish.
        method: &'static str,
        /// Whether the request is a read or has an idempotency key.
        retryable: bool,
        /// Configured request deadline.
        timeout: Duration,
        /// Daemon log to inspect for the stalled request.
        log: PathBuf,
    },
}

impl ClientError {
    fn with_retryable(mut self, value: bool) -> Self {
        if let Self::Timeout { retryable, .. } | Self::ResponseLost { retryable, .. } = &mut self {
            *retryable = value;
        }
        self
    }
}

/// Metadata sent with a streaming attachment upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadAttachment {
    /// Task or project reference.
    pub item: ItemRef,
    /// Optional comment target.
    pub comment: Option<CommentId>,
    /// Display name; the daemon sanitizes it before storage.
    pub name: String,
    /// Optional declared MIME type.
    pub content_type: Option<String>,
    /// Optional request body length.
    pub content_length: Option<u64>,
    /// Optional retry key.
    pub idempotency_key: Option<IdempotencyKey>,
    /// Optional owner guard (`Some(None)` requires an unowned item).
    pub if_owner: Option<Option<String>>,
}

/// Result of a completed or replayed attachment upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentUploaded {
    /// Stored metadata.
    pub attachment: Attachment,
    /// Cursor of the commit or original upload.
    pub cursor: Cursor,
    /// Whether an earlier result was replayed.
    pub replayed: bool,
}

/// Streaming attachment download with its associated metadata.
pub struct AttachmentDownload {
    /// Metadata loaded through `get_attachment` before opening the content route.
    pub attachment: Attachment,
    /// Number of bytes expected from the content stream.
    pub content_length: u64,
    /// Streaming reader. It owns the response connection until it is dropped.
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
}

impl std::fmt::Debug for AttachmentDownload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttachmentDownload")
            .field("attachment", &self.attachment)
            .field("content_length", &self.content_length)
            .finish_non_exhaustive()
    }
}

/// The reads that wait for the daemon's query read connections and time
/// budget (the member list and the board-sharing check of the
/// agent reads). The client sends one of them again after a retryable
/// `query_busy` or `query_budget` answer ([`busy_retry_delay`]).
const BUSY_RETRY_METHODS: &[&str] = &["get_agent", "list_agents", "list_members"];
/// The waits before the automatic retries of a `query_busy` read, in ms,
/// before the jitter. The web UI's unified view uses the same waits.
const BUSY_RETRY_MS: [u64; 3] = [250, 1000, 2500];
/// The wait before the one automatic retry of a read that used all of its
/// time (`query_budget`), in ms, before the jitter.
const BUDGET_RETRY_MS: u64 = 1000;

/// The wait before automatic retry number `attempt` (0 for the first) of a
/// busy read, or `None` when the error goes to the caller. `query_busy` (the
/// read never ran) retries up to three times; `query_budget` (the read used
/// all of its time) one time. The jitter gives 50 % to 150 % of the base
/// wait, so callers that met the same busy daemon do not retry together.
fn busy_retry_delay(error: &ClientError, attempt: usize) -> Option<Duration> {
    let ClientError::Api(api) = error else {
        return None;
    };
    if api.code != ErrorCode::Unavailable || !api.retryable {
        return None;
    }
    let reason = api
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(serde_json::Value::as_str);
    let base = match reason {
        Some("query_busy") => *BUSY_RETRY_MS.get(attempt)?,
        Some("query_budget") if attempt == 0 => BUDGET_RETRY_MS,
        _ => return None,
    };
    Some(Duration::from_millis(jittered(base)))
}

/// `base` scaled to a random value from 50 % to 150 %. The randomness comes
/// from the standard library's per-instance hash keys: it spreads retries
/// and needs no secret quality.
fn jittered(base: u64) -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(base);
    let permille = 500 + hasher.finish() % 1001;
    base.saturating_mul(permille) / 1000
}

impl From<ApiError> for ClientError {
    fn from(error: ApiError) -> Self {
        match error.code {
            ErrorCode::Unauthorized => Self::Unauthorized,
            ErrorCode::Forbidden if error.details.is_none() => Self::Forbidden,
            _ => Self::Api(error),
        }
    }
}

/// One item emitted by [`Client::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// A committed event with its stable wire envelope.
    Event(board_protocol::EventEnvelope),
    /// An ephemeral presence transition, never part of durable event reconciliation.
    Presence(PresenceFrame),
    /// Refresh presence after a connection, reconnect, or lagged-feed hint.
    PresenceResync,
    /// The server asks the caller to take a fresh snapshot at this cursor.
    Reset {
        /// Cursor to use after the caller refreshes its snapshot.
        cursor: Cursor,
    },
}

/// Connected client for one `$BOARD_HOME` daemon.
#[derive(Debug, Clone)]
pub struct Client {
    options: ConnectOptions,
    daemon: DaemonInfo,
    welcome: Welcome,
}

struct OutgoingRequest<'a> {
    method: HttpMethod,
    path_and_query: &'a str,
    include_protocol: bool,
    content_type: Option<&'a str>,
    accept: Option<&'a str>,
    last_event_id: Option<Cursor>,
}

// A response owns its HTTP driver until its body is consumed or discarded.
// In particular, cancelling a timed-out request must also close its socket.
struct HttpConnection {
    sender: hyper::client::conn::http1::SendRequest<ClientBody>,
    task: tokio::task::JoinHandle<Result<(), hyper::Error>>,
}

impl Drop for HttpConnection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct HttpReply {
    response: HttpResponse<Incoming>,
    connection: HttpConnection,
}

struct SseBody {
    incoming: Incoming,
    _connection: HttpConnection,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ClientBody = UnsyncBoxBody<Bytes, BoxError>;

/// A download body that owns its connection and fails a read that makes no
/// progress for the request timeout: a stalled body ends with `TimedOut`
/// (closing the connection when the reader drops) instead of hanging the
/// caller. Every read that returns data or the end restarts the clock, so a
/// large download that keeps moving is never cut short.
struct ConnectedReader<R> {
    reader: R,
    idle: Duration,
    stall: Pin<Box<tokio::time::Sleep>>,
    _connection: HttpConnection,
}

impl<R> ConnectedReader<R> {
    fn new(reader: R, idle: Duration, connection: HttpConnection) -> Self {
        Self {
            reader,
            idle,
            stall: Box::pin(tokio::time::sleep(idle)),
            _connection: connection,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ConnectedReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.reader).poll_read(context, buffer) {
            Poll::Ready(result) => {
                let deadline = tokio::time::Instant::now() + this.idle;
                this.stall.as_mut().reset(deadline);
                Poll::Ready(result)
            }
            Poll::Pending => match this.stall.as_mut().poll(context) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the attachment download stalled for {} s",
                        this.idle.as_secs()
                    ),
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

struct StartedReader {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    started: Arc<AtomicBool>,
}

impl StartedReader {
    fn new(reader: impl AsyncRead + Send + 'static, started: Arc<AtomicBool>) -> Self {
        Self {
            reader: Box::pin(reader),
            started,
        }
    }
}

impl AsyncRead for StartedReader {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let filled_before = buffer.filled().len();
        let result = this.reader.as_mut().poll_read(context, buffer);
        if matches!(result, Poll::Ready(Ok(()))) && buffer.filled().len() > filled_before {
            this.started.store(true, Ordering::Release);
        }
        result
    }
}

impl Client {
    /// Connects to a ready daemon, or starts one when `options.autostart` is
    /// enabled and waits for its readiness by progress.
    ///
    /// Readiness requires a valid discovery record, a live recorded process,
    /// and a successful hello request over the advertised Unix socket. Probing
    /// an existing daemon uses [`ConnectOptions::request_timeout`]. After a
    /// spawn, the wait fails when the child exits, when it reports no new
    /// startup phase for 10 s, or after 60 s in all (`wait_until_ready`).
    pub async fn connect(options: ConnectOptions) -> Result<Self, ClientError> {
        match connect_existing(&options).await {
            Ok(Some((daemon, welcome))) => {
                return Ok(Self {
                    options,
                    daemon,
                    welcome,
                });
            }
            Ok(None) => {}
            Err(ClientError::Io(_)) if options.autostart => {}
            Err(ClientError::Io(_)) => return Err(ClientError::NotRunning),
            Err(error) => return Err(error),
        }

        if !options.autostart {
            return Err(ClientError::NotRunning);
        }

        if let Some((daemon, welcome)) = start::connect_managed(&options).await? {
            return Ok(Self {
                options,
                daemon,
                welcome,
            });
        }

        let (mut child, binary) = spawn_daemon(&options.home, options.boardd_bin.clone()).await?;
        wait_until_ready(options, &mut child, &binary, SpawnWait::AUTOSTART).await
    }

    /// Waits for a boardd that the caller spawned (`board daemon start
    /// --foreground`) to become ready, by its startup progress, as an
    /// auto-start does. On an error, the caller checks
    /// whether `child` exited (and how) with `try_wait`.
    pub async fn wait_for_spawned(
        options: ConnectOptions,
        child: &mut Child,
        binary: &Path,
        wait: SpawnWait,
    ) -> Result<Self, ClientError> {
        wait_until_ready(options, child, binary, wait).await
    }

    /// Returns the selected board home.
    pub fn home(&self) -> &Path {
        &self.options.home
    }

    /// Returns the daemon discovery record validated during connection.
    pub fn daemon_info(&self) -> &DaemonInfo {
        &self.daemon
    }

    /// Returns the daemon handshake and advertised manifest.
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Returns the credential used for the handshake.
    pub fn credential(&self) -> &Credential {
        &self.options.credential
    }

    /// Calls one manifest-supported typed protocol method.
    ///
    /// Methods absent from the daemon manifest fail locally with
    /// [`ClientError::Unsupported`]. A single [`ConnectOptions::request_timeout`]
    /// bounds connection, sending, and reading the full response body. A
    /// failure before the transport took the request (the socket connect, or
    /// a request that hyper gives back unwritten) is [`ClientError::NotSent`].
    /// After that, a lost connection is [`ClientError::ResponseLost`] and the
    /// deadline is [`ClientError::Timeout`]: the outcome is unknown, so use an
    /// idempotency key when retrying.
    pub async fn call<M: Method>(&self, params: M::Params) -> Result<M::Result, ClientError> {
        let body = self.encode_typed::<M>(&self.welcome.manifest, &params)?;
        self.rpc(M::NAME, body)
            .await
            .map_err(|error| self.typed_retry_error::<M>(error))
            .and_then(decode_result::<M>)
    }

    /// [`Client::call`], checked against the daemon that runs it, as
    /// [`Client::call_body_checked`] does: `check` and the checks of `call`
    /// read the welcome of the connection that then carries the request.
    pub async fn call_checked<M: Method>(
        &self,
        params: M::Params,
        check: impl FnOnce(&Manifest) -> Result<(), ClientError>,
    ) -> Result<M::Result, ClientError> {
        let value = self
            .rpc_checked(M::NAME, |manifest| {
                check(manifest)?;
                self.encode_typed::<M>(manifest, &params)
            })
            .await
            .map_err(|error| self.typed_retry_error::<M>(error))?;
        decode_result::<M>(value)
    }

    fn typed_retry_error<M: Method>(&self, error: ClientError) -> ClientError {
        if board_protocol::rpc::METHOD_NAMES.contains(&M::NAME) {
            return error;
        }
        error.with_retryable(!M::MUTATES || self.options.idempotency_key.is_some())
    }

    pub(crate) fn check_session_write(
        &self,
        method: &str,
        mutates: bool,
    ) -> Result<(), ClientError> {
        if !mutates || method == "backup" || !self.options.in_session {
            return Ok(());
        }
        let allow_admin = self.options.explicit_admin
            && matches!(
                method,
                "register_agent" | "update_agent" | "disable_agent" | "test_delivery"
            );
        let msg = if method == "answer_wait" {
            "only the wait recipient outside an agent session may answer a wait; ask your lead"
        } else if !self.options.identity_selected && !allow_admin {
            return Err(ClientError::Api(ApiError::unauthorized(
                "This is an agent session. Set BOARD_AGENT, or ask your lead to post.",
            )));
        } else if self
            .welcome
            .agent
            .as_ref()
            .is_some_and(|a| a.kind == board_core::AgentKind::Human)
        {
            "only a non-human agent or a human outside an agent session may write; ask your lead"
        } else if self.options.credential == Credential::LocalAdmin && !allow_admin {
            "only the local administrator outside an agent session may run this write; ask your lead"
        } else {
            return Ok(());
        };
        Err(ClientError::Api(ApiError::session_write_refused(msg)))
    }

    /// The request of [`Client::call`], after its manifest checks.
    fn encode_typed<M: Method>(
        &self,
        manifest: &Manifest,
        params: &M::Params,
    ) -> Result<Vec<u8>, ClientError> {
        self.check_session_write(M::NAME, M::MUTATES)?;
        if !manifest.has_method(M::NAME) {
            return Err(ClientError::Unsupported(format!(
                "daemon does not support method `{}`",
                M::NAME
            )));
        }

        let idempotency_key = if M::MUTATES {
            self.options.idempotency_key.as_ref()
        } else {
            None
        };
        if idempotency_key.is_some() && !manifest.has_feature("idempotency") {
            return Err(ClientError::Unsupported(
                "daemon does not support the `idempotency` feature".to_owned(),
            ));
        }
        if self.options.on_behalf_of.is_some()
            && !manifest.has_feature(board_protocol::feature::ADMIN_ON_BEHALF_OF)
        {
            return Err(ClientError::Unsupported(
                "daemon does not support the `admin.on_behalf_of` feature".to_owned(),
            ));
        }

        let meta = RequestMeta {
            idempotency_key: idempotency_key.cloned(),
            on_behalf_of: self.options.on_behalf_of,
        };
        serde_json::to_vec(&TypedRequest {
            method: M::NAME,
            params,
            meta: &meta,
        })
        .map_err(|error| ClientError::Protocol(format!("could not encode RPC request: {error}")))
    }

    /// Calls one method from an already-decoded request body, with a per-call
    /// idempotency key, and returns its `result` unchanged.
    ///
    /// This is the MCP adapter's path (ADR 0002): a tool's arguments decode
    /// into a [`RequestBody`] and its key is a tool argument, not a connection
    /// option. The manifest and feature checks of [`Client::call`] apply. A
    /// key is sent only with a mutating method; the connection's own
    /// `on_behalf_of` is never sent, since an MCP caller is always an agent.
    pub async fn call_body(
        &self,
        body: RequestBody,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<serde_json::Value, ClientError> {
        self.check_session_write(body.name(), body.mutates())?;
        let method = body.name();
        let encoded = encode_body(&self.welcome.manifest, body, idempotency_key)?;
        self.rpc(method, encoded).await
    }

    /// [`Client::call_body`], checked against the daemon that runs it.
    ///
    /// Each request opens a new socket connection, so the daemon that gets it
    /// can be a newer or an older one than the daemon that answered at
    /// connect time. This method reads the daemon's welcome and sends the
    /// request on one connection, and runs `check` and the manifest checks of
    /// `call_body` on that welcome's manifest. When a check fails, nothing is
    /// sent. A connection that fails before the request goes out gives
    /// [`ClientError::NotSent`], and one that fails after it
    /// [`ClientError::ResponseLost`]. It costs one more round trip than
    /// `call_body`, and it does not retry a busy read.
    pub async fn call_body_checked(
        &self,
        body: RequestBody,
        idempotency_key: Option<IdempotencyKey>,
        check: impl FnOnce(&Manifest) -> Result<(), ClientError>,
    ) -> Result<serde_json::Value, ClientError> {
        self.check_session_write(body.name(), body.mutates())?;
        self.rpc_checked(body.name(), |manifest| {
            check(manifest)?;
            encode_body(manifest, body, idempotency_key)
        })
        .await
    }

    /// Reads the daemon's welcome, then sends the request that `encode`
    /// builds from its manifest, on one connection. An `encode` error sends
    /// nothing. A transport failure or the deadline before the request goes
    /// out is [`ClientError::NotSent`]; after it, see [`Client::post_rpc`].
    async fn rpc_checked(
        &self,
        method: &'static str,
        encode: impl FnOnce(&Manifest) -> Result<Vec<u8>, ClientError>,
    ) -> Result<serde_json::Value, ClientError> {
        let deadline = Instant::now() + self.options.request_timeout;
        let preflight = async {
            let mut connection = unix_connection(&self.daemon.socket).await?;
            let welcome = hello_on(
                &mut connection,
                &self.options.credential,
                &self.options.unread,
            )
            .await?;
            validate_handshake(&self.daemon, &welcome)?;
            let encoded = encode(&welcome.manifest)?;
            if let Some(feature) = request_features(method, &encoded)?
                .iter()
                .find(|feature| !welcome.manifest.has_feature(feature))
            {
                return Err(ClientError::Unsupported(format!(
                    "Daemon lacks `{feature}`. Upgrade the daemon. Run `board daemon status`."
                )));
            }
            // The same connection (HTTP/1 keep-alive), so the same daemon.
            connection.sender.ready().await.map_err(hyper_io_error)?;
            Ok::<_, ClientError>((connection, encoded))
        };
        let (connection, encoded) = match timeout_at(deadline, preflight).await {
            Ok(Err(ClientError::Io(error))) => return Err(ClientError::NotSent(error)),
            Ok(result) => result?,
            Err(_) => {
                return Err(ClientError::NotSent(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no welcome from the daemon before the {method} deadline"),
                )));
            }
        };
        #[cfg(test)]
        let connection = tests::stop_driver_before_post(connection).await;
        self.post_rpc(connection, method, Bytes::from(encoded), deadline)
            .await
    }

    /// Sends one RPC on `connection` and reads its reply before `deadline`.
    /// A request that hyper gives back unwritten is [`ClientError::NotSent`]
    /// ([`post`]). Once the transport took it, a lost connection is
    /// [`ClientError::ResponseLost`] and the deadline [`ClientError::Timeout`].
    /// The deadline is also `Timeout` while the request waits in hyper's
    /// queue: the client cannot tell that it was not written yet, so it takes
    /// the safe side (outcome unknown).
    async fn post_rpc(
        &self,
        mut connection: HttpConnection,
        method: &'static str,
        body: Bytes,
        deadline: Instant,
    ) -> Result<serde_json::Value, ClientError> {
        // A write that was sent and has a reply over the limit has an unknown
        // outcome, as a lost reply has.
        let decoded = serde_json::from_slice::<board_protocol::Request>(&body).ok();
        let mutates = decoded.as_ref().is_none_or(|rpc| rpc.body.mutates());
        let retryable = !mutates || decoded.is_some_and(|rpc| rpc.meta.idempotency_key.is_some());
        let (status, body) = request_until(&self.options, method, deadline, async {
            let request = self.http_request(
                rpc_request(),
                full_body(body),
                &[],
                format!("http://localhost{}", board_protocol::PATH_RPC),
                "localhost".to_owned(),
            )?;
            let response = post(&mut connection, request, method).await?;
            self.options.unread.capture(response.headers());
            response_bytes(
                HttpReply {
                    response,
                    connection,
                },
                self.options.max_response_bytes,
            )
            .await
            .map_err(|error| match error {
                ClientError::Protocol(text) if mutates => ClientError::Io(io::Error::other(text)),
                error => error,
            })
        })
        .await
        .map_err(|error| match error {
            ClientError::Io(source) => ClientError::ResponseLost {
                method,
                source,
                retryable,
            },
            error => error.with_retryable(retryable),
        })?;
        rpc_result(status, &body)
    }

    /// Sends one encoded RPC request and returns its `result` value.
    /// Sends one RPC. A read that shares the daemon's query read connections
    /// ([`BUSY_RETRY_METHODS`]) and gets a retryable `query_busy` or
    /// `query_budget` answer is sent again after a short, jittered wait
    /// ([`busy_retry_delay`]), so one busy answer is not an error for the
    /// caller. Every other answer returns at once.
    async fn rpc(
        &self,
        method: &'static str,
        body: Vec<u8>,
    ) -> Result<serde_json::Value, ClientError> {
        if !request_features(method, &body)?.is_empty() {
            return self.rpc_checked(method, |_| Ok(body)).await;
        }
        let body = Bytes::from(body);
        if !BUSY_RETRY_METHODS.contains(&method) {
            return self.rpc_once(method, body).await;
        }
        let mut attempt = 0;
        loop {
            match self.rpc_once(method, body.clone()).await {
                Err(error) => match busy_retry_delay(&error, attempt) {
                    Some(wait) => {
                        attempt += 1;
                        tokio::time::sleep(wait).await;
                    }
                    None => return Err(error),
                },
                answer => return answer,
            }
        }
    }

    /// One RPC on a new connection. A connect that fails or that the deadline
    /// cuts sent nothing: [`ClientError::NotSent`].
    async fn rpc_once(
        &self,
        method: &'static str,
        body: Bytes,
    ) -> Result<serde_json::Value, ClientError> {
        let deadline = Instant::now() + self.options.request_timeout;
        let connection =
            connect_until(deadline, method, unix_connection(&self.daemon.socket)).await?;
        self.post_rpc(connection, method, body, deadline).await
    }

    /// Uploads an attachment by streaming `body` over the daemon HTTP route.
    ///
    /// A deadline returns [`ClientError::Timeout`], or [`ClientError::NotSent`]
    /// before the request goes to Hyper. A disconnect after the transport takes
    /// the request returns [`ClientError::ResponseLost`].
    pub async fn upload_attachment(
        &self,
        meta: UploadAttachment,
        body: impl AsyncRead + Send + 'static,
    ) -> Result<AttachmentUploaded, ClientError> {
        self.check_session_write("upload_attachment", true)?;
        if !self.welcome.manifest.has_feature("attachments") {
            return Err(ClientError::Unsupported(
                "daemon does not support the `attachments` feature".to_owned(),
            ));
        }
        if meta.idempotency_key.is_some() && !self.welcome.manifest.has_feature("idempotency") {
            return Err(ClientError::Unsupported(
                "daemon does not support the `idempotency` feature".to_owned(),
            ));
        }

        let mut extra_headers = vec![
            (
                board_protocol::HEADER_X_BOARD_ITEM.to_owned(),
                meta.item.to_string(),
            ),
            (
                board_protocol::HEADER_X_BOARD_ATTACHMENT_NAME.to_owned(),
                percent_encode_header_component(&meta.name),
            ),
        ];
        if let Some(comment) = meta.comment {
            extra_headers.push((
                board_protocol::HEADER_X_BOARD_COMMENT.to_owned(),
                comment.to_string(),
            ));
        }
        if let Some(length) = meta.content_length {
            extra_headers.push((CONTENT_LENGTH.to_string(), length.to_string()));
        }
        if let Some(key) = &meta.idempotency_key {
            extra_headers.push((
                board_protocol::HEADER_X_BOARD_IDEMPOTENCY_KEY.to_owned(),
                key.to_string(),
            ));
        }
        if let Some(owner) = &meta.if_owner {
            extra_headers.push((
                board_protocol::HEADER_X_BOARD_IF_OWNER.to_owned(),
                owner.as_deref().unwrap_or("none").to_owned(),
            ));
        }
        let empty = meta.content_length == Some(0);
        let retryable = meta.idempotency_key.is_some();
        let started = Arc::new(AtomicBool::new(false));
        let body = streaming_body(body, Arc::clone(&started));
        let mut submitted = false;
        request_with_timeout(&self.options, "upload_attachment", async {
            let reply = self
                .send_attachment_http_body(
                    OutgoingRequest {
                        method: HttpMethod::PUT,
                        path_and_query: board_protocol::PATH_ATTACHMENTS,
                        include_protocol: true,
                        content_type: meta.content_type.as_deref(),
                        accept: Some("application/json"),
                        last_event_id: None,
                    },
                    body,
                    &extra_headers,
                    &mut submitted,
                )
                .await?;
            let (status, bytes) = match response_bytes(reply, self.options.max_response_bytes).await
            {
                Ok(result) => result,
                Err(ClientError::Protocol(message)) if empty || started.load(Ordering::Acquire) => {
                    return Err(ClientError::Io(io::Error::other(message)));
                }
                Err(error) => return Err(error),
            };
            let response: Response = serde_json::from_slice(&bytes).map_err(|error| {
                ClientError::Protocol(format!("invalid attachment upload response: {error}"))
            })?;
            match response {
                Response::Err(error) => Err(error.into()),
                Response::Ok(value) if status.is_success() => serde_json::from_value(value)
                    .map_err(|error| {
                        ClientError::Protocol(format!("invalid attachment upload result: {error}"))
                    }),
                Response::Ok(_) => Err(ClientError::Protocol(format!(
                    "attachment upload returned HTTP status {status} with a success envelope"
                ))),
            }
        })
        .await
        .map_err(|error| match error {
            ClientError::Timeout { method, .. } if !submitted => connect_deadline_error(method),
            ClientError::Io(source) if submitted => ClientError::ResponseLost {
                method: "upload_attachment",
                source,
                retryable,
            },
            error => error.with_retryable(retryable),
        })
    }

    /// Opens attachment content while retaining its HTTP connection in `reader`.
    pub async fn download_attachment(
        &self,
        id: AttachmentId,
    ) -> Result<AttachmentDownload, ClientError> {
        if !self.welcome.manifest.has_feature("attachments") {
            return Err(ClientError::Unsupported(
                "daemon does not support the `attachments` feature".to_owned(),
            ));
        }
        let attachment = self
            .call::<GetAttachmentMethod>(GetAttachmentParams { attachment: id })
            .await?
            .attachment;
        let path = format!("/api/v1/attachments/{id}/content");
        let reply = request_with_timeout(&self.options, "download_attachment", async {
            self.send_attachment_http(
                OutgoingRequest {
                    method: HttpMethod::GET,
                    path_and_query: &path,
                    include_protocol: true,
                    content_type: None,
                    accept: Some("application/octet-stream"),
                    last_event_id: None,
                },
                Bytes::new(),
            )
            .await
        })
        .await?;
        if !reply.response.status().is_success() {
            // The error body is read under the same deadline as the request.
            return Err(
                request_with_timeout(&self.options, "download_attachment", async {
                    Ok(http_error(reply, self.options.max_response_bytes).await)
                })
                .await
                .unwrap_or_else(|error| error),
            );
        }
        let content_length = reply
            .response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| ClientError::Protocol("download omitted Content-Length".to_owned()))?;
        if content_length != attachment.size {
            return Err(ClientError::Protocol(
                "download Content-Length did not match attachment metadata".to_owned(),
            ));
        }
        let content_type = reply
            .response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| ClientError::Protocol("download omitted Content-Type".to_owned()))?;
        if content_type != attachment.content_type.as_str() {
            return Err(ClientError::Protocol(
                "download Content-Type did not match attachment metadata".to_owned(),
            ));
        }
        let reader = StreamReader::new(
            reply
                .response
                .into_body()
                .into_data_stream()
                .map_err(io::Error::other),
        );
        Ok(AttachmentDownload {
            attachment,
            content_length,
            reader: Box::new(ConnectedReader::new(
                reader,
                self.options.request_timeout,
                reply.connection,
            )),
        })
    }

    /// Opens a resumable SSE stream filtered by boards and an optional item.
    ///
    /// The client uses exponential backoff for retryable errors. Other API and
    /// protocol errors terminate the stream after yielding the error. Board
    /// slugs and item numbers or keys are resolved once before opening
    /// SSE; reconnects retain those ids even if names are reused or resources
    /// are deleted. A reset item updates the resume cursor before it is
    /// yielded, so the next connection follows the new timeline.
    pub fn events(
        &self,
        boards: Vec<BoardRef>,
        item: Option<ItemRef>,
        after: Option<Cursor>,
    ) -> impl Stream<Item = Result<ClientEvent, ClientError>> + Send + 'static {
        self.events_with_presence(boards, item, after, false, |_| {})
    }

    /// Opens a resumable event stream with optional ephemeral presence frames.
    ///
    /// Presence is requested with `?presence=1`; those items are returned as
    /// [`ClientEvent::Presence`] and never advance the durable cursor. After
    /// every successful connection, including the first,
    /// [`ClientEvent::PresenceResync`] asks the caller to refresh presence with
    /// `get_presence`.
    pub fn events_with_presence(
        &self,
        boards: Vec<BoardRef>,
        item: Option<ItemRef>,
        after: Option<Cursor>,
        include_presence: bool,
        report_connection: fn(&'static str),
    ) -> impl Stream<Item = Result<ClientEvent, ClientError>> + Send + 'static {
        let startup_error = if !self.welcome.manifest.has_feature(EVENTS_SSE) {
            Some(ClientError::Unsupported(format!(
                "daemon does not support the `{EVENTS_SSE}` feature"
            )))
        } else if include_presence && !self.welcome.manifest.has_feature(PRESENCE) {
            Some(ClientError::Unsupported(format!(
                "daemon does not support the `{PRESENCE}` feature"
            )))
        } else {
            None
        };
        let state = EventsState {
            client: self.clone(),
            filter_refs: Some((boards, item)),
            filters: EventFilters::default(),
            after: after.unwrap_or(self.welcome.cursor),
            include_presence,
            report_connection,
            body: None,
            parser: SseParser::new(),
            pending_messages: VecDeque::new(),
            retry_delay: INITIAL_RECONNECT_DELAY,
            wait_before_reconnect: false,
            startup_error,
            terminal: false,
        };

        stream::unfold(state, |mut state| async move {
            next_stream_item(&mut state).await.map(|item| (item, state))
        })
    }

    async fn send_http(
        &self,
        request_options: OutgoingRequest<'_>,
        body: Bytes,
    ) -> Result<HttpReply, ClientError> {
        self.send_http_body(request_options, full_body(body), &[])
            .await
    }

    async fn send_attachment_http(
        &self,
        request_options: OutgoingRequest<'_>,
        body: Bytes,
    ) -> Result<HttpReply, ClientError> {
        let use_tcp = matches!(self.options.credential, Credential::Agent(_))
            && self.daemon.http_url.is_some();
        let body = full_body(body);
        self.send_http_body_with_transport(request_options, body, &[], use_tcp, true, None)
            .await
    }

    async fn send_http_body(
        &self,
        request_options: OutgoingRequest<'_>,
        body: ClientBody,
        extra_headers: &[(String, String)],
    ) -> Result<HttpReply, ClientError> {
        self.send_http_body_with_transport(request_options, body, extra_headers, false, false, None)
            .await
    }

    async fn send_attachment_http_body(
        &self,
        request_options: OutgoingRequest<'_>,
        body: ClientBody,
        extra_headers: &[(String, String)],
        submitted: &mut bool,
    ) -> Result<HttpReply, ClientError> {
        let use_tcp = matches!(self.options.credential, Credential::Agent(_))
            && self.daemon.http_url.is_some();
        self.send_http_body_with_transport(
            request_options,
            body,
            extra_headers,
            use_tcp,
            true,
            Some(submitted),
        )
        .await
    }

    async fn send_http_body_with_transport(
        &self,
        request_options: OutgoingRequest<'_>,
        body: ClientBody,
        extra_headers: &[(String, String)],
        use_tcp: bool,
        attachment: bool,
        upload_submitted: Option<&mut bool>,
    ) -> Result<HttpReply, ClientError> {
        // An attachment request whose connect fails sent nothing: not sent. A
        // stream open keeps its transport error, which it reconnects on.
        let connect = |error: ClientError| {
            if attachment {
                connect_not_sent(error)
            } else {
                error
            }
        };
        let (mut connection, uri, host) = if use_tcp {
            let (uri, host, address) =
                self.attachment_tcp_target(request_options.path_and_query)?;
            let socket = TcpStream::connect(address)
                .await
                .map_err(|error| connect(ClientError::Io(error)))?;
            let (sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
                .await
                .map_err(|error| connect(hyper_io_error(error)))?;
            let task = tokio::spawn(driver);
            (HttpConnection { sender, task }, uri, host)
        } else {
            (
                unix_connection(&self.daemon.socket)
                    .await
                    .map_err(connect)?,
                format!("http://localhost{}", request_options.path_and_query),
                "localhost".to_owned(),
            )
        };
        let request = self.http_request(request_options, body, extra_headers, uri, host)?;
        let empty_upload = attachment
            && request.method() == HttpMethod::PUT
            && request
                .headers()
                .get(CONTENT_LENGTH)
                .is_some_and(|length| length == "0");
        if empty_upload {
            // Wait for the driver before giving Hyper the request.
            connection
                .sender
                .ready()
                .await
                .map_err(|error| connect(hyper_io_error(error)))?;
        }
        if let Some(submitted) = upload_submitted {
            // A deadline after this handoff has an unknown outcome.
            *submitted = true;
        }
        // For an upload, `post` tells whether Hyper took the request.
        let response = if attachment && request.method() == HttpMethod::PUT {
            post(&mut connection, request, "upload_attachment").await?
        } else {
            connection
                .sender
                .send_request(request)
                .await
                .map_err(hyper_io_error)?
        };
        self.options.unread.capture(response.headers());
        Ok(HttpReply {
            response,
            connection,
        })
    }

    /// The request with this client's protocol, credential and surface headers.
    fn http_request(
        &self,
        request_options: OutgoingRequest<'_>,
        body: ClientBody,
        extra_headers: &[(String, String)],
        uri: String,
        host: String,
    ) -> Result<HttpRequest<ClientBody>, ClientError> {
        let mut builder = HttpRequest::builder()
            .method(request_options.method)
            .uri(uri)
            .header(HOST, host);
        if request_options.include_protocol {
            builder = builder.header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string());
        }
        if let Some(authorization) = authorization_header(&self.options.credential)? {
            builder = builder.header(AUTHORIZATION, authorization);
        }
        if let Some(surface) = self.options.surface {
            builder = builder.header("Board-Client", surface.as_str());
        }
        if let Some(session) = self
            .options
            .client_session
            .as_deref()
            .filter(|value| board_core::is_valid_client_session(value))
        {
            builder = builder.header("Board-Session", session);
        }
        if self.options.explicit_admin {
            builder = builder.header("Board-Admin", "1");
        }
        if let Some(content_type) = request_options.content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        if let Some(accept) = request_options.accept {
            builder = builder.header(ACCEPT, accept);
        }
        if let Some(cursor) = request_options.last_event_id {
            builder = builder.header("Last-Event-ID", cursor.to_string());
        }
        for (name, value) in extra_headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        builder
            .body(body)
            .map_err(|error| ClientError::Protocol(format!("invalid HTTP request: {error}")))
    }

    fn attachment_tcp_target(&self, path: &str) -> Result<(String, String, String), ClientError> {
        let base = self
            .daemon
            .http_url
            .as_deref()
            .ok_or_else(|| ClientError::Protocol("daemon has no TCP HTTP endpoint".to_owned()))?
            .parse::<http::Uri>()
            .map_err(|error| {
                ClientError::Protocol(format!("invalid daemon HTTP endpoint: {error}"))
            })?;
        if base.scheme_str() != Some("http")
            || !matches!(base.path(), "" | "/")
            || base.query().is_some()
        {
            return Err(ClientError::Protocol(
                "daemon HTTP endpoint must be a loopback HTTP origin".to_owned(),
            ));
        }
        let authority = base.authority().ok_or_else(|| {
            ClientError::Protocol("daemon HTTP endpoint has no authority".to_owned())
        })?;
        let host = authority.host();
        let address_host = host.trim_start_matches('[').trim_end_matches(']');
        let loopback = address_host.eq_ignore_ascii_case("localhost")
            || address_host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !loopback {
            return Err(ClientError::Protocol(
                "daemon HTTP endpoint must use a loopback host".to_owned(),
            ));
        }
        let port = authority.port_u16().unwrap_or(80);
        let address = if address_host.contains(':') {
            format!("[{address_host}]:{port}")
        } else {
            format!("{address_host}:{port}")
        };
        Ok((
            format!("http://{authority}{path}"),
            authority.as_str().to_owned(),
            address,
        ))
    }

    async fn resolve_event_filters(
        &self,
        boards: Vec<BoardRef>,
        item: Option<ItemRef>,
    ) -> Result<EventFilters, ClientError> {
        if boards.len() > MAX_UNIFIED_BOARDS {
            return Err(ClientError::Api(ApiError::invalid_request(format!(
                "at most {MAX_UNIFIED_BOARDS} event board selectors are allowed"
            ))));
        }
        let mut board_ids = Vec::with_capacity(boards.len());
        let mut seen = HashSet::with_capacity(boards.len());
        for board in boards.iter().filter(|board| seen.insert(*board)) {
            let id = match board {
                BoardRef::Id(id) => *id,
                board @ BoardRef::Slug(_) => {
                    self.call::<GetBoardMethod>(GetBoardParams {
                        board: board.clone(),
                    })
                    .await?
                    .board
                    .id
                }
            };
            board_ids.push(id);
        }
        let item_id = match item {
            Some(ItemRef::Id(id)) => Some(id),
            Some(item) => Some(
                self.call::<GetItemMethod>(GetItemParams { item })
                    .await?
                    .item
                    .card
                    .id,
            ),
            None => None,
        };
        Ok(EventFilters {
            boards: board_ids,
            item: item_id,
        })
    }

    async fn open_events(
        &self,
        filters: &EventFilters,
        after: Cursor,
        include_presence: bool,
    ) -> Result<SseBody, ClientError> {
        if !self.welcome.manifest.has_feature(EVENTS_SSE) {
            return Err(ClientError::Unsupported(format!(
                "daemon does not support the `{EVENTS_SSE}` feature"
            )));
        }
        let path = events_path(&filters.boards, filters.item, after, include_presence);
        self.open_sse(&path, Some(after)).await
    }

    async fn open_sse(&self, path: &str, after: Option<Cursor>) -> Result<SseBody, ClientError> {
        timeout(EVENTS_OPEN_TIMEOUT, async {
            let reply = self
                .send_http(
                    OutgoingRequest {
                        method: HttpMethod::GET,
                        path_and_query: path,
                        include_protocol: true,
                        content_type: None,
                        accept: Some("text/event-stream"),
                        last_event_id: after,
                    },
                    Bytes::new(),
                )
                .await?;
            if !reply.response.status().is_success() {
                return Err(http_error(reply, self.options.max_response_bytes).await);
            }
            let content_type = reply
                .response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !content_type
                .split(';')
                .next()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
            {
                return Err(ClientError::Protocol(format!(
                    "event stream returned unexpected content type `{content_type}`"
                )));
            }
            Ok(SseBody {
                incoming: reply.response.into_body(),
                _connection: reply.connection,
            })
        })
        .await
        .map_err(|_| {
            ClientError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out opening boardd event stream",
            ))
        })?
    }
}

#[derive(Serialize)]
struct TypedRequest<'a, P> {
    method: &'static str,
    params: &'a P,
    meta: &'a RequestMeta,
}

/// Resolves the `boardd` executable asynchronously for a caller that may
/// need to share a Tokio runtime thread with other work.
///
/// An explicit path takes priority, followed by `$BOARDD_BIN`, a sibling of
/// the current executable, and `PATH`.
pub async fn resolve_boardd(explicit: Option<PathBuf>) -> Result<PathBuf, ClientError> {
    tokio::task::spawn_blocking(move || resolve_boardd_binary(explicit.as_deref()))
        .await
        .map_err(|error| ClientError::Spawn(format!("binary resolution task failed: {error}")))?
}

/// Resolves the `boardd` executable using the daemon lifecycle search order.
///
/// This synchronous helper is useful to a CLI that needs the resolved path
/// before choosing whether to start the daemon in foreground mode.
pub fn resolve_boardd_binary(explicit: Option<&Path>) -> Result<PathBuf, ClientError> {
    let environment = std::env::var_os("BOARDD_BIN");
    let current_executable = std::env::current_exe();
    let path = std::env::var_os("PATH");
    resolve_binary(
        explicit,
        environment.as_deref(),
        current_executable,
        path.as_deref(),
    )
}

fn resolve_binary(
    explicit: Option<&Path>,
    environment: Option<&OsStr>,
    current_executable: Result<PathBuf, io::Error>,
    path: Option<&OsStr>,
) -> Result<PathBuf, ClientError> {
    if let Some(explicit) = explicit {
        return resolve_single_candidate(explicit, "explicit option");
    }
    if let Some(environment) = environment.filter(|value| !value.is_empty()) {
        return resolve_single_candidate(Path::new(environment), "BOARDD_BIN");
    }

    let mut attempts = Vec::new();
    match current_executable {
        Ok(current) => match current.parent() {
            Some(parent) => {
                let sibling = parent.join("boardd");
                match executable_status(&sibling) {
                    Ok(()) => return Ok(sibling),
                    Err(reason) => attempts.push(format!(
                        "{} (next to current executable): {reason}",
                        sibling.display()
                    )),
                }
            }
            None => attempts.push(format!(
                "{}: current executable has no parent directory",
                current.display()
            )),
        },
        Err(error) => attempts.push(format!("current executable path: {error}")),
    }

    match path {
        Some(path) => {
            for directory in std::env::split_paths(path) {
                let candidate = directory.join("boardd");
                match executable_status(&candidate) {
                    Ok(()) => return Ok(candidate),
                    Err(reason) => {
                        attempts.push(format!("{} (PATH): {reason}", candidate.display()));
                    }
                }
            }
        }
        None => attempts.push("PATH: not set".to_owned()),
    }

    Err(ClientError::Spawn(format!(
        "could not locate boardd; attempts: {}",
        attempts.join("; ")
    )))
}

fn resolve_single_candidate(path: &Path, source: &str) -> Result<PathBuf, ClientError> {
    executable_status(path)
        .map(|()| path.to_path_buf())
        .map_err(|reason| {
            ClientError::Spawn(format!(
                "could not use boardd from {source}; attempted {}: {reason}",
                path.display()
            ))
        })
}

fn executable_status(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("not a regular file".to_owned());
    }
    if metadata.permissions().mode() & 0o111 == 0 {
        return Err("file is not executable".to_owned());
    }
    Ok(())
}

async fn spawn_daemon(
    home: &Path,
    explicit_binary: Option<PathBuf>,
) -> Result<(Child, PathBuf), ClientError> {
    prepare_daemon_start(home).await?;
    let binary = resolve_boardd(explicit_binary).await?;
    let logs = home.join("logs");
    tokio::fs::create_dir_all(&logs).await?;
    let log_path = logs.join("boardd.log");
    let log = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .await?;
    let log = log.into_std().await;
    let stderr_log = log.try_clone()?;

    let mut command = Command::new(&binary);
    command
        .arg("--home")
        .arg(home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr_log))
        .kill_on_drop(false);
    for name in start::scrubbed_env_names() {
        command.env_remove(name);
    }
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    let child = command.spawn().map_err(|error| {
        ClientError::Spawn(format!("could not spawn {}: {error}", binary.display()))
    })?;
    Ok((child, binary))
}

/// Waits for an auto-started boardd to become ready. It
/// checks readiness (the socket answers `hello`), not a fixed sleep, and
/// tells three cases apart:
/// - the child exits: an error at once (exit 3 means another boardd owns the
///   home, so the wait goes on for that one);
/// - the child is alive and reports startup phases (`run/starting`): wait,
///   up to [`STARTUP_LIMIT`];
/// - the child reported a phase and then none for [`STARTUP_STALL`] (or,
///   after exit 3, the owning boardd shows no progress for that long): an
///   error naming the last phase.
///
/// Before its first phase (process start, the run lock), a live child is
/// given up to [`STARTUP_LIMIT`]: a loaded machine can be slow there, with
/// nothing to measure. Every error gives the reason, the last phase and the
/// daemon log tail; the log never holds a token or message text.
async fn wait_until_ready(
    options: ConnectOptions,
    child: &mut Child,
    binary: &Path,
    wait: SpawnWait,
) -> Result<Client, ClientError> {
    let began = Instant::now();
    let child_pid = child.id();
    let mut child_exited = false;
    let mut last_phase: Option<String> = None;
    let mut last_progress = began;
    loop {
        match timeout(STARTUP_PROBE_TIMEOUT, connect_existing(&options)).await {
            Ok(Ok(Some((daemon, welcome)))) => {
                return Ok(Client {
                    options,
                    daemon,
                    welcome,
                });
            }
            Ok(Ok(None) | Err(ClientError::Io(_))) | Err(_) => {}
            Ok(Err(error)) => return Err(error),
        }
        if !child_exited {
            let status = child.try_wait().map_err(|error| {
                ClientError::Spawn(format!("could not inspect boardd process: {error}"))
            })?;
            if let Some(status) = status {
                child_exited = true;
                // Exit 3: another boardd owns the home. Its progress counts
                // from now, so a winner that never reports a phase is a stall
                // after STARTUP_STALL, not only after STARTUP_LIMIT.
                last_progress = Instant::now();
                if status.code() != Some(3) || !wait.follow_owner {
                    return Err(startup_failure(
                        &options,
                        binary,
                        &format!("exited before becoming ready with status {status}"),
                        last_phase.as_deref(),
                        began,
                        wait.log_tail,
                    )
                    .await);
                }
            }
        }
        // Progress counts only from this child, or (after exit 3) from the
        // boardd that owns the home.
        if let Some((pid, phase)) = read_startup_phase(&options.home).await
            && (child_exited || Some(pid) == child_pid)
            && last_phase.as_deref() != Some(phase.as_str())
        {
            last_phase = Some(phase);
            last_progress = Instant::now();
        }
        let now = Instant::now();
        let watching = last_phase.is_some() || child_exited;
        if watching && now.duration_since(last_progress) >= STARTUP_STALL {
            let owner = if child_exited {
                " (it exited 3: another boardd owns the home, and that one is not ready)"
            } else {
                ""
            };
            return Err(startup_failure(
                &options,
                binary,
                &format!(
                    "made no startup progress for {} s{owner}",
                    STARTUP_STALL.as_secs()
                ),
                last_phase.as_deref(),
                began,
                wait.log_tail,
            )
            .await);
        }
        if now.duration_since(began) >= STARTUP_LIMIT {
            return Err(startup_failure(
                &options,
                binary,
                &format!(
                    "did not become ready within {} seconds",
                    STARTUP_LIMIT.as_secs()
                ),
                last_phase.as_deref(),
                began,
                wait.log_tail,
            )
            .await);
        }
        sleep(STARTUP_POLL_INTERVAL).await;
    }
}

/// How [`Client::wait_for_spawned`] treats the spawned boardd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnWait {
    /// After exit 3 (another boardd owns the home), wait for that boardd
    /// instead of failing.
    pub follow_owner: bool,
    /// Put the tail of `logs/boardd.log` in an error (the spawned boardd
    /// writes there).
    pub log_tail: bool,
}

impl SpawnWait {
    /// An auto-start: follow the owner, and the log is the file.
    pub const AUTOSTART: Self = Self {
        follow_owner: true,
        log_tail: true,
    };
    /// `board daemon start --foreground`: its exit code is the answer, and
    /// it logs to the terminal.
    pub const FOREGROUND: Self = Self {
        follow_owner: false,
        log_tail: false,
    };
}

/// The `<pid> <phase>` that a starting boardd keeps in `run/starting`.
async fn read_startup_phase(home: &Path) -> Option<(u32, String)> {
    let text = tokio::fs::read_to_string(home.join("run/starting"))
        .await
        .ok()?;
    let (pid, phase) = text.trim().split_once(' ')?;
    let phase_ok = !phase.is_empty()
        && phase.len() <= 32
        && phase.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    phase_ok
        .then(|| Some((pid.parse().ok()?, phase.to_owned())))
        .flatten()
}

/// A failed start: the reason, the last startup phase, the elapsed time and
/// the tail of the daemon log (boardd never logs tokens or message text).
async fn startup_failure(
    options: &ConnectOptions,
    binary: &Path,
    reason: &str,
    last_phase: Option<&str>,
    began: Instant,
    with_tail: bool,
) -> ClientError {
    let log = options.home.join("logs/boardd.log");
    if !with_tail {
        // A foreground boardd logs to the terminal: the file holds older runs.
        return ClientError::Spawn(format!(
            "{} {reason} (last startup phase: {}; {:.1} s since start)",
            binary.display(),
            last_phase.unwrap_or("none"),
            began.elapsed().as_secs_f64(),
        ));
    }
    let tail = read_log_end(&log)
        .await
        .map(|bytes| log_tail(&bytes))
        .unwrap_or_default();
    ClientError::Spawn(format!(
        "{} {reason} (last startup phase: {}; {:.1} s since start); see {}{}",
        binary.display(),
        last_phase.unwrap_or("none"),
        began.elapsed().as_secs_f64(),
        log.display(),
        if tail.is_empty() {
            "; the log is empty".to_owned()
        } else {
            format!("; log tail:\n{tail}")
        }
    ))
}

/// The last [`STARTUP_LOG_END_BYTES`] bytes of a log, whatever its size: the
/// log is appended across runs, so it is never read whole.
async fn read_log_end(path: &Path) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    let start = length.saturating_sub(STARTUP_LOG_END_BYTES);
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut bytes = Vec::with_capacity(usize::try_from(length - start).unwrap_or(0));
    file.read_to_end(&mut bytes).await?;
    // A cut first line is not shown.
    if start > 0
        && let Some(newline) = bytes.iter().position(|&b| b == b'\n')
    {
        bytes.drain(..=newline);
    }
    Ok(bytes)
}

/// The last [`STARTUP_LOG_TAIL_LINES`] lines of a log, each without control
/// characters and cut to 300 characters.
fn log_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(STARTUP_LOG_TAIL_LINES)..]
        .iter()
        .map(|line| {
            line.chars()
                .filter(|c| !c.is_control())
                .take(300)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn request_with_timeout<T>(
    options: &ConnectOptions,
    method: &'static str,
    request: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    request_until(
        options,
        method,
        Instant::now() + options.request_timeout,
        request,
    )
    .await
}

async fn request_until<T>(
    options: &ConnectOptions,
    method: &'static str,
    deadline: Instant,
    request: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    timeout_at(deadline, request)
        .await
        .map_err(|_| ClientError::Timeout {
            method,
            retryable: true,
            timeout: options.request_timeout,
            log: options.home.join("logs/boardd.log"),
        })?
}

/// A hello that gets no answer before the deadline is [`ClientError::NotSent`]:
/// no request went out yet, so it is never an unknown outcome.
async fn connect_existing(
    options: &ConnectOptions,
) -> Result<Option<(DaemonInfo, Welcome)>, ClientError> {
    let probe = async {
        let Some(daemon) = read_discovery(&options.home).await? else {
            return Ok(None);
        };
        // Check the recorded owner before probing a socket that a new daemon
        // might already have reused while the old discovery record was stale.
        let pid_alive = match timeout(PID_PROBE_TIMEOUT, process_is_alive(daemon.pid)).await {
            Ok(result) => result?,
            Err(_) => false,
        };
        if !pid_alive {
            return Ok(None);
        }
        let welcome = match hello(&daemon.socket, &options.credential, &options.unread).await {
            Ok(welcome) => welcome,
            Err(ClientError::Io(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        validate_handshake(&daemon, &welcome)?;
        Ok(Some((daemon, welcome)))
    };
    timeout(options.request_timeout, probe).await.map_err(|_| {
        ClientError::NotSent(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "no welcome from the daemon after {:?}; see {}",
                options.request_timeout,
                options.home.join("logs/boardd.log").display()
            ),
        ))
    })?
}

async fn read_discovery(home: &Path) -> Result<Option<DaemonInfo>, ClientError> {
    let path = home.join("run").join("daemon.json");
    match tokio::fs::read(path).await {
        // Only a valid record participates in readiness. A crashed older
        // startup may have left malformed discovery behind; autostart repairs it.
        Ok(bytes) => Ok(parse_daemon_info(&bytes).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ClientError::Io(error)),
    }
}

fn parse_daemon_info(bytes: &[u8]) -> Result<DaemonInfo, ClientError> {
    serde_json::from_slice(bytes)
        .map_err(|error| ClientError::Protocol(format!("invalid daemon.json: {error}")))
}

async fn process_is_alive(pid: u32) -> Result<bool, ClientError> {
    // Only a pid over 1 that fits `pid_t`: `kill -0 0` or
    // `-1` would probe a whole group or every process, never one daemon.
    let Some(pid) = board_core::SignalPid::from_u32(pid) else {
        return Ok(false);
    };
    let mut probe = Command::new("/bin/kill");
    probe.arg("-0").arg(pid.to_string());
    run_probe(probe).await
}

/// Runs the probe `command` and answers whether it exits with success.
async fn run_probe(mut command: Command) -> Result<bool, ClientError> {
    let status = command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await?;
    Ok(status.success())
}

async fn hello(
    socket: &Path,
    credential: &Credential,
    unread: &UnreadCount,
) -> Result<Welcome, ClientError> {
    hello_on(&mut unix_connection(socket).await?, credential, unread).await
}

/// A connect that fails sent nothing: [`ClientError::NotSent`].
fn connect_not_sent(error: ClientError) -> ClientError {
    match error {
        ClientError::Io(source) => ClientError::NotSent(source),
        other => other,
    }
}

/// Opens a connection before the request deadline. A setup timeout sends nothing.
async fn connect_until(
    deadline: Instant,
    method: &'static str,
    connection: impl Future<Output = Result<HttpConnection, ClientError>>,
) -> Result<HttpConnection, ClientError> {
    match timeout_at(deadline, connection).await {
        Ok(result) => result.map_err(connect_not_sent),
        Err(_) => Err(connect_deadline_error(method)),
    }
}

fn connect_deadline_error(method: &'static str) -> ClientError {
    ClientError::NotSent(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("no connection to the daemon before the {method} deadline"),
    ))
}

/// One HTTP/1 connection to the daemon's Unix socket.
async fn unix_connection(socket: &Path) -> Result<HttpConnection, ClientError> {
    #[cfg(test)]
    tests::hold_upload_step(tests::UploadStep::Connect).await;
    let stream = UnixStream::connect(socket).await?;
    let (sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(hyper_io_error)?;
    #[cfg(test)]
    let driver = async move {
        tests::hold_upload_step(tests::UploadStep::Driver).await;
        driver.await
    };
    Ok(HttpConnection {
        sender,
        task: tokio::spawn(driver),
    })
}

/// Sends `request` for `method` on `connection`. hyper gives the request back
/// when it failed before it took it: that is [`ClientError::NotSent`]. A
/// failure after hyper took it is [`ClientError::ResponseLost`], also when
/// the daemon never read it, and also when the first socket write fails, so
/// no byte went out: the client cannot know that. That is the safe side: a
/// keyed retry replays, and an unkeyed caller learns it may have applied.
async fn post(
    connection: &mut HttpConnection,
    request: HttpRequest<ClientBody>,
    method: &'static str,
) -> Result<HttpResponse<Incoming>, ClientError> {
    connection
        .sender
        .try_send_request(request)
        .await
        .map_err(|mut error| {
            let unwritten = error.take_message().is_some();
            let source = io::Error::other(error.into_error());
            if unwritten {
                ClientError::NotSent(source)
            } else {
                ClientError::ResponseLost {
                    method,
                    source,
                    retryable: true,
                }
            }
        })
}

/// The hello exchange on `connection`, which stays open for another request.
async fn hello_on(
    connection: &mut HttpConnection,
    credential: &Credential,
    unread: &UnreadCount,
) -> Result<Welcome, ClientError> {
    let mut builder = HttpRequest::builder()
        .method(HttpMethod::GET)
        .uri(format!("http://localhost{}", board_protocol::PATH_HELLO))
        .header(HOST, "localhost")
        .header(ACCEPT, "application/json");
    if let Some(authorization) = authorization_header(credential)? {
        builder = builder.header(AUTHORIZATION, authorization);
    }
    let request = builder
        .body(full_body(Bytes::new()))
        .map_err(|error| ClientError::Protocol(format!("invalid hello request: {error}")))?;
    let response = connection
        .sender
        .send_request(request)
        .await
        .map_err(hyper_io_error)?;
    unread.capture(response.headers());
    let status = response.status();
    let body = read_capped(response.into_body(), MAX_HELLO_BYTES).await?;
    if !status.is_success() {
        return Err(parse_http_error(status, &body));
    }
    let welcome: Welcome = serde_json::from_slice(&body)
        .map_err(|error| ClientError::Protocol(format!("invalid hello response: {error}")))?;
    Ok(welcome)
}

/// An RPC request with its idempotency key, after the manifest checks of
/// [`Client::call`]. A key is sent only with a mutating method.
fn encode_body(
    manifest: &Manifest,
    body: RequestBody,
    idempotency_key: Option<IdempotencyKey>,
) -> Result<Vec<u8>, ClientError> {
    let method = body.name();
    if !manifest.has_method(method) {
        return Err(ClientError::Unsupported(format!(
            "daemon does not support method `{method}`"
        )));
    }
    let idempotency_key = idempotency_key.filter(|_| body.mutates());
    if idempotency_key.is_some() && !manifest.has_feature("idempotency") {
        return Err(ClientError::Unsupported(
            "daemon does not support the `idempotency` feature".to_owned(),
        ));
    }
    let request = board_protocol::Request {
        body,
        meta: RequestMeta {
            idempotency_key,
            on_behalf_of: None,
        },
    };
    serde_json::to_vec(&request)
        .map_err(|error| ClientError::Protocol(format!("could not encode RPC request: {error}")))
}

fn request_features(method: &str, encoded: &[u8]) -> Result<&'static [&'static str], ClientError> {
    use board_protocol::feature::{
        BOARD_APPEARANCE, PROJECT_APPEARANCE, WAIT_GUARD, WAIT_IDENTITY, WAIT_MULTI,
    };
    if !matches!(
        method,
        "create_board"
            | "update_board"
            | "create_item"
            | "update_item"
            | "set_waiting"
            | "clear_waiting"
            | "add_comment"
            | "get_wait"
            | "find_items"
    ) {
        return Ok(&[]);
    }
    let body = serde_json::from_slice::<RequestBody>(encoded)
        .map_err(|_| ClientError::Protocol("invalid RPC request".to_owned()))?;
    let reserved = || ClientError::Unsupported("unsupported wait selector or reason".into());
    Ok(match body {
        RequestBody::CreateBoard(params) if params.icon.is_some() || params.color.is_some() => {
            &[BOARD_APPEARANCE]
        }
        RequestBody::UpdateBoard(params) if params.icon.is_some() || params.color.is_some() => {
            &[BOARD_APPEARANCE]
        }
        RequestBody::CreateItem(params)
            if params.appearance.icon.is_some() || params.appearance.color.is_some() =>
        {
            &[PROJECT_APPEARANCE]
        }
        RequestBody::UpdateItem(params) if !params.appearance.is_empty() => &[PROJECT_APPEARANCE],
        RequestBody::SetWaiting(params) if params.replace_wait.is_some() => return Err(reserved()),
        RequestBody::SetWaiting(_) => &[WAIT_GUARD],
        RequestBody::ClearWaiting(params)
            if params.agent.is_some()
                || params.asker.is_some()
                || params.reason.is_some()
                || (params.force && params.wait.is_none()) =>
        {
            return Err(reserved());
        }
        RequestBody::ClearWaiting(params) if params.force => &[WAIT_GUARD, WAIT_IDENTITY],
        RequestBody::ClearWaiting(params) if params.wait.is_some() => &[WAIT_IDENTITY],
        RequestBody::GetWait(params) if params.agent.is_some() || params.asker.is_some() => {
            return Err(reserved());
        }
        RequestBody::GetWait(params) if params.wait.is_some() => &[WAIT_MULTI],
        RequestBody::FindItems(params) if params.sort == board_core::ItemSort::Waiting => {
            &[WAIT_MULTI]
        }
        RequestBody::AddComment(params) if params.clear_wait.is_some() => &[WAIT_MULTI],
        _ => &[],
    })
}

fn rpc_request() -> OutgoingRequest<'static> {
    OutgoingRequest {
        method: HttpMethod::POST,
        path_and_query: board_protocol::PATH_RPC,
        include_protocol: true,
        content_type: Some("application/json"),
        accept: Some("application/json"),
        last_event_id: None,
    }
}

fn decode_result<M: Method>(value: serde_json::Value) -> Result<M::Result, ClientError> {
    serde_json::from_value(value).map_err(|error| {
        ClientError::Protocol(format!("invalid result for method `{}`: {error}", M::NAME))
    })
}

/// The `result` of an RPC response envelope.
fn rpc_result(status: StatusCode, body: &[u8]) -> Result<serde_json::Value, ClientError> {
    let response: Response = serde_json::from_slice(body).map_err(|error| {
        ClientError::Protocol(format!("invalid RPC response from boardd: {error}"))
    })?;
    match response {
        Response::Err(error) => Err(error.into()),
        Response::Ok(value) if status.is_success() => Ok(value),
        Response::Ok(_) => Err(ClientError::Protocol(format!(
            "RPC returned HTTP status {status} with a success envelope"
        ))),
    }
}

fn validate_handshake(daemon: &DaemonInfo, welcome: &Welcome) -> Result<(), ClientError> {
    if daemon.protocol.min > daemon.protocol.max
        || !(daemon.protocol.min..=daemon.protocol.max).contains(&PROTOCOL_VERSION)
    {
        return Err(ClientError::Protocol(format!(
            "daemon protocol range {}..={} does not include client protocol {PROTOCOL_VERSION}",
            daemon.protocol.min, daemon.protocol.max
        )));
    }
    if welcome.protocol != PROTOCOL_VERSION {
        return Err(ClientError::Protocol(format!(
            "daemon selected protocol {}, client supports {PROTOCOL_VERSION}",
            welcome.protocol
        )));
    }
    if welcome.store_id != daemon.store_id {
        return Err(ClientError::Protocol(
            "hello store_id does not match daemon.json".to_owned(),
        ));
    }
    Ok(())
}

async fn response_bytes(reply: HttpReply, max: u64) -> Result<(StatusCode, Bytes), ClientError> {
    let status = reply.response.status();
    let body = read_capped(reply.response.into_body(), max).await?;
    Ok((status, body))
}

/// A whole body, or a protocol error once it is longer than `max` bytes.
async fn read_capped(body: Incoming, max: u64) -> Result<Bytes, ClientError> {
    let limited = http_body_util::Limited::new(body, usize::try_from(max).unwrap_or(usize::MAX));
    match limited.collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(error) if error.is::<http_body_util::LengthLimitError>() => Err(ClientError::Protocol(
            format!("the response is larger than {max} bytes"),
        )),
        Err(error) => Err(ClientError::Io(io::Error::other(error))),
    }
}

fn full_body(bytes: Bytes) -> ClientBody {
    Full::new(bytes)
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

fn streaming_body(reader: impl AsyncRead + Send + 'static, started: Arc<AtomicBool>) -> ClientBody {
    let stream = ReaderStream::new(StartedReader::new(reader, started)).map(|chunk| {
        chunk
            .map(Frame::data)
            .map_err(|error| Box::new(error) as BoxError)
    });
    StreamBody::new(stream).boxed_unsync()
}

fn percent_encode_header_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

async fn http_error(reply: HttpReply, max: u64) -> ClientError {
    let status = reply.response.status();
    match response_bytes(reply, max).await {
        Ok((_, body)) => parse_http_error(status, &body),
        Err(error) => error,
    }
}

fn parse_http_error(status: StatusCode, body: &[u8]) -> ClientError {
    match serde_json::from_slice::<Response>(body) {
        Ok(Response::Err(error)) => error.into(),
        Ok(Response::Ok(_)) => ClientError::Protocol(format!(
            "HTTP status {status} carried a success response envelope"
        )),
        Err(error) => ClientError::Protocol(format!(
            "HTTP status {status} carried an invalid API error response: {error}"
        )),
    }
}

fn authorization_header(credential: &Credential) -> Result<Option<HeaderValue>, ClientError> {
    let Credential::Agent(token) = credential else {
        return Ok(None);
    };

    let value = format!("Bearer {token}");
    let mut header = HeaderValue::from_str(&value).map_err(|_| ClientError::Unauthorized)?;
    header.set_sensitive(true);
    Ok(Some(header))
}

fn hyper_io_error(error: hyper::Error) -> ClientError {
    ClientError::Io(io::Error::other(error))
}

fn events_path(
    boards: &[BoardId],
    item: Option<ItemId>,
    after: Cursor,
    include_presence: bool,
) -> String {
    let mut query = Vec::with_capacity(boards.len() + usize::from(item.is_some()) + 1);
    query.extend(
        boards
            .iter()
            .map(|board| format!("board={}", encode_query_component(&board.to_string()))),
    );
    if let Some(item) = item {
        query.push(format!(
            "item={}",
            encode_query_component(&item.to_string())
        ));
    }
    query.push(format!(
        "after={}",
        encode_query_component(&after.to_string())
    ));
    if include_presence {
        query.push("presence=1".to_owned());
    }
    format!("{}?{}", board_protocol::PATH_EVENTS, query.join("&"))
}

fn encode_query_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

#[derive(Default)]
struct EventFilters {
    boards: Vec<BoardId>,
    item: Option<ItemId>,
}

struct EventsState {
    client: Client,
    filter_refs: Option<(Vec<BoardRef>, Option<ItemRef>)>,
    filters: EventFilters,
    after: Cursor,
    include_presence: bool,
    report_connection: fn(&'static str),
    body: Option<SseBody>,
    parser: SseParser,
    pending_messages: VecDeque<SseMessage>,
    retry_delay: Duration,
    wait_before_reconnect: bool,
    startup_error: Option<ClientError>,
    terminal: bool,
}

/// The error that ends a stream whose parser went over a limit.
fn message_too_large() -> ClientError {
    ClientError::Protocol(format!(
        "the event stream sent a message larger than {} bytes",
        board_protocol::sse::MAX_SSE_MESSAGE_BYTES
    ))
}

async fn next_stream_item(state: &mut EventsState) -> Option<Result<ClientEvent, ClientError>> {
    if state.terminal {
        return None;
    }
    if let Some(error) = state.startup_error.take() {
        state.terminal = true;
        return Some(Err(error));
    }
    if let Some((boards, item)) = state.filter_refs.take() {
        match state.client.resolve_event_filters(boards, item).await {
            Ok(filters) => state.filters = filters,
            Err(error) => {
                state.terminal = true;
                return Some(Err(error));
            }
        }
    }

    loop {
        if let Some(message) = state.pending_messages.pop_front() {
            match parse_sse_message(state, message) {
                Ok(Some(event)) => return Some(Ok(event)),
                Ok(None) => continue,
                Err(error) => {
                    state.disconnect();
                    state.terminal = true;
                    return Some(Err(error));
                }
            }
        }

        if state.body.is_some() {
            let frame = match state.body.as_mut() {
                Some(body) => body.incoming.frame().await,
                None => continue,
            };
            match frame {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        state.pending_messages.extend(state.parser.feed(&data));
                        if state.parser.overflowed() {
                            state.disconnect();
                            state.terminal = true;
                            return Some(Err(message_too_large()));
                        }
                    }
                    continue;
                }
                Some(Err(_error)) => {
                    state.disconnect();
                    state.wait_before_reconnect = true;
                    continue;
                }
                None => {
                    state.disconnect();
                    state.wait_before_reconnect = true;
                    continue;
                }
            }
        }

        if state.wait_before_reconnect {
            if state.retry_delay == INITIAL_RECONNECT_DELAY {
                (state.report_connection)("interrupted");
            }
            sleep(state.retry_delay).await;
            state.retry_delay = (state.retry_delay * 2).min(MAX_RECONNECT_DELAY);
            state.wait_before_reconnect = false;
        }

        match state
            .client
            .open_events(&state.filters, state.after, state.include_presence)
            .await
        {
            Ok(body) => {
                state.body = Some(body);
                state.parser = SseParser::new();
                if state.retry_delay != INITIAL_RECONNECT_DELAY {
                    (state.report_connection)("resumed");
                }
                state.retry_delay = INITIAL_RECONNECT_DELAY;
                if state.include_presence {
                    return Some(Ok(ClientEvent::PresenceResync));
                }
            }
            Err(error) => {
                if inbox::is_transient(&error) {
                    state.wait_before_reconnect = true;
                    continue;
                }
                state.terminal = true;
                return Some(Err(error));
            }
        }
    }
}

impl EventsState {
    fn disconnect(&mut self) {
        self.body = None;
        self.parser = SseParser::new();
        self.pending_messages.clear();
    }
}

#[derive(Deserialize)]
struct ResetPayload {
    cursor: Cursor,
}

fn parse_sse_message(
    state: &mut EventsState,
    message: SseMessage,
) -> Result<Option<ClientEvent>, ClientError> {
    if message.event.as_deref() == Some("reset") {
        let reset: ResetPayload = serde_json::from_str(&message.data).map_err(|error| {
            ClientError::Protocol(format!("invalid SSE reset message: {error}"))
        })?;
        state.after = reset.cursor;
        return Ok(Some(ClientEvent::Reset {
            cursor: reset.cursor,
        }));
    }

    if message.event.as_deref() == Some("presence") {
        let frame: PresenceFrame = serde_json::from_str(&message.data).map_err(|error| {
            ClientError::Protocol(format!("invalid SSE presence frame: {error}"))
        })?;
        return Ok(Some(ClientEvent::Presence(frame)));
    }
    if message.event.as_deref() == Some("presence_resync") {
        return Ok(Some(ClientEvent::PresenceResync));
    }

    let event: board_protocol::EventEnvelope = serde_json::from_str(&message.data)
        .map_err(|error| ClientError::Protocol(format!("invalid SSE event envelope: {error}")))?;
    if event.cursor.seq != event.seq {
        return Err(ClientError::Protocol(
            "SSE event cursor sequence does not match its envelope".to_owned(),
        ));
    }
    if let Some(id) = message.id {
        let id = id
            .parse::<Cursor>()
            .map_err(|error| ClientError::Protocol(format!("invalid SSE event id: {error}")))?;
        if id != event.cursor {
            return Err(ClientError::Protocol(
                "SSE event id does not match its envelope cursor".to_owned(),
            ));
        }
    }
    if message
        .event
        .as_deref()
        .is_some_and(|kind| kind != event.kind)
    {
        return Err(ClientError::Protocol(
            "SSE event name does not match its envelope kind".to_owned(),
        ));
    }

    // Advance even for future event kinds the current client cannot decode.
    state.after = event.cursor;
    let decoded: Option<EventBody> = event
        .body()
        .map_err(|error| ClientError::Protocol(format!("invalid event payload: {error}")))?;
    if decoded.is_none() || EventKind::from_name(&event.kind) == EventKind::Unknown {
        return Ok(None);
    }
    Ok(Some(ClientEvent::Event(event)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use board_core::{Agent, AgentId, AgentKind, AgentName, AgentState, StoreId, Timestamp};
    use board_protocol::ProtocolRange;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) {
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    fn registered_agent() -> Agent {
        Agent {
            id: AgentId::new(),
            parent: None,
            expires_at: None,
            name: AgentName::parse("client-test").unwrap(),
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            delivery_channels: Vec::new(),
            state: AgentState::Active,
            created_at: Timestamp(123),
            last_seen_at: None,
            delivery: None,
            delivery_prefs: board_core::DeliveryPrefs::default(),
        }
    }

    #[test]
    fn binary_resolution_obeys_precedence_and_checks_executable_files() {
        let temp = tempfile::tempdir().unwrap();
        let explicit = temp.path().join("explicit-boardd");
        let environment = temp.path().join("env-boardd");
        let sibling_dir = temp.path().join("bin");
        let sibling = sibling_dir.join("boardd");
        let path_dir = temp.path().join("path-bin");
        let from_path = path_dir.join("boardd");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();
        executable(&explicit);
        executable(&environment);
        executable(&sibling);
        executable(&from_path);

        let path = std::env::join_paths([&path_dir]).unwrap();
        let resolved = resolve_binary(
            Some(&explicit),
            Some(environment.as_os_str()),
            Ok(sibling_dir.join("board")),
            Some(&path),
        )
        .unwrap();
        assert_eq!(resolved, explicit);

        let resolved = resolve_binary(
            None,
            Some(environment.as_os_str()),
            Ok(sibling_dir.join("board")),
            Some(&path),
        )
        .unwrap();
        assert_eq!(resolved, environment);

        let resolved =
            resolve_binary(None, None, Ok(sibling_dir.join("board")), Some(&path)).unwrap();
        assert_eq!(resolved, sibling);
    }

    #[test]
    fn binary_resolution_falls_back_to_path_and_lists_failed_attempts() {
        let temp = tempfile::tempdir().unwrap();
        let missing_sibling_dir = temp.path().join("missing");
        let path_dir = temp.path().join("path-bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        let from_path = path_dir.join("boardd");
        executable(&from_path);
        let path = std::env::join_paths([&path_dir]).unwrap();

        let resolved = resolve_binary(
            None,
            None,
            Ok(missing_sibling_dir.join("board")),
            Some(&path),
        )
        .unwrap();
        assert_eq!(resolved, from_path);

        let error = resolve_binary(
            None,
            None,
            Ok(missing_sibling_dir.join("board")),
            Some(OsStr::new("")),
        )
        .unwrap_err();
        let ClientError::Spawn(message) = error else {
            panic!("expected a spawn error")
        };
        assert!(message.contains("boardd; attempts:"));
        assert!(message.contains("next to current executable"));
    }

    #[test]
    fn discovery_record_parses_and_malformed_json_is_a_protocol_error() {
        let info = DaemonInfo {
            pid: 42,
            started_at: Timestamp(123),
            version: "0.1.0".to_owned(),
            build: "test".to_owned(),
            protocol: ProtocolRange {
                min: PROTOCOL_VERSION,
                max: PROTOCOL_VERSION,
            },
            store_id: StoreId::new(),
            socket: PathBuf::from("/tmp/boardd.sock"),
            http_url: None,
        };
        let encoded = serde_json::to_vec(&info).unwrap();
        assert_eq!(parse_daemon_info(&encoded).unwrap(), info);
        assert!(matches!(
            parse_daemon_info(b"{not json"),
            Err(ClientError::Protocol(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_filters_resolve_before_sse_and_reuse_ids_after_reconnect() {
        use board_core::{AgentRef, StatusId};
        use tokio::io::AsyncWriteExt as _;

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_secs(2),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let oversized = vec!["work".parse().unwrap(); 201];
        let mut overflow = std::pin::pin!(client.events(oversized, None, None));
        tokio::select! {
            result = overflow.next() => assert!(matches!(result, Some(Err(ClientError::Api(error))) if error.code == ErrorCode::InvalidRequest)),
            _ = listener.accept() => panic!("the oversized watch made an RPC"),
        }
        let board_id = BoardId::new();
        let item_id = ItemId::from(board_core::TaskId::new());
        let status_id = StatusId::new();
        let cursor = client.welcome.cursor;
        let resumed = Cursor {
            seq: board_core::Seq(42),
            tag: board_core::EventTag(123),
            ..cursor
        };
        let resumed_again = Cursor {
            seq: board_core::Seq(43),
            tag: board_core::EventTag(124),
            ..cursor
        };
        let server = tokio::spawn(async move {
            let (mut get_board, _) = listener.accept().await.unwrap();
            let (headers, body) = request_with_body(&mut get_board).await;
            assert!(headers.starts_with(b"POST "));
            assert_bearer_header(&headers, "client-test-token");
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "get_board");
            assert_eq!(request["params"]["board"], "work");
            let board_info = serde_json::json!({
                "board": {
                    "id": board_id,
                    "slug": "work",
                    "name": "Work",
                    "instructions_version": 1,
                    "version": 1,
                    "created_by": AgentRef::from(&registered_agent()),
                    "created_at": Timestamp(123),
                    "updated_at": Timestamp(123)
                },
                "task_statuses": [],
                "project_statuses": [],
                "cursor": cursor
            });
            write_response(
                &mut get_board,
                "200 OK",
                &serde_json::to_vec(&serde_json::json!({"ok": true, "result": board_info}))
                    .unwrap(),
            )
            .await;

            let (mut get_item, _) = listener.accept().await.unwrap();
            let (headers, body) = request_with_body(&mut get_item).await;
            assert!(headers.starts_with(b"POST "));
            assert_bearer_header(&headers, "client-test-token");
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "get_item");
            assert_eq!(request["params"]["item"], "work/release-42");
            let item_info = serde_json::json!({
                "item": {
                    "id": item_id,
                    "board_id": board_id,
                    "kind": "task",
                    "number": 42,
                    "key": "release-42",
                    "title": "Release 42",
                    "status_id": status_id,
                    "rank": "a0",
                    "version": 1,
                    "created_by": AgentRef::from(&registered_agent()),
                    "created_at": Timestamp(123),
                    "updated_at": Timestamp(123),
                    "status_changed_at": Timestamp(123)
                },
                "cursor": cursor
            });
            write_response(
                &mut get_item,
                "200 OK",
                &serde_json::to_vec(&serde_json::json!({"ok": true, "result": item_info})).unwrap(),
            )
            .await;

            for (after, reset_cursor) in [(cursor, resumed), (resumed, resumed_again)] {
                let (mut events, _) = listener.accept().await.unwrap();
                let (headers, _) = request_with_body(&mut events).await;
                let headers_text = String::from_utf8_lossy(&headers);
                let expected_path = events_path(&[board_id], Some(item_id), after, true);
                let mut request_line = headers_text.lines().next().unwrap().split_whitespace();
                assert_eq!(request_line.next(), Some("GET"));
                let uri = request_line.next().unwrap().parse::<http::Uri>().unwrap();
                assert_eq!(uri.path_and_query().unwrap().as_str(), expected_path);
                assert!(
                    headers_text
                        .to_ascii_lowercase()
                        .contains(&format!("last-event-id: {after}\r\n"))
                );
                assert!(!headers_text.contains("project="));
                assert!(!headers_text.contains("task="));
                assert_bearer_header(&headers, "client-test-token");

                let data = format!(
                    "{}event: reset\ndata: {}\n\n",
                    board_protocol::sse::format_presence_resync(),
                    serde_json::json!({"cursor": reset_cursor})
                );
                let response_headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                events.write_all(response_headers.as_bytes()).await.unwrap();
                events.write_all(data.as_bytes()).await.unwrap();
            }
        });

        let boards = ["work", "WORK"]
            .map(|board| board.parse().unwrap())
            .to_vec();
        let item = Some("work/release-42".parse::<ItemRef>().unwrap());
        let mut events =
            std::pin::pin!(client.events_with_presence(boards, item, Some(cursor), true, |_| {}));
        let first = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first, ClientEvent::PresenceResync);
        let second = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(second, ClientEvent::PresenceResync);
        let third = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(third, ClientEvent::Reset { cursor: resumed });
        let fourth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fourth, ClientEvent::PresenceResync);
        let fifth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fifth, ClientEvent::PresenceResync);
        let sixth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            sixth,
            ClientEvent::Reset {
                cursor: resumed_again
            }
        );
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn board_events_skip_unknown_kinds_and_advance_last_event_id() {
        use board_core::{EventTag, Seq};
        use tokio::io::AsyncWriteExt as _;

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("board-unknown.sock"),
            Duration::from_secs(2),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let board_id = BoardId::new();
        let start = Cursor::start(client.welcome.store_id);
        let unknown_only = Cursor {
            seq: Seq(10),
            tag: EventTag(10),
            ..start
        };
        let unknown_then_known = Cursor {
            seq: Seq(11),
            tag: EventTag(11),
            ..start
        };
        let known = Cursor {
            seq: Seq(12),
            tag: EventTag(12),
            ..start
        };
        let done = Cursor {
            seq: Seq(13),
            tag: EventTag(13),
            ..start
        };
        let make_envelope =
            |cursor: Cursor, kind: &str, data: serde_json::Value| board_protocol::EventEnvelope {
                cursor,
                seq: cursor.seq,
                at: Timestamp(123),
                actor: None,
                actor_name: "local-admin".to_owned(),
                actor_parent: None,
                via: None,
                board: Some(board_id),
                item: None,
                kind: kind.to_owned(),
                data,
                surface: None,
                client_session: None,
                redacted: false,
            };
        let frame_unknown_only = board_protocol::sse::format_event(&make_envelope(
            unknown_only,
            "future_board_event",
            serde_json::json!({"future": true}),
        ));
        let mut frame_mixed = board_protocol::sse::format_event(&make_envelope(
            unknown_then_known,
            "future_board_event_two",
            serde_json::json!({"future": 2}),
        ));
        frame_mixed.push_str(&board_protocol::sse::format_event(&make_envelope(
            known,
            "board_deleted",
            serde_json::json!({"board_id": board_id}),
        )));
        let frame_done = format!(
            "event: reset\ndata: {}\n\n",
            serde_json::json!({"cursor": done})
        );

        let server = tokio::spawn(async move {
            for (expected_after, payload) in [
                (start, frame_unknown_only),
                (unknown_only, frame_mixed),
                (known, frame_done),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (headers, _) = request_with_body(&mut socket).await;
                let headers_text = String::from_utf8_lossy(&headers).to_ascii_lowercase();
                assert!(
                    headers_text.contains(&format!("last-event-id: {expected_after}\r\n")),
                    "expected last-event-id {expected_after}, got: {headers_text}"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(payload.as_bytes()).await.unwrap();
            }
        });

        let mut stream = std::pin::pin!(client.events(Vec::new(), None, Some(start)));
        let first = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match first {
            ClientEvent::Event(envelope) => {
                assert_eq!(envelope.cursor, known);
                assert_eq!(envelope.kind, "board_deleted");
            }
            other => panic!("expected known board event, got {other:?}"),
        }
        let second = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(second, ClientEvent::Reset { cursor: done });
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inbox_presence_stream_emits_resync_on_connect_and_reconnect() {
        use tokio::io::AsyncWriteExt as _;

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_secs(2),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = client.welcome.cursor;
        let agent = registered_agent();
        let frame = serde_json::json!({
            "agent": {"id": agent.id, "name": agent.name},
            "presence": {"state": "active"},
            "presence_rev": {"incarnation": "daemon-test", "counter": 1}
        });
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut events, _) = listener.accept().await.unwrap();
                let (headers, _) = request_with_body(&mut events).await;
                let headers_text = String::from_utf8_lossy(&headers);
                let request_line = headers_text.lines().next().unwrap();
                let uri = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<http::Uri>()
                    .unwrap();
                assert_eq!(
                    uri.path_and_query().unwrap().as_str(),
                    format!("{}?presence=1", board_protocol::PATH_INBOX_EVENTS)
                );
                let data = format!(
                    "event: presence\ndata: {frame}\n\n{}",
                    board_protocol::sse::format_presence_resync()
                );
                let response_headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                events.write_all(response_headers.as_bytes()).await.unwrap();
                events.write_all(data.as_bytes()).await.unwrap();
            }
        });

        let mut events = std::pin::pin!(client.inbox_events_with_presence(Some(cursor), true));
        let first = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first, inbox::ClientInboxEvent::PresenceResync);
        let second = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(second, inbox::ClientInboxEvent::Presence(_)));
        let third = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(third, inbox::ClientInboxEvent::PresenceResync);
        let fourth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fourth, inbox::ClientInboxEvent::PresenceResync);
        let fifth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(fifth, inbox::ClientInboxEvent::Presence(_)));
        let sixth = timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(sixth, inbox::ClientInboxEvent::PresenceResync);
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    fn test_client(home: &Path, socket: PathBuf, limit: Duration) -> Client {
        let store_id = StoreId::new();
        let daemon = DaemonInfo {
            pid: std::process::id(),
            started_at: Timestamp(123),
            version: "test".to_owned(),
            build: "test".to_owned(),
            protocol: ProtocolRange {
                min: PROTOCOL_VERSION,
                max: PROTOCOL_VERSION,
            },
            store_id,
            socket,
            http_url: None,
        };
        Client {
            options: ConnectOptions {
                autostart: false,
                credential: Credential::Agent("client-test-token".to_owned()),
                request_timeout: limit,
                ..ConnectOptions::new(home.to_owned())
            },
            daemon,
            welcome: Welcome {
                protocol: PROTOCOL_VERSION,
                version: "test".to_owned(),
                build: "test".to_owned(),
                store_id,
                agent: Some(registered_agent()),
                manifest: board_protocol::Manifest::current(),
                cursor: Cursor::start(store_id),
            },
        }
    }

    #[tokio::test]
    async fn multi_wait_feature_checks_the_connection_that_carries_the_write() {
        use board_protocol::{feature::WAIT_MULTI, rpc::ClearWaitingMethod};
        use serde_json::json;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let home = tempfile::tempdir().unwrap();
        let limit = Duration::from_secs(2);
        let mut client = test_client(home.path(), home.path().join("boardd.sock"), limit);
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let item = ItemId::from(board_core::TaskId::new());
        let wait = board_core::WaitId::new();
        for supported in [false, true] {
            client
                .welcome
                .manifest
                .features
                .retain(|name| name != WAIT_MULTI);
            let mut live = client.welcome.clone();
            if supported {
                live.manifest.features.push(WAIT_MULTI.into());
            } else {
                live.manifest.features.retain(|name| name != "wait.guard");
                client.welcome.manifest.features.push(WAIT_MULTI.into());
            }
            let welcome = serde_json::to_string(&live).unwrap();
            for (method, params) in [
                ("clear_waiting", json!({"item":item,"agent":"alice"})),
                ("clear_waiting", json!({"item":item,"asker":"bob"})),
                ("clear_waiting", json!({"item":item,"force":true})),
                (
                    "clear_waiting",
                    json!({"item":item,"wait":wait,"force":true}),
                ),
                ("clear_waiting", json!({"item":item,"reason":"Done"})),
                (
                    "set_waiting",
                    json!({"item":item,"agent":"alice","question":"Ready?","replace_wait":wait}),
                ),
                (
                    "add_comment",
                    json!({"item":item,"body":"Done","clear_wait":wait}),
                ),
            ] {
                let request = json!({"method":method,"params":params});
                if params.get("replace_wait").is_some()
                    || (method == "clear_waiting" && params.get("wait").is_none())
                {
                    assert!(matches!(
                        super::request_features(method, &serde_json::to_vec(&request).unwrap()),
                        Err(ClientError::Unsupported(_))
                    ));
                    continue;
                }
                let body: RequestBody = serde_json::from_value(request).unwrap();
                for checked in [false, true] {
                    let send = async {
                        match body.clone() {
                            RequestBody::ClearWaiting(params) if checked => client
                                .call_checked::<ClearWaitingMethod>(params, |_| Ok(()))
                                .await
                                .unwrap_err(),
                            RequestBody::ClearWaiting(params) => {
                                client.call::<ClearWaitingMethod>(params).await.unwrap_err()
                            }
                            body if checked => client
                                .call_body_checked(body, None, |_| Ok(()))
                                .await
                                .unwrap_err(),
                            body => client.call_body(body, None).await.unwrap_err(),
                        }
                    };
                    let serve = async {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        assert!(request_headers(&mut socket).await.starts_with(b"GET "));
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{welcome}",
                            welcome.len()
                        );
                        socket.write_all(reply.as_bytes()).await.unwrap();
                        if supported {
                            let (headers, bytes) = request_with_body(&mut socket).await;
                            assert!(headers.starts_with(b"POST "));
                            assert!(
                                serde_json::from_slice::<RequestBody>(&bytes)
                                    .is_ok_and(|request| request == body)
                            );
                            let error = Response::Err(ApiError::invalid_request("received"));
                            write_response(
                                &mut socket,
                                "400 Bad Request",
                                &serde_json::to_vec(&error).unwrap(),
                            )
                            .await;
                        } else {
                            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
                        }
                    };
                    let (error, served) = tokio::join!(send, tokio::time::timeout(limit, serve));
                    served.unwrap();
                    if supported {
                        assert!(matches!(error, ClientError::Api(_)));
                    } else {
                        let feature = if params.get("wait").is_some() {
                            "wait.guard"
                        } else {
                            WAIT_MULTI
                        };
                        assert!(
                            matches!(error, ClientError::Unsupported(text) if text.contains(feature))
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn board_appearance_set_checks_the_write_connection() {
        use serde_json::json;

        check_board_appearance_calls(
            &[
                ("create_board", json!({"slug": "example", "icon": "folder"})),
                (
                    "create_board",
                    json!({"slug": "example", "color": "#aabbcc"}),
                ),
                (
                    "update_board",
                    json!({"board": "example", "icon": "folder"}),
                ),
                (
                    "update_board",
                    json!({"board": "example", "color": "#aabbcc"}),
                ),
            ],
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn board_appearance_clear_checks_the_write_connection() {
        use serde_json::json;

        check_board_appearance_calls(
            &[
                ("update_board", json!({"board": "example", "icon": null})),
                ("update_board", json!({"board": "example", "color": null})),
            ],
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn board_appearance_absent_allows_older_daemons() {
        use serde_json::json;

        check_board_appearance_calls(
            &[
                ("create_board", json!({"slug": "example"})),
                (
                    "update_board",
                    json!({"board": "example", "name": "New name"}),
                ),
            ],
            false,
        )
        .await;
    }

    async fn check_board_appearance_calls(cases: &[(&str, serde_json::Value)], appearance: bool) {
        use board_protocol::{
            feature::BOARD_APPEARANCE,
            rpc::{CreateBoardMethod, UpdateBoardMethod},
        };
        use serde_json::json;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let home = tempfile::tempdir().unwrap();
        let limit = Duration::from_secs(2);
        let mut client = test_client(home.path(), home.path().join("boardd.sock"), limit);
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let agent = registered_agent();
        let reply = serde_json::to_vec(&json!({"ok": true, "result": {
            "board": {"id": BoardId::new(), "slug": "example", "name": "Example",
                "instructions_version": 1, "version": 1,
                "created_by": {"id": agent.id, "name": agent.name}, "created_at": 0, "updated_at": 0},
            "task_statuses": [], "project_statuses": [], "cursor": client.welcome.cursor, "replayed": false,
        }}))
        .unwrap();
        let mut live = client.welcome.clone();
        live.manifest
            .features
            .retain(|name| name != BOARD_APPEARANCE);
        for supported in [false, true] {
            if supported {
                live.manifest.features.push(BOARD_APPEARANCE.into());
                client
                    .welcome
                    .manifest
                    .features
                    .retain(|name| name != BOARD_APPEARANCE);
            }
            let welcome = serde_json::to_vec(&live).unwrap();
            for (method, params) in cases {
                let body: RequestBody =
                    serde_json::from_value(json!({"method": method, "params": params})).unwrap();
                for (typed, checked) in [(true, false), (false, false), (true, true), (false, true)]
                {
                    let send = async {
                        match (body.clone(), typed, checked) {
                            (RequestBody::CreateBoard(params), true, false) => {
                                client.call::<CreateBoardMethod>(params).await.map(drop)
                            }
                            (RequestBody::CreateBoard(params), true, true) => client
                                .call_checked::<CreateBoardMethod>(params, |_| Ok(()))
                                .await
                                .map(drop),
                            (RequestBody::UpdateBoard(params), true, false) => {
                                client.call::<UpdateBoardMethod>(params).await.map(drop)
                            }
                            (RequestBody::UpdateBoard(params), true, true) => client
                                .call_checked::<UpdateBoardMethod>(params, |_| Ok(()))
                                .await
                                .map(drop),
                            (body, _, false) => client.call_body(body, None).await.map(drop),
                            (body, _, true) => client
                                .call_body_checked(body, None, |_| Ok(()))
                                .await
                                .map(drop),
                        }
                    };
                    let denied = appearance && !supported;
                    let serve = async {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let (mut headers, mut bytes) = request_with_body(&mut socket).await;
                        let greeted = headers.starts_with(b"GET ");
                        if greeted {
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                welcome.len()
                            );
                            socket.write_all(response.as_bytes()).await.unwrap();
                            socket.write_all(&welcome).await.unwrap();
                            if denied {
                                assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
                                return greeted;
                            }
                            (headers, bytes) = request_with_body(&mut socket).await;
                        }
                        assert!(headers.starts_with(b"POST "));
                        assert_eq!(serde_json::from_slice::<RequestBody>(&bytes).unwrap(), body);
                        write_response(&mut socket, "200 OK", &reply).await;
                        greeted
                    };
                    let (result, greeted) = tokio::join!(send, timeout(limit, serve));
                    if denied {
                        assert!(
                            matches!(&result, Err(ClientError::Unsupported(text)) if text.contains(BOARD_APPEARANCE)),
                            "{result:?}"
                        );
                    } else {
                        result.unwrap();
                    }
                    assert_eq!(greeted.unwrap(), appearance || checked);
                }
            }
        }
    }

    #[tokio::test]
    async fn connection_setup_deadline_reports_not_sent() {
        let result = connect_until(Instant::now(), "wiki.create", std::future::pending()).await;
        assert!(
            matches!(result, Err(ClientError::NotSent(source)) if source.kind() == io::ErrorKind::TimedOut),
        );
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum UploadStep {
        Connect,
        Driver,
    }

    thread_local! {
        static HOLD_UPLOAD_STEP: std::cell::Cell<Option<UploadStep>> = const { std::cell::Cell::new(None) };
    }

    pub(super) async fn hold_upload_step(step: UploadStep) {
        if HOLD_UPLOAD_STEP.get() == Some(step) {
            HOLD_UPLOAD_STEP.set(None);
            std::future::pending::<()>().await;
        }
    }

    #[tokio::test]
    async fn upload_connection_deadline_reports_not_sent() {
        assert_upload_not_sent(UploadStep::Connect, Bytes::from_static(b"note")).await;
    }

    #[tokio::test]
    async fn upload_empty_driver_deadline_reports_not_sent() {
        assert_upload_not_sent(UploadStep::Driver, Bytes::new()).await;
    }

    async fn assert_upload_not_sent(step: UploadStep, body: Bytes) {
        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_millis(100),
        );
        let _listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        HOLD_UPLOAD_STEP.set(Some(step));
        let error = client
            .upload_attachment(
                UploadAttachment {
                    item: ItemRef::Id(ItemId::Task(board_core::TaskId::new())),
                    comment: None,
                    name: "note.txt".to_owned(),
                    content_type: None,
                    content_length: Some(body.len() as u64),
                    idempotency_key: None,
                    if_owner: None,
                },
                std::io::Cursor::new(body),
            )
            .await
            .unwrap_err();
        assert!(HOLD_UPLOAD_STEP.get().is_none(), "expected the held step");
        assert!(
            matches!(&error, ClientError::NotSent(source) if source.kind() == io::ErrorKind::TimedOut),
            "expected a request with no bytes sent, got {error}"
        );
    }

    fn assert_request_timeout(error: &ClientError, method: &str, client: &Client) {
        let ClientError::Timeout {
            method: actual,
            timeout,
            log,
            ..
        } = error
        else {
            panic!("expected request timeout, got {error}");
        };
        assert_eq!(*actual, method);
        assert_eq!(*timeout, client.options.request_timeout);
        assert_eq!(*log, client.home().join("logs/boardd.log"));
        let message = error.to_string();
        assert!(message.contains(method));
        assert!(message.contains(&log.display().to_string()));
    }

    async fn request_headers(socket: &mut UnixStream) -> Vec<u8> {
        use tokio::io::AsyncBufReadExt as _;
        let mut reader = tokio::io::BufReader::new(socket);
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let read = reader.read_until(b'\n', &mut headers).await.unwrap();
            assert_ne!(read, 0, "client closed before sending its headers");
            assert!(headers.len() < 16 * 1024);
        }
        headers
    }

    async fn request_with_body(socket: &mut UnixStream) -> (Vec<u8>, Vec<u8>) {
        use tokio::io::AsyncReadExt as _;

        let mut headers = Vec::new();
        let mut byte = [0; 1];
        loop {
            socket.read_exact(&mut byte).await.unwrap();
            headers.push(byte[0]);
            assert!(headers.len() < 16 * 1024);
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let content_length = String::from_utf8_lossy(&headers)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; content_length];
        socket.read_exact(&mut body).await.unwrap();
        (headers, body)
    }

    fn assert_bearer_header(headers: &[u8], token: &str) {
        let headers = String::from_utf8_lossy(headers).to_ascii_lowercase();
        assert!(
            headers.contains(&format!("authorization: bearer {token}")),
            "request did not carry the expected bearer credential"
        );
    }

    async fn write_response(socket: &mut UnixStream, status: &str, body: &[u8]) {
        use tokio::io::AsyncWriteExt as _;

        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
    }

    #[tokio::test]
    async fn cut_extension_replies_use_method_metadata_for_retry() {
        struct Extension<const WRITE: bool>;

        impl<const WRITE: bool> Method for Extension<WRITE> {
            const NAME: &'static str = "extension";
            const MUTATES: bool = WRITE;
            type Params = ();
            type Result = ();
        }

        let home = tempfile::tempdir().unwrap();
        let mut client = test_client(
            home.path(),
            home.path().join("extension.sock"),
            Duration::from_secs(2),
        );
        client.welcome.manifest.methods.push("extension".to_owned());
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let server = tokio::spawn(async move {
            for key in [None, None, Some("extension-key")] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (_, body) = request_with_body(&mut socket).await;
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["method"], "extension");
                assert_eq!(request["meta"]["idempotency_key"].as_str(), key);
            }
        });
        let read = client.call::<Extension<false>>(()).await;
        let write = client.call::<Extension<true>>(()).await;
        client.options.idempotency_key = Some(IdempotencyKey::parse("extension-key").unwrap());
        let keyed_write = client.call::<Extension<true>>(()).await;
        server.await.unwrap();
        let flags = [read, write, keyed_write].map(|result| match result.unwrap_err() {
            ClientError::ResponseLost { retryable, .. } => retryable,
            error => panic!("expected a cut reply: {error}"),
        });
        assert_eq!(flags, [true, false, true], "read, write, keyed write");
    }

    /// The liveness probe never runs `kill -0` for a pid
    /// under 2 or out of `pid_t`'s range; it answers "not alive" at once.
    #[tokio::test]
    async fn the_pid_probe_refuses_special_and_out_of_range_pids() {
        for pid in [0, 1, u32::MAX] {
            assert!(!process_is_alive(pid).await.unwrap(), "{pid}");
        }
    }

    /// The probe starts with an empty environment. The test sets a
    /// variable that only this test names, on the command it passes
    /// to `run_probe`. The test process environment stays unchanged,
    /// and parallel tests are not affected. The probe command succeeds
    /// only when the variable is unset. `run_probe` clears the
    /// environment of the command, set variables included.
    #[tokio::test]
    async fn the_pid_probe_starts_with_an_empty_environment() {
        let mut command = Command::new("/bin/sh");
        command
            .env("BOARD_CLIENT_TEST_PID_PROBE_SENTINEL", "set")
            .args(["-c", "test -z \"$BOARD_CLIENT_TEST_PID_PROBE_SENTINEL\""]);
        assert!(run_probe(command).await.unwrap());
    }

    #[test]
    fn busy_retry_delay_is_bounded_jittered_and_only_for_query_stops() {
        let busy = ClientError::Api(ApiError::query_busy("busy"));
        for (attempt, base) in BUSY_RETRY_MS.into_iter().enumerate() {
            for _ in 0..50 {
                let wait = busy_retry_delay(&busy, attempt).unwrap();
                let wait = u64::try_from(wait.as_millis()).unwrap();
                assert!(
                    (base / 2..=base * 3 / 2).contains(&wait),
                    "attempt {attempt}: {wait} ms"
                );
            }
        }
        // Three retries, then the caller gets the error.
        assert_eq!(busy_retry_delay(&busy, BUSY_RETRY_MS.len()), None);
        let budget = ClientError::Api(ApiError::query_budget("over"));
        assert!(busy_retry_delay(&budget, 0).is_some());
        assert_eq!(busy_retry_delay(&budget, 1), None);
        // Not a query stop, or not retryable: no automatic retry.
        let restarting = ClientError::Api(ApiError::unavailable("restarting", true));
        assert_eq!(busy_retry_delay(&restarting, 0), None);
        let mut final_busy = ApiError::query_busy("busy");
        final_busy.retryable = false;
        assert_eq!(busy_retry_delay(&ClientError::Api(final_busy), 0), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_member_or_agent_read_is_sent_again_and_other_methods_are_not() {
        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("busy.sock"),
            Duration::from_secs(10),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let busy = serde_json::to_vec(&Response::Err(ApiError::query_busy("busy"))).unwrap();
        let budget = serde_json::to_vec(&Response::Err(ApiError::query_budget("over"))).unwrap();
        let ok = br#"{"ok":true,"result":{"items":[]}}"#.to_vec();
        // The answers in the order the client asks for them.
        let script = vec![
            ("list_members", busy.clone()),
            ("list_members", ok.clone()),
            ("list_agents", budget.clone()),
            ("list_agents", budget),
            ("find_items", busy),
        ];
        let server = tokio::spawn(async move {
            for (method, answer) in script {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (_, body) = request_with_body(&mut socket).await;
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["method"], method);
                let status = if answer == ok {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                };
                write_response(&mut socket, status, &answer).await;
            }
        });
        let body = |method: &str| {
            serde_json::to_vec(&serde_json::json!({"method": method, "params": {}})).unwrap()
        };
        // One busy answer: the caller gets the result of the second request.
        let members = client
            .rpc("list_members", body("list_members"))
            .await
            .unwrap();
        assert_eq!(members, serde_json::json!({"items": []}));
        // A budget stop retries one time, then goes to the caller.
        let agents = client.rpc("list_agents", body("list_agents")).await;
        assert!(
            matches!(&agents, Err(ClientError::Api(api)) if api.code == ErrorCode::Unavailable),
            "{agents:?}"
        );
        // A method outside the list is not sent again.
        let items = client.rpc("find_items", body("find_items")).await;
        assert!(matches!(items, Err(ClientError::Api(_))), "{items:?}");
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn find_items_is_typed_paged_and_manifest_gated() {
        use board_protocol::rpc::{FindItemsMethod, FindItemsParams};
        let home = tempfile::tempdir().unwrap();
        let mut client = test_client(
            home.path(),
            home.path().join("find.sock"),
            Duration::from_secs(10),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = Cursor::start(client.welcome.store_id);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, body) = request_with_body(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "find_items");
            assert_eq!(request["params"]["repo"], "openai/fleet");
            assert_eq!(request["params"]["limit"], 2);
            assert_eq!(request["params"]["after"], "opaque-keyset");
            let body = serde_json::to_vec(
                &serde_json::json!({"ok":true,"result":{"items":[],"next":null,"cursor":cursor}}),
            )
            .unwrap();
            write_response(&mut socket, "200 OK", &body).await;
        });
        let params = FindItemsParams {
            pull_request: None,
            repo: Some("openai/fleet".into()),
            field: Vec::new(),
            link: None,
            owner: None,
            subscriber: None,
            waiting_on: None,
            category: None,
            mentioned: None,
            stale_for_secs: None,
            owner_state: None,
            title: None,
            kind: None,
            prefer_board: None,
            sort: board_core::ItemSort::Rank,
            limit: Some(2),
            after: Some(board_core::PageToken("opaque-keyset".into())),
        };
        let page = client
            .call::<FindItemsMethod>(params.clone())
            .await
            .unwrap();
        assert_eq!(page.items.len(), 0);
        assert!(page.next.is_none());
        assert_eq!(page.cursor, cursor);
        server.await.unwrap();
        client
            .welcome
            .manifest
            .methods
            .retain(|method| method != "find_items");
        assert!(matches!(
            client.call::<FindItemsMethod>(params).await,
            Err(ClientError::Unsupported(_))
        ));
    }

    #[test]
    fn credentials_and_client_options_redact_agent_tokens_from_debug_and_errors() {
        let token = "sensitive-agent-token";
        let credential = Credential::Agent(token.to_owned());
        assert!(!format!("{credential:?}").contains(token));
        let header = authorization_header(&credential).unwrap().unwrap();
        assert!(header.is_sensitive());

        let mut options = ConnectOptions::new(PathBuf::from("/tmp/test-board"));
        options.credential = credential;
        assert!(!format!("{options:?}").contains(token));

        let invalid = "secret\r\nX-Injected: true";
        let error = authorization_header(&Credential::Agent(invalid.to_owned())).unwrap_err();
        assert!(matches!(error, ClientError::Unauthorized));
        assert!(!error.to_string().contains(invalid));

        let api_error = ApiError::unauthorized(format!("invalid token: {token}"));
        let client_error = ClientError::from(api_error);
        assert!(matches!(&client_error, ClientError::Unauthorized));
        assert!(!client_error.to_string().contains(token));
        assert!(!format!("{client_error:?}").contains(token));
    }

    #[test]
    fn api_authorization_errors_map_to_unit_variants_for_http_responses() {
        let unauthorized = Response::Err(ApiError::unauthorized("server detail"));
        let unauthorized = serde_json::to_vec(&unauthorized).unwrap();
        assert!(matches!(
            parse_http_error(StatusCode::UNAUTHORIZED, &unauthorized),
            ClientError::Unauthorized
        ));

        let forbidden = Response::Err(ApiError::forbidden("server detail"));
        let forbidden = serde_json::to_vec(&forbidden).unwrap();
        let error = parse_http_error(StatusCode::FORBIDDEN, &forbidden);
        assert!(matches!(&error, ClientError::Forbidden));
        let message = error.to_string();
        assert!(message.contains("local administrator"));
        assert!(message.contains("permission"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_bearer_header_is_sent_on_hello_rpc_and_sse() {
        use board_protocol::rpc::{DaemonStatusMethod, DaemonStatusParams};

        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run");
        tokio::fs::create_dir(&run).await.unwrap();
        let socket_path = run.join("boardd.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let store_id = StoreId::new();
        let daemon = DaemonInfo {
            pid: std::process::id(),
            started_at: Timestamp(123),
            version: "test".to_owned(),
            build: "test".to_owned(),
            protocol: ProtocolRange {
                min: PROTOCOL_VERSION,
                max: PROTOCOL_VERSION,
            },
            store_id,
            socket: socket_path,
            http_url: None,
        };
        tokio::fs::write(
            run.join("daemon.json"),
            serde_json::to_vec(&daemon).unwrap(),
        )
        .await
        .unwrap();

        let token = "client-test-bearer-token";
        let mut options = ConnectOptions::new(home.path().to_owned());
        options.autostart = false;
        options.credential = Credential::Agent(token.to_owned());
        let server = tokio::spawn(async move {
            let (mut hello, _) = listener.accept().await.unwrap();
            let headers = request_headers(&mut hello).await;
            assert!(headers.starts_with(b"GET "));
            assert_bearer_header(&headers, token);
            let welcome = Welcome {
                protocol: PROTOCOL_VERSION,
                version: "test".to_owned(),
                build: "test".to_owned(),
                store_id,
                agent: Some(registered_agent()),
                manifest: board_protocol::Manifest::current(),
                cursor: Cursor::start(store_id),
            };
            write_inbox_response(
                &mut hello,
                "200 OK",
                "application/json",
                &serde_json::to_vec(&welcome).unwrap(),
                2,
            )
            .await;

            let (mut rpc, _) = listener.accept().await.unwrap();
            let headers = request_headers(&mut rpc).await;
            assert!(headers.starts_with(b"POST "));
            assert_bearer_header(&headers, token);
            let error = Response::Err(ApiError::unauthorized(format!("invalid token {token}")));
            write_response(
                &mut rpc,
                "401 Unauthorized",
                &serde_json::to_vec(&error).unwrap(),
            )
            .await;

            let (mut events, _) = listener.accept().await.unwrap();
            let headers = request_headers(&mut events).await;
            assert!(headers.starts_with(b"GET "));
            assert_bearer_header(&headers, token);
            let error = Response::Err(ApiError::forbidden(format!("invalid token {token}")));
            write_response(
                &mut events,
                "403 Forbidden",
                &serde_json::to_vec(&error).unwrap(),
            )
            .await;
        });

        let client = Client::connect(options.clone()).await.unwrap();
        assert!(client.welcome().agent.is_some());
        assert_eq!(client.options.unread.latest(), Some(2));
        assert!(!format!("{client:?}").contains(token));
        let rpc_error = client
            .call::<DaemonStatusMethod>(DaemonStatusParams::default())
            .await
            .unwrap_err();
        assert!(matches!(&rpc_error, ClientError::Unauthorized));
        assert!(!rpc_error.to_string().contains(token));

        let mut events = std::pin::pin!(client.events(Vec::new(), None, None));
        let events_error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(&events_error, ClientError::Forbidden));
        assert!(!events_error.to_string().contains(token));
        server.await.unwrap();
    }

    /// A message over 1 MiB ends an event stream with an error, and the client
    /// does not reconnect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_message_over_the_limit_ends_the_stream_with_an_error() {
        use tokio::io::AsyncWriteExt as _;

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_secs(5),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = client.welcome.cursor;
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut events, _) = listener.accept().await.unwrap();
                request_with_body(&mut events).await;
                let data = format!("data: {}\n\n", "x".repeat(1024 * 1024 + 1));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                events.write_all(head.as_bytes()).await.unwrap();
                events.write_all(data.as_bytes()).await.unwrap();
            }
        });
        let expected = "the event stream sent a message larger than 1048576 bytes";
        let mut inbox = std::pin::pin!(client.inbox_events(Some(cursor)));
        let first = timeout(Duration::from_secs(5), inbox.next()).await.unwrap();
        assert!(
            matches!(&first, Some(Err(ClientError::Protocol(text))) if text == expected),
            "{first:?}"
        );
        assert!(
            timeout(Duration::from_secs(5), inbox.next())
                .await
                .unwrap()
                .is_none()
        );
        let mut board = std::pin::pin!(client.events(Vec::new(), None, None));
        let first = timeout(Duration::from_secs(5), board.next()).await.unwrap();
        assert!(
            matches!(&first, Some(Err(ClientError::Protocol(text))) if text == expected),
            "{first:?}"
        );
        assert!(
            timeout(Duration::from_secs(5), board.next())
                .await
                .unwrap()
                .is_none()
        );
        server.await.unwrap();
    }

    /// A reply of `max_response_bytes` is read; one byte more is a protocol
    /// error for a read and an unknown outcome for a write, and a hello reply
    /// over its own cap is a protocol error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_over_the_response_cap_is_a_protocol_error() {
        let home = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(home.path().join("run"))
            .await
            .unwrap();
        let mut client = test_client(
            home.path(),
            home.path().join("run/boardd.sock"),
            Duration::from_secs(10),
        );
        client.options.max_response_bytes = 1024;
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let server = tokio::spawn(async move {
            let overhead = r#"{"ok":true,"result":""}"#.len();
            for size in [1024, 1025, 1025] {
                let (mut socket, _) = listener.accept().await.unwrap();
                request_with_body(&mut socket).await;
                let body = format!(
                    r#"{{"ok":true,"result":"{}"}}"#,
                    "x".repeat(size - overhead)
                );
                write_response(&mut socket, "200 OK", body.as_bytes()).await;
            }
        });
        let read = || br#"{"method":"daemon_status","params":{}}"#.to_vec();
        let at_cap = client.rpc("daemon_status", read()).await;
        assert!(at_cap.is_ok(), "{at_cap:?}");
        let over = client.rpc("daemon_status", read()).await;
        assert!(
            matches!(&over, Err(ClientError::Protocol(text)) if text == "the response is larger than 1024 bytes"),
            "{over:?}"
        );
        // A write that was sent has an unknown outcome, as a lost reply has.
        let write = br#"{"method":"rotate_agent_token","params":{}}"#.to_vec();
        let lost = client.rpc("rotate_agent_token", write).await;
        assert!(
            matches!(
                &lost,
                Err(ClientError::ResponseLost {
                    method: "rotate_agent_token",
                    ..
                })
            ),
            "{lost:?}"
        );
        server.await.unwrap();

        // The hello reply has its own cap.
        tokio::fs::write(
            home.path().join("run/daemon.json"),
            serde_json::to_vec(&client.daemon).unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::remove_file(&client.daemon.socket).await.unwrap();
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            request_headers(&mut socket).await;
            write_response(&mut socket, "200 OK", &vec![b' '; 1024 * 1024 + 1]).await;
        });
        let hello = Client::connect(client.options.clone()).await;
        assert!(
            matches!(&hello, Err(ClientError::Protocol(text)) if text == "the response is larger than 1048576 bytes"),
            "{:?}",
            hello.err()
        );
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_times_out_when_a_uds_server_accepts_without_answering() {
        let home = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(home.path().join("run"))
            .await
            .unwrap();
        let client = test_client(
            home.path(),
            home.path().join("run/boardd.sock"),
            Duration::from_millis(250),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        tokio::fs::write(
            home.path().join("run/daemon.json"),
            serde_json::to_vec(&client.daemon).unwrap(),
        )
        .await
        .unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = request_headers(&mut socket).await;
            let mut remainder = Vec::new();
            // No response at all. The client's timeout must also drop its driver
            // so that this peer observes EOF instead of retaining a leaked socket.
            socket.read_to_end(&mut remainder).await.unwrap();
            assert!(request.starts_with(b"GET "));
            assert!(String::from_utf8_lossy(&request).contains(board_protocol::PATH_HELLO));
            assert_bearer_header(&request, "client-test-token");
        });
        let error = timeout(
            Duration::from_secs(2),
            Client::connect(client.options.clone()),
        )
        .await
        .unwrap()
        .unwrap_err();
        // No request went out yet: not sent, never an unknown outcome.
        let ClientError::NotSent(io) = &error else {
            panic!("expected not sent, got {error}");
        };
        assert_eq!(io.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("logs/boardd.log"), "{error}");
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_timeout_covers_missing_headers_and_an_unfinished_response_body() {
        use board_protocol::rpc::{ListBoardsMethod, ListBoardsParams};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        for partial_response in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let client = test_client(
                home.path(),
                home.path().join("boardd.sock"),
                Duration::from_millis(250),
            );
            let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let headers = request_headers(&mut socket).await;
                assert!(headers.starts_with(b"POST "));
                if partial_response {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"ok\":true,").await.unwrap();
                }
                let mut rest = Vec::new();
                socket.read_to_end(&mut rest).await.unwrap();
            });
            let error = timeout(
                Duration::from_secs(2),
                client.call::<ListBoardsMethod>(ListBoardsParams::default()),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_request_timeout(&error, "list_boards", &client);
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    thread_local! {
        /// Set by a test: [`Client::rpc_checked`] stops the connection's
        /// driver after the welcome, so hyper gives the request back.
        static STOP_DRIVER_BEFORE_POST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The test seam of [`Client::rpc_checked`], between the welcome and the
    /// POST. A closed connection there is otherwise a race: `ready` catches
    /// one that closes earlier.
    pub(super) async fn stop_driver_before_post(mut connection: HttpConnection) -> HttpConnection {
        if STOP_DRIVER_BEFORE_POST.replace(false) {
            connection.task.abort();
            let _ = (&mut connection.task).await;
        }
        connection
    }

    /// gate: a send failure is classified by whether the
    /// transport took the request, not by the call that failed. A refused
    /// connect and a request that hyper gives back unwritten are `NotSent`
    /// (a retry is safe); a request the daemon read is `ResponseLost`. The
    /// checked (urgent) path is the one under test, as the ordinary one.
    /// A current-thread runtime, for the thread-local test seam.
    #[tokio::test]
    async fn a_send_failure_is_not_sent_only_before_the_transport_took_the_request() {
        use std::os::unix::fs::PermissionsExt as _;

        use board_protocol::rpc::{ListBoardsMethod, ListBoardsParams};

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_secs(2),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let socket = client.daemon.socket.clone();
        let mode = std::fs::metadata(&socket).unwrap().permissions();
        let checked =
            || client.call_checked::<ListBoardsMethod>(ListBoardsParams::default(), |_| Ok(()));

        // The socket refuses the connect (permission denied): not sent.
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = [
            client
                .call::<ListBoardsMethod>(ListBoardsParams::default())
                .await
                .unwrap_err(),
            checked().await.unwrap_err(),
        ];
        std::fs::set_permissions(&socket, mode).unwrap();
        for denied in &denied {
            let ClientError::NotSent(io) = denied else {
                panic!("expected not sent, got {denied}");
            };
            assert_eq!(io.kind(), io::ErrorKind::PermissionDenied, "{denied}");
        }

        let welcome = serde_json::to_vec(&client.welcome).unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;

            // The welcome, on a connection kept open (keep-alive).
            let (mut hello, _) = listener.accept().await.unwrap();
            assert!(request_headers(&mut hello).await.starts_with(b"GET "));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                welcome.len()
            );
            hello.write_all(head.as_bytes()).await.unwrap();
            hello.write_all(&welcome).await.unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = request_headers(&mut socket).await;
            assert!(request.starts_with(b"POST "));
            drop(hello);
        });

        // The connection is gone after the welcome, before hyper takes the
        // request: not sent.
        STOP_DRIVER_BEFORE_POST.set(true);
        let unwritten = checked().await.unwrap_err();
        assert!(
            matches!(unwritten, ClientError::NotSent(_)),
            "expected not sent, got {unwritten}"
        );

        // The daemon read the request, then the connection broke: the
        // outcome is unknown.
        let lost = client
            .call::<ListBoardsMethod>(ListBoardsParams::default())
            .await
            .unwrap_err();
        assert!(
            matches!(
                lost,
                ClientError::ResponseLost {
                    method: "list_boards",
                    ..
                }
            ),
            "expected a lost response, got {lost}"
        );
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_driver_remains_alive_until_the_complete_body_arrives() {
        use board_protocol::rpc::{ListBoardsMethod, ListBoardsParams};
        use tokio::io::AsyncWriteExt as _;

        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("boardd.sock"),
            Duration::from_secs(2),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = client.welcome.cursor;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = request_headers(&mut socket).await;
            assert!(request.starts_with(b"POST "));
            let body = serde_json::to_vec(
                &serde_json::json!({"ok":true,"result":{"items":[],"cursor":cursor}}),
            )
            .unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            let split = body.len() / 2;
            socket.write_all(&body[..split]).await.unwrap();
            // Force a pending body read while the HTTP driver remains owned.
            sleep(Duration::from_millis(20)).await;
            socket.write_all(&body[split..]).await.unwrap();
        });
        let page = timeout(
            Duration::from_secs(3),
            client.call::<ListBoardsMethod>(ListBoardsParams::default()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(page.items.len(), 0);
        assert_eq!(page.cursor, cursor);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
    async fn write_inbox_response(
        socket: &mut UnixStream,
        status: &str,
        content_type: &str,
        body: &[u8],
        unread: u64,
    ) {
        use tokio::io::AsyncWriteExt as _;
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Board-Unread: {unread}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_delivery_outwaits_the_default_request_timeout() {
        let home = tempfile::tempdir().unwrap();
        // A default timeout far shorter than the daemon's answer.
        let client = test_client(
            home.path(),
            home.path().join("probe.sock"),
            Duration::from_millis(100),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = Cursor::start(client.welcome.store_id);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, body) = request_with_body(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "test_delivery");
            // A probe waits for the channel and runs one attempt.
            sleep(Duration::from_millis(400)).await;
            let body = serde_json::to_vec(&serde_json::json!({"ok":true,"result":{
                "channel":"chn_test","outcome":"delivered","cursor":cursor,"replayed":false
            }}))
            .unwrap();
            write_inbox_response(&mut socket, "200 OK", "application/json", &body, 0).await;
        });
        let result = client
            .test_delivery(board_protocol::delivery::TestDeliveryParams {
                agent: None,
                channel: "chn_test".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(
            result.outcome,
            board_protocol::delivery::TestDeliveryOutcome::Delivered
        );
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn private_stream_relists_after_reset_resumes_unknown_events_and_stops_on_revocation() {
        use board_core::{AgentRef, EventTag, Presence, PresenceRev, PresenceState, Seq};
        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("inbox.sock"),
            Duration::from_secs(10),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let start = Cursor::start(client.welcome.store_id);
        let listed = Cursor {
            seq: Seq(7),
            tag: EventTag(17),
            ..start
        };
        let unknown = Cursor {
            seq: Seq(8),
            tag: EventTag(18),
            ..start
        };
        let known = Cursor {
            seq: Seq(9),
            tag: EventTag(19),
            ..start
        };
        let presence_frame = |counter| board_protocol::sse::PresenceFrame {
            agent: AgentRef::from(&registered_agent()),
            presence: Presence {
                state: PresenceState::Active,
                last_seen_at: Some(Timestamp(120_000)),
            },
            presence_rev: PresenceRev {
                incarnation: "client-test-daemon".to_owned(),
                counter,
            },
        };
        let first_presence = presence_frame(1);
        let after_event_presence = presence_frame(2);
        let server_first_presence = first_presence.clone();
        let server_after_event_presence = after_event_presence.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (headers, _) = request_with_body(&mut socket).await;
            assert_bearer_header(&headers, "client-test-token");
            let headers = String::from_utf8_lossy(&headers).to_ascii_lowercase();
            assert!(
                headers
                    .lines()
                    .next()
                    .unwrap()
                    .contains("/api/v1/inbox/events?presence=1 ")
            );
            assert!(headers.contains(&format!("last-event-id: {start}")));
            let mut initial = board_protocol::sse::format_presence(&server_first_presence);
            initial.push_str(&board_protocol::sse::format_reset(
                "snapshot_required",
                &unknown,
            ));
            write_inbox_response(
                &mut socket,
                "200 OK",
                "text/event-stream",
                initial.as_bytes(),
                3,
            )
            .await;

            // The first re-list meets a brief outage: the stream retries it.
            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, body) = request_with_body(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "list_inbox");
            let busy =
                serde_json::to_vec(&Response::Err(ApiError::unavailable("restarting", true)))
                    .unwrap();
            write_inbox_response(
                &mut socket,
                "503 Service Unavailable",
                "application/json",
                &busy,
                3,
            )
            .await;

            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, body) = request_with_body(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "list_inbox");
            assert_eq!(request["params"]["unread_only"], true);
            let body = serde_json::to_vec(
                &serde_json::json!({"ok":true,"result":{"items":[],"cursor":listed}}),
            )
            .unwrap();
            write_inbox_response(&mut socket, "200 OK", "application/json", &body, 4).await;

            for (after, cursor, kind, count) in [
                (listed, unknown, "future_inbox_kind", 5),
                (unknown, known, "messages_read", 0),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (headers, _) = request_with_body(&mut socket).await;
                let headers = String::from_utf8_lossy(&headers).to_ascii_lowercase();
                assert!(headers.contains(&format!("last-event-id: {after}")));
                let event = board_protocol::InboxEventEnvelope {
                    cursor,
                    seq: cursor.seq,
                    at: Timestamp(123),
                    kind: kind.to_owned(),
                    redacted: false,
                    data: serde_json::json!({"ids":[]}),
                };
                let mut payload = board_protocol::sse::format_inbox_event(&event);
                if kind == "messages_read" {
                    payload.push_str(&board_protocol::sse::format_presence(
                        &server_after_event_presence,
                    ));
                }
                write_inbox_response(
                    &mut socket,
                    "200 OK",
                    "text/event-stream",
                    payload.as_bytes(),
                    count,
                )
                .await;
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            let (headers, _) = request_with_body(&mut socket).await;
            assert!(
                String::from_utf8_lossy(&headers)
                    .to_ascii_lowercase()
                    .contains(&format!("last-event-id: {known}"))
            );
            let body =
                serde_json::to_vec(&Response::Err(ApiError::unauthorized("revoked"))).unwrap();
            write_inbox_response(
                &mut socket,
                "401 Unauthorized",
                "application/json",
                &body,
                0,
            )
            .await;
        });
        let mut events = std::pin::pin!(client.inbox_events_with_presence(Some(start), true));
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::PresenceResync
        );
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::Presence(first_presence)
        );
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::Reset { cursor: unknown }
        );
        assert_eq!(client.options.unread.latest(), Some(3));
        let snapshot = timeout(Duration::from_secs(10), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(snapshot, ClientInboxEvent::Snapshot(page) if page.cursor == listed));
        assert_eq!(client.options.unread.latest(), Some(4));
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::PresenceResync
        );
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::PresenceResync
        );
        let event = timeout(Duration::from_secs(10), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(event, ClientInboxEvent::Event(event) if event.cursor == known));
        assert_eq!(client.options.unread.latest(), Some(0));
        assert_eq!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ClientInboxEvent::Presence(after_event_presence)
        );
        assert!(matches!(
            timeout(Duration::from_secs(10), events.next())
                .await
                .unwrap()
                .unwrap(),
            Err(ClientError::Unauthorized)
        ));
        assert!(events.next().await.is_none());
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inbox_poll_is_typed_and_error_responses_update_the_shared_unread_observer() {
        use board_protocol::inbox::InboxAfterParams;
        let home = tempfile::tempdir().unwrap();
        let client = test_client(
            home.path(),
            home.path().join("poll.sock"),
            Duration::from_secs(10),
        );
        let listener = tokio::net::UnixListener::bind(&client.daemon.socket).unwrap();
        let cursor = Cursor::start(client.welcome.store_id);
        let observer = client.options.unread.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, body) = request_with_body(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "inbox_after");
            assert_eq!(request["params"]["after"], cursor.to_string());
            let body = serde_json::to_vec(
                &serde_json::json!({"ok":true,"result":{"events":[],"cursor":cursor}}),
            )
            .unwrap();
            write_inbox_response(&mut socket, "200 OK", "application/json", &body, 12).await;
            let (mut socket, _) = listener.accept().await.unwrap();
            request_with_body(&mut socket).await;
            let body =
                serde_json::to_vec(&Response::Err(ApiError::rate_limited("retry later"))).unwrap();
            write_inbox_response(
                &mut socket,
                "429 Too Many Requests",
                "application/json",
                &body,
                13,
            )
            .await;
        });
        assert_eq!(observer.latest(), None);
        assert_eq!(
            client
                .inbox_after(InboxAfterParams {
                    after: cursor,
                    limit: Some(1)
                })
                .await
                .unwrap()
                .cursor,
            cursor
        );
        assert_eq!(observer.latest(), Some(12));
        let error = client.inbox_counts().await.unwrap_err();
        assert!(matches!(
            error,
            ClientError::Api(ApiError {
                code: ErrorCode::RateLimited,
                retryable: true,
                ..
            })
        ));
        assert_eq!(observer.latest(), Some(13));
        server.await.unwrap();
        // A reply without `X-Board-Unread` (the daemon could not read the
        // count in time) makes the count unknown: the client never names an
        // old count (#221 review run 2, R2-D02).
        let mut headers = http::HeaderMap::new();
        headers.insert("x-board-unread", http::HeaderValue::from_static("4"));
        observer.capture(&headers);
        assert_eq!(observer.latest(), Some(4), "a count was not kept");
        observer.capture(&http::HeaderMap::new());
        assert_eq!(observer.latest(), None, "an old count was kept");
        // A call's own count: a reply to a concurrent call (another task)
        // changes the shared observer, never the count of this call
        // (#221 review run 3, R3-D02).
        let other = observer.clone();
        let ((), reply) = with_reply_unread(async {
            observer.capture(&http::HeaderMap::new());
            tokio::spawn(async move { other.capture(&headers) })
                .await
                .unwrap();
        })
        .await;
        assert_eq!(observer.latest(), Some(4), "the concurrent reply was lost");
        assert_eq!(
            reply,
            ReplyUnread::Unknown,
            "the call's count is not its own reply's"
        );
        let ((), reply) = with_reply_unread(async {}).await;
        assert_eq!(
            reply,
            ReplyUnread::NoReply,
            "a call with no reply has a count"
        );
    }
}
